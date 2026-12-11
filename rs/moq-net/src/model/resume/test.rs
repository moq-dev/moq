use crate::frame::Frame;
use std::time::Duration;

use futures::FutureExt;

use super::*;
use crate::{SessionError, Timestamp, broadcast};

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
fn logical(routes: &Producer) -> track::Producer {
	track::Request::new(Arc::new(broadcast::Info::default()), "video")
		.routes(routes.consume())
		.accept(crate::track::Info::timed())
}

fn subscribe(logical: &track::Producer, max_delay: Duration) -> track::Subscriber {
	let subscription = Subscription::default().with_max(max_delay);
	logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
}

/// A reader of every group from the oldest, as history: none goes stale.
fn history(logical: &track::Producer) -> track::Subscriber {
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
		let mut sub = subscribe(if routed { &logical } else { &source }, HOUR);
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
		newer.write_frame(Frame::new(ts(1), b"newer".as_ref())).unwrap();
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

/// A short-budget reader sharing the replacement copy never settles a refused group for
/// an hour-budget one, whichever recovers first: each reader subscribes to the new route
/// before judging, so the copy's combined budget always covers its own. Nor does the
/// hour-budget reader keep the short one waiting past its own budget.
#[kio::test]
async fn a_refused_group_waits_for_its_own_readers_grace() {
	let waiter = kio::Waiter::noop();
	let short = Duration::from_millis(100);
	let hour = Duration::from_secs(3600);
	for short_first in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut quick = subscribe(&logical, short);
		let mut patient = subscribe(&logical, hour);
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"first".as_ref())).unwrap();
		let mut quick_held = recv(&mut quick);
		let mut patient_held = recv(&mut patient);
		assert_eq!(read(&mut quick_held), Some(b"first".to_vec()));
		assert_eq!(read(&mut patient_held), Some(b"first".to_vec()));

		let b = copy();
		let dynamic = b.requests();
		let mut newer = b.create_empty(group::Info { start: 1 }).unwrap();
		newer.write_frame(Frame::new(ts(1), b"newer".as_ref())).unwrap();
		newer.finish().unwrap();
		routes.serve(b.consume());
		open.handle()
			.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		let mut held = [&mut quick_held, &mut patient_held];
		if !short_first {
			held.reverse();
		}
		for group in held {
			assert!(group.poll_read_frame(&waiter).is_pending());
		}
		let mut refused = 0;
		while let Poll::Ready(request) = dynamic.poll_requested_fill_group(&waiter) {
			request.unwrap().reject(Error::Stream(StreamError::NotFound));
			refused += 1;
		}
		assert!(refused > 0, "short_first={short_first}: the recovery fetch arrives");

		kio::clock::sleep(short).await;
		let res = quick_held.poll_read_frame(&waiter);
		assert!(
			matches!(
				res,
				Poll::Ready(Err(
					Error::Stream(StreamError::Old) | Error::Stream(StreamError::NotFound)
				))
			),
			"short_first={short_first}: {res:?}"
		);
		assert!(
			patient_held.poll_read_frame(&waiter).is_pending(),
			"short_first={short_first}: still within the hour"
		);
		drop(quick_held);
		drop(quick);
		let mut late = b.create_empty(group::Info { start: 0 }).unwrap();
		late.write_frame(Frame::new(ts(0), b"first".as_ref())).unwrap();
		late.write_frame(Frame::new(ts(1), b"continued".as_ref())).unwrap();
		late.finish().unwrap();
		assert_eq!(
			read(&mut patient_held),
			Some(b"continued".to_vec()),
			"short_first={short_first}"
		);
	}
}

#[test]
fn a_route_preserves_a_mid_group_end() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut source = copy();
	routes.serve(source.consume());
	let mut sub = subscribe(&logical, Duration::ZERO);
	assert!(sub.poll_finished(&kio::Waiter::noop()).is_pending());
	let end = Position { group: 5, frame: 5 };
	source.finish_at(end).unwrap();
	assert_eq!(
		sub.poll_finished(&kio::Waiter::noop()).map(|result| result.unwrap()),
		Poll::Ready(end)
	);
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

/// A routed frame waiting on the flight that continues its evicted copy still follows the
/// front to a new route, which may already hold the rest.
#[test]
#[cfg(feature = "async")]
fn a_routed_frame_on_a_flight_follows_a_route_change() {
	let noop = kio::Waiter::noop();
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let requests = a.requests();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	let live = a.create_empty(group::Info { start: 0 }).unwrap();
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
		panic!("the arriving frame");
	};
	assert!(matches!(frame.poll_read_chunk(&noop), Poll::Ready(Ok(Some(chunk))) if chunk == payload[..2]));
	handle.shed_all();
	assert!(frame.poll_read_chunk(&noop).is_pending(), "boarding a flight");
	assert!(requests.poll_requested_fill(&noop).is_ready(), "a flight is asked");

	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), payload.clone())).unwrap();
	whole.finish().unwrap();
	routes.serve(b.consume());
	let mut rest = Vec::new();
	loop {
		match frame.poll_read_chunk(&noop) {
			Poll::Ready(Ok(Some(chunk))) => rest.extend_from_slice(&chunk),
			Poll::Ready(Ok(None)) => break,
			other => panic!("the rest from the new route: {:?}", other.map(|res| res.map(|_| ()))),
		}
	}
	assert_eq!(rest, payload[2..], "past the bytes already read");
	drop(arriving);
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

#[kio::test]
async fn a_declared_end_survives_a_swap_before_it_is_polled() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	let end = Position { group: 4, frame: 3 };
	a.finish_at(end).unwrap();
	let b = copy();
	routes.serve(b.consume());
	assert_eq!(
		sub.poll_finished(&kio::Waiter::noop()).map(Result::unwrap),
		Poll::Ready(end)
	);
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

/// A copy holding a group past an end another copy declared never fails the reader.
#[kio::test]
async fn content_past_the_declared_end_leaves_the_end() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	a.finish_at(Position::group(5)).unwrap();
	let b = copy();
	routes.serve(b.consume());
	write(&b, 4);
	assert_eq!(recv(&mut sub).start, 4);
	write(&b, 5);
	write(&b, 6);
	let _ = drain(&mut sub, false);
	assert_eq!(
		sub.poll_finished(&kio::Waiter::noop()).map(Result::unwrap),
		Poll::Ready(Position::group(5))
	);
}

/// A mid-group end another copy declared caps the group it falls in, even for frames
/// that arrive after the group was handed out.
#[kio::test]
async fn a_mid_group_end_caps_another_copys_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	a.finish_at(Position { group: 4, frame: 2 }).unwrap();
	let b = copy();
	routes.serve(b.consume());
	let mut group = b.create_empty(group::Info { start: 4 }).unwrap();
	group.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	// Frames past the end arrive only once the group is handed out.
	for frame in 1..4 {
		group.write_frame(Frame::new(ts(frame), b"x".as_ref())).unwrap();
	}
	group.finish().unwrap();
	assert_eq!(read(&mut reading), Some(b"x".to_vec()));
	assert_eq!(read(&mut reading), Some(b"x".to_vec()));
	assert_eq!(read(&mut reading), None);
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

#[kio::test]
async fn route_flaps_keep_one_copy_per_distinct_route() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let tracks = [copy(), copy()];
	routes.serve(tracks[0].consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&tracks[0], 0);
	let held = recv(&mut sub);
	for round in 0..32 {
		routes.serve(tracks[round % 2].consume());
		assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
		assert!(
			copies(&routes) <= 2,
			"round {round} retained {} copies",
			copies(&routes)
		);
	}
	// Returning to a route must not leave its old replacement cap in place.
	write(&tracks[1], 1);
	assert_eq!(recv(&mut sub).start, 1);
	routes.serve(tracks[0].consume());
	write(&tracks[0], 2);
	assert_eq!(recv(&mut sub).start, 2);
	drop(held);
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
}

/// As [`an_ended_copy_leaves_a_time_start_to_the_serving_copy`], for a reader that replaces
/// its ranges while its copy has failed: the replacement places them.
#[kio::test]
async fn an_ended_copy_leaves_replaced_ranges_to_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let ended = received_copy();
	routes.serve(ended.consume());
	write(&ended, 64);
	let mut live = subscribe(&logical, HOUR);
	let held = recv(&mut live);
	assert_eq!(held.start, 64);
	drop(held);
	// The failed copy holds a group at the new start, which still places nothing.
	write(&ended, 66);

	ended.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let ranges = live.subscription().with_ranges([track::Range {
		start: crate::track::Start::Time(66),
		end: None,
		..Default::default()
	}]);
	live.update(ranges).unwrap();
	assert_eq!(drain(&mut live, false), Vec::<u64>::new());
	assert_eq!(live.resolved_range(0), None);
	let serving = received_copy();
	routes.serve(serving.consume());
	write(&serving, 67);
	write(&serving, 66);
	let mut read = drain(&mut live, false);
	read.sort_unstable();
	assert_eq!(read, [66, 67]);
}

/// A switch off a failed copy asks the next for the reader's ranges as the reader placed
/// them, not where the failed copy's cache placed them, from the boundary that copy holds.
#[test]
fn a_switch_off_a_failed_copy_asks_for_ranges_as_the_reader_placed_them() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let ended = received_copy();
	routes.serve(ended.consume());
	write(&ended, 64);
	let mut live = subscribe(&logical, HOUR);
	assert_eq!(recv(&mut live).start, 64);
	write(&ended, 66);
	ended.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// The failed copy would place this inside group 64.
	let ranges = live.subscription().with_ranges([track::Range {
		start: crate::track::Start::Time(65),
		end: None,
		..Default::default()
	}]);
	live.update(ranges).unwrap();

	let serving = received_copy();
	routes.serve(serving.consume());
	let asked = serving.subscription().unwrap();
	assert_eq!(
		asked.ranges[0].start,
		crate::track::Start::Time(66),
		"not inside group 64"
	);
	assert_eq!(asked.resume, Some(Position::new(66, 1)));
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
	// The copy's aggregate, where a placed join's lag places nothing.
	let asked = next.subscription().unwrap();
	let placed = track::Start::Live {
		min: Some(Duration::ZERO),
		max: Some(HOUR),
	};
	assert_eq!(asked.ranges, [track::Range::from(placed)]);
	assert_eq!(asked.placed, [(0, 66)].into());
	assert_eq!(asked.start(), Some(66));
	assert_eq!(asked.max_age(), Some(HOUR));
	assert_eq!(asked.resume, Some(Position::new(66, 1)));
}

/// As [`Self::a_switch_off_a_failed_copy_asks_for_ranges_as_the_reader_placed_them`], with
/// the reader taking the update before the next route comes: the failed copy places
/// nothing then either.
#[test]
fn a_failed_copy_places_no_range_the_reader_updates() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let ended = received_copy();
	routes.serve(ended.consume());
	write(&ended, 64);
	let mut live = subscribe(&logical, HOUR);
	assert_eq!(recv(&mut live).start, 64);
	write(&ended, 66);
	ended.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// The failed copy would place this inside group 64.
	let ranges = live.subscription().with_ranges([track::Range {
		start: crate::track::Start::Time(65),
		end: None,
		..Default::default()
	}]);
	live.update(ranges).unwrap();
	let _ = live.poll_recv_group(&kio::Waiter::noop());

	let serving = received_copy();
	routes.serve(serving.consume());
	// Raised to the boundary, group 66, which the failed copy holds: not inside group 64.
	let asked = serving.subscription().unwrap();
	assert_eq!(asked.start(), Some(66));
	assert_eq!(asked.resume, Some(Position::new(66, 1)));
}

/// A route returned to after the reader moved on is asked to resume past what the reader
/// now holds, which only a whole ask carries.
#[test]
#[cfg(feature = "async")]
fn a_returning_route_resumes_past_the_reader_now() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(recv(&mut sub).start, 0);

	let b = copy();
	routes.serve(b.consume());
	assert_eq!(b.subscription().unwrap().resume, Some(Position::new(0, 1)));
	write(&b, 1);
	assert_eq!(recv(&mut sub).start, 1);
	routes.serve(a.consume());
	assert_eq!(a.subscription().unwrap().resume, Some(Position::new(1, 1)));
}

/// A failed copy's group held back for a placement goes out in key order once a later copy
/// in the same pass places the window below it, rather than being passed over.
#[kio::test]
async fn a_held_back_group_goes_out_once_a_later_copy_places_the_window() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let ended = received_copy();
	routes.serve(ended.consume());
	write(&ended, 64);
	let mut live = subscribe(&logical, HOUR);
	let held = recv(&mut live);
	assert_eq!(held.start, 64);

	ended.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let joined = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(64),
			end: None,
			..Default::default()
		}])
		.with_max(None);
	let mut joined = logical.consume().subscribe(joined).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut joined, true), Vec::<u64>::new());
	let serving = received_copy();
	write(&serving, 65);
	routes.serve(serving.consume());
	assert_eq!(drain(&mut joined, true), [64, 65]);
	drop(held);
}

/// Its old cap bounds a replaced copy's wire, not the reader's resolved end. Reusing
/// that copy must ask past the cap while keeping the reader's range and local bounds.
#[kio::test]
async fn a_returning_route_keeps_its_resolved_time_end() {
	let end = 10;
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	// The end resolves the reader's exclusive end at 11.
	for key in 2..=11 {
		write(&a, key);
	}
	write(&a, 1001);
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(2),
			end: Some(end),
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.await
		.unwrap()
		.with_range(2..3);
	let held = recv(&mut sub);
	assert_eq!(held.start, 2);
	assert_eq!(sub.next_in_range(11), None, "the reader resolved its end");
	sub.set_range(4..9);

	// A's copy, capped at the largest group it holds, drains the local range.
	let b = copy();
	routes.serve(b.consume());
	let mut drained = drain(&mut sub, false);
	drained.sort_unstable();
	assert_eq!(drained, [4, 5, 6, 7, 8], "end={end:?}");
	assert_eq!(copies(&routes), 2, "the held group keeps A's capped copy");

	routes.serve(a.consume());
	for key in [1, 12] {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "end={end:?}");
	// Widening the local cursor still respects the reader's resolved end.
	sub.set_range(4..);
	let mut widened = drain(&mut sub, false);
	widened.sort_unstable();
	assert_eq!(widened, [9, 10], "end={end:?}");
	drop(held);
}

/// A route capped while replaced and then returned to reads on to the end of the reader's
/// bounded range: the cap never becomes the range's own end. Mirrors the `@moq/net` "a
/// returning route keeps the reader's bounded end across its cap".
#[kio::test]
async fn a_returning_route_keeps_the_readers_bounded_end_across_its_cap() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(0),
			end: Some(100),
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription.clone())
		.now_or_never()
		.unwrap()
		.unwrap();
	let held = recv(&mut sub);
	assert_eq!(held.start, 0);

	let b = copy();
	routes.serve(b.consume());
	write(&b, 10);
	write(&b, 20);
	assert_eq!(drain(&mut sub, false), [20, 10]);

	routes.serve(a.consume());
	write(&a, 30);
	assert_eq!(drain(&mut sub, false), [30], "past the cap A had while replaced");
	// An update keeping the ranges asks A again with its own resolution of them.
	sub.update(subscription.prioritized(1)).unwrap();
	write(&a, 40);
	assert_eq!(drain(&mut sub, false), [40], "an update keeps the reader's end");
	open.finish().unwrap();
	drop(held);
}

/// A returning route resumes where a fresh copy would, and what it buffered while
/// replaced below what another route already handed out comes through the backfill:
/// the late group once, and nothing handed out again.
#[kio::test]
async fn a_returning_route_backfills_below_the_readers_newest() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let b = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	let held = recv(&mut sub);
	routes.serve(b.consume());
	write(&b, 10);
	write(&b, 20);
	assert_eq!(drain(&mut sub, false), [20, 10]);
	write(&a, 15);
	assert_eq!(copies(&routes), 2, "the held group keeps the first route");
	routes.serve(a.consume());
	assert_eq!(drain(&mut sub, false), [15]);
	write(&a, 21);
	assert_eq!(drain(&mut sub, false), [21]);
	drop(held);
}

#[kio::test]
async fn a_replaced_copy_is_not_kept_for_a_gap_outside_the_window() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	// Held before the reader subscribes, so the second range starts at group 2 itself.
	write(&a, 0);
	write(&a, 2);
	let subscription = Subscription::default()
		.with_ranges([track::Range::groups(0..1), track::Range::groups(2..4)])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [0, 2]);
	let b = copy();
	routes.serve(b.consume());
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
	assert_eq!(
		copies(&routes),
		1,
		"the only missing group, 1, is outside the reader's window"
	);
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

/// Releasing the front lets go of the copy it served, so that copy's route goes idle.
#[test]
fn a_released_front_serves_no_copy() {
	let routes = Producer::new();
	let consumer = routes.consume();
	let a = copy();
	routes.serve(a.consume());
	assert!(consumer.serving().is_some());
	routes.release();
	assert!(consumer.serving().is_none());
}

/// A parked copy no longer serves its reader: its clean end is not the track's, and the
/// reader follows the next route the front serves.
#[test]
fn a_parked_copys_end_leaves_the_reader_for_the_next_route() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	routes.park();
	let _a = a.finish().unwrap();
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());

	let b = copy();
	routes.serve(b.consume());
	write(&b, 1);
	assert_eq!(drain(&mut sub, false), [1]);
}

/// Retaining an old copy's cache does not keep a parked logical track live.
#[test]
fn a_parked_warm_cache_is_not_live() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let resumed = logical.consume();
	let source = copy();
	let mut warm = source.create_empty(group::Info { start: 2 }).unwrap();
	warm.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"2-0".as_ref()))
		.unwrap();
	warm.finish().unwrap();
	routes.serve(source.consume());
	assert!(resumed.is_live(), "a serving live copy is live");

	routes.park();
	assert!(source.consume().peek_group(2).is_some(), "the old copy stays warm");
	assert!(routes.consume().serving().is_none(), "no copy is spliced after it");
	assert!(!resumed.is_live(), "a parked warm cache is not live");

	let next = copy();
	routes.serve(next.consume());
	assert!(resumed.is_live(), "the next serving copy is live");
}

#[test]
#[cfg(feature = "async")]
fn a_reader_reads_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::ZERO);

	let mut group = a.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	group.finish().unwrap();

	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), None);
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
		let track = if routed { &logical } else { &a };
		let mut sub = track
			.consume()
			.subscribe(subscription.clone())
			.now_or_never()
			.unwrap()
			.unwrap();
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
			start: 0,
			end: None,
			delivered: &Delivered::default(),
		};
		assert!(!sub.has_unread_group(&unread), "routed={routed}: every group was read");
		write(&a, 4);
		assert!(sub.has_unread_group(&unread), "routed={routed}");
	}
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
		let track = if routed { &logical } else { &a };
		let sub = track
			.consume()
			.subscribe(subscription.clone())
			.now_or_never()
			.unwrap()
			.unwrap();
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

/// A front's reader counts the groups its budget skips, as a plain reader does.
#[test]
fn a_front_reader_counts_the_groups_its_budget_skips() {
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(if routed { &logical } else { &a }, Duration::from_secs(1));
		for second in 0..4 {
			append(&a, second * 1000);
		}
		assert_eq!(drain(&mut sub, true), [2000, 3000], "routed={routed}");
		assert_eq!(sub.take_stale().groups, 2, "routed={routed}");
		assert_eq!(sub.take_stale().groups, 0, "routed={routed}: counted once");
	}
}

#[test]
#[cfg(feature = "async")]
fn a_stalled_group_continues_from_the_replacement() {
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
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));

	// The replacement holds the whole group; the replaced route stays quiet.
	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	for (ms, frame) in [(0, b"a"), (1, b"b"), (2, b"c")] {
		whole.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
	}
	routes.serve(b.consume());

	assert_eq!(read(&mut reading), Some(b"c".to_vec()));
	whole.finish().unwrap();
	assert_eq!(read(&mut reading), None);
	assert!(
		sub.recv_group().now_or_never().is_none(),
		"the group was handed out twice"
	);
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

/// A group the replaced copy closed short (a FIN without GROUP_END) continues from the
/// replacement at the next frame, whichever of the close and the switch the reader sees
/// first, and ends where the replacement ends it.
#[test]
#[cfg(feature = "async")]
fn a_replaced_copys_short_group_continues_from_the_replacement() {
	for parked in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(300));

		let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
		short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		// Its end, too, is the replacement's.
		let mut finishing = reading.clone();
		if parked {
			assert!(reading.poll_read_frame(&kio::Waiter::noop()).is_pending());
		}
		short.finish().unwrap();

		let b = copy();
		let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
		for (ms, frame) in [(0, b"a"), (1, b"b"), (2, b"c")] {
			whole.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
		}
		routes.serve(b.consume());

		assert_eq!(read(&mut reading), Some(b"b".to_vec()), "parked={parked}");
		assert_eq!(read(&mut reading), Some(b"c".to_vec()), "parked={parked}");
		assert!(reading.poll_read_frame(&kio::Waiter::noop()).is_pending());
		assert!(finishing.poll_finished(&kio::Waiter::noop()).is_pending());
		whole.finish_at(3).unwrap();
		assert!(matches!(
			finishing.poll_finished(&kio::Waiter::noop()),
			Poll::Ready(Ok(1))
		));
		assert_eq!(read(&mut reading), None, "parked={parked}");
		assert_eq!(reading.end(), Some(3), "parked={parked}: whole from the replacement");
		assert!(sub.recv_group().now_or_never().is_none(), "handed out twice");
	}
}

/// A short group whose cache freed it once the reader drained it still reads on from the
/// replacement: what a copy's cache retains never decides what the reader gets.
#[test]
#[cfg(feature = "async")]
fn a_released_short_group_continues_from_the_replacement() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(300));

	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	short
		.finish()
		.unwrap()
		.handle()
		.abort(Error::Stream(StreamError::Old))
		.unwrap();

	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	for (ms, frame) in [(0, b"a"), (1, b"b")] {
		whole.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
	}
	whole.finish_at(2).unwrap();
	routes.serve(b.consume());

	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
	assert_eq!(reading.end(), Some(2), "whole from the replacement");
}

/// A group a copy closed short before its route failed waits for the route replacing it,
/// which reads it on, rather than ending where the failed copy closed it.
#[test]
#[cfg(feature = "async")]
fn a_short_group_on_a_failed_route_waits_for_the_next() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	short.finish().unwrap();
	let mut reading = recv(&mut sub);
	a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert!(
		reading.read_frame().now_or_never().is_none(),
		"waits for the next route"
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

/// A short group the replacement neither holds nor fetches ends where it closed once the
/// reader's budget gives up on it, where a stalled one fails as too old.
#[test]
#[cfg(feature = "async")]
fn a_short_group_ends_where_it_closed_once_stale() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, Duration::from_secs(2));
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	short.finish().unwrap();

	let b = copy();
	routes.serve(b.consume());
	for key in 1..=2 {
		let mut group = b.create_empty(group::Info { start: key * 1000 }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"b".as_ref())).unwrap();
		group.finish().unwrap();
	}
	assert!(reading.read_frame().now_or_never().is_none(), "not stale yet");

	let mut group = b.create_empty(group::Info { start: 3000 }).unwrap();
	group.write_frame(Frame::new(ts(3000), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), None);
}

/// A short group ends where it closed once no route can supply more: the replacement holds
/// no more of it, or none is left to ask.
#[test]
#[cfg(feature = "async")]
fn a_short_group_ends_once_no_route_holds_more() {
	// The replacement closed it at the same frame.
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	short.finish().unwrap();
	let mut reading = recv(&mut sub);
	let b = copy();
	let mut also = b.create_empty(group::Info { start: 0 }).unwrap();
	also.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	also.finish().unwrap();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), None);

	// No route is left to ask.
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	short.finish().unwrap();
	let mut reading = recv(&mut sub);
	drop(routes);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), None);

	// The copy being read still serves: its close stands.
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	short.finish().unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), None);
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
	let demand = front.subscription().unwrap();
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
	let _held = routes.subscribe(&b.consume(), track.subscription().unwrap(), 1);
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

/// A plain reader of a compressed group inflates from frame 0, so the replacement that
/// fetches only the rest adopts the failed route's compressed head.
#[test]
#[cfg(feature = "async")]
fn a_failed_compressed_group_continues_from_the_replacement() {
	let info = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let compressed = || track::Producer::new(Arc::new(broadcast::Info::default()), "video", info.clone());
	let routes = Producer::new();
	let logical = track::Request::new(Arc::new(broadcast::Info::default()), "video")
		.routes(routes.consume())
		.accept(info.clone());
	let a = compressed();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let frames: Vec<Vec<u8>> = (0..3)
		.map(|index| format!("{index}{}", "z".repeat(64)).into())
		.collect();

	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), frames[0].clone())).unwrap();
	open.write_frame(Frame::new(ts(1), frames[1].clone())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading).as_ref(), Some(&frames[0]));
	assert_eq!(read(&mut reading).as_ref(), Some(&frames[1]));
	open.handle().abort(Error::Dropped).unwrap();

	let b = compressed();
	let dynamic = b.requests();
	routes.serve(b.consume());
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!((request.key(), request.frame_start()), (0, 2));
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(2), frames[2].clone())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut reading).as_ref(), Some(&frames[2]));
	assert_eq!(read(&mut reading), None);
	assert_eq!(read_cached(&b.consume(), 0), frames);
}

/// A slice that inflates to other than its declared size fails a plain read of the
/// logical track, instead of resuming it from the copy that failed, forever.
#[test]
#[cfg(feature = "async")]
fn a_malformed_compressed_frame_fails_the_read() {
	let info = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let routes = Producer::new();
	let logical = track::Request::new(Arc::new(broadcast::Info::default()), "video")
		.routes(routes.consume())
		.accept(info.clone());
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
	let logical = track::Request::new(broadcast.clone(), "video")
		.routes(routes.consume())
		.accept(info.clone());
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

#[test]
#[cfg(feature = "async")]
fn a_half_read_frame_continues_from_the_replacement() {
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

	// The route dies mid-frame, and the replacement holds the frame whole.
	drop(frame);
	a.clone().abort(Error::Dropped).unwrap();
	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), b"abcd".as_ref())).unwrap();
	routes.serve(b.consume());

	assert_eq!(
		&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..],
		b"cd"
	);
	assert!(chunks.read_chunk().now_or_never().unwrap().unwrap().is_none());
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
/// refusal is itself a delivery failure: then it waits for the next route.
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

#[test]
#[cfg(feature = "async")]
fn private_observer_follows_routed_fetch_without_double_metering() {
	let registry = stats::Registry::private_media();
	let session = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(crate::Path::empty()));
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let consumer = logical
		.consume()
		.with_stats(session.egress(crate::Path::from_static("test")));
	let mut first = consumer.fetch_group(5, None);
	let mut second = consumer.fetch_group(5, None);
	assert!((&mut first).now_or_never().is_none());
	assert!((&mut second).now_or_never().is_none());
	let req = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert!(dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending());
	let mut group = req.accept(crate::track::Info::timed()).unwrap().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
		.unwrap();
	group.finish().unwrap();
	assert!(first.now_or_never().unwrap().is_ok());
	assert!(second.now_or_never().unwrap().is_ok());
	assert!(consumer.fetch_group(5, None).now_or_never().unwrap().is_ok());
	let snap = registry.snapshot();
	let events: std::collections::HashMap<_, _> = snap.private_retrieval().unwrap().collect();
	assert_eq!(events["fill_queued"], 1);
	assert_eq!(events["fill_joined"], 1);
	assert_eq!(events["cache_selected"], 1);
	assert_eq!(events["reader_returned"], 3);
	let logical = snap
		.traffic()
		.into_iter()
		.find(|(_, side, _)| *side == stats::Role::Publisher)
		.unwrap()
		.2;
	assert_eq!(logical.fetches, 3);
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

/// A drop judges the serving route's subscription, not whether the group exists, so a
/// fetched group it drops still waits on that route's fetch of the rest.
#[test]
#[cfg(feature = "async")]
fn a_fetched_group_outlives_the_serving_routes_drop() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut fetched = logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap();
	assert_eq!(
		fetched.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
		b"a".as_ref()
	);

	let b = copy();
	let dynamic = b.requests();
	routes.serve(b.consume());
	b.drop_groups(0..1);
	assert!(fetched.read_frame().now_or_never().is_none());
	let pending = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert!(fetched.read_frame().now_or_never().is_none());
	let mut rest = pending.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut fetched), Some(b"b".to_vec()));
	assert_eq!(read(&mut fetched), None);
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
		assert!(
			fetched.read_frame().now_or_never().is_none(),
			"dropped={dropped}: the fetch of the rest is unanswered"
		);

		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		request.reject(Error::Stream(StreamError::Cancel));
		let res = fetched.read_frame().now_or_never();
		match dropped {
			true => assert!(matches!(res, Some(Err(Error::Stream(StreamError::Cancel)))), "{res:?}"),
			false => assert!(res.is_none(), "b's subscription may still deliver it: {res:?}"),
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
		request.reject(Error::Stream(StreamError::Cancel));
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
fn unlimited(logical: &track::Producer) -> track::Subscriber {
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
}

/// A skip the new serving copy declared below its floor before the reader resolved that
/// copy's subscription is reported by the drop poll that resolves it: nothing wakes the
/// reader again for a skip already declared.
#[test]
fn a_skip_below_an_unresolved_serving_copys_floor_is_reported_at_once() {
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
	b.skip_groups(1..3);
	routes.serve(b.consume());
	let mut skips = Vec::new();
	while let Poll::Ready((run, hole)) = sub.poll_drop(&kio::Waiter::noop()) {
		if matches!(hole, track::Hole::Skip) {
			skips.push(run);
		}
	}
	assert!(skips.contains(&(1..3)), "{skips:?}");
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

/// A switch with nothing held to split at drops the copies it replaces at once, and keeps
/// their skips.
#[expect(clippy::single_range_in_vec_init, reason = "the skipped runs are a list, here one")]
#[test]
fn a_switch_with_no_boundary_keeps_the_replaced_copys_skips() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	a.skip_groups(0..3);
	let mut b = wire_copy();
	routes.serve(b.consume());
	write(&b, 3);
	b.finish_at(Position::group(4)).unwrap();
	assert_eq!(drain_skips(&mut sub), [0..3]);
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

/// A switch with no reader on the track keeps the skips the copy it replaces declared, so
/// a reader joining later is told of them.
#[test]
fn a_switch_with_no_reader_keeps_the_replaced_copys_skips() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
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
	assert!(drain_skips(&mut late).contains(&(1..3)));
}

/// A reader leaving the copy the front serves leaves that copy's skips to the front, which
/// keeps them as it parks the copy, so a reader joining while it is parked knows of them.
#[test]
fn a_parked_copys_skips_reach_a_reader_joining_while_parked() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let first = unlimited(&logical);
	write(&a, 0);
	a.skip_groups(1..3);
	write(&a, 3);
	drop(first);
	routes.park();
	let late = history(&logical);
	assert!(late.is_skipped(1..3));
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

/// A replaced copy's skips reach a reader only within its bounds: the copy's track holds
/// skips other readers asked about, which this one never did.
#[expect(clippy::single_range_in_vec_init, reason = "the skipped runs are a list, here one")]
#[test]
fn a_kept_skip_stays_within_the_readers_bounds() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical).with_range(2..);
	a.skip_groups(0..3);
	write(&a, 3);
	let mut b = wire_copy();
	write(&b, 3);
	write(&b, 4);
	routes.serve(b.consume());
	b.finish_at(Position::group(5)).unwrap();
	assert_eq!(drain_skips(&mut sub), [2..3], "nothing below the reader's floor");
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

/// A skip the front's record shed under pool pressure is unknown again: a reader joining
/// later neither reports nor answers it as skipped, so its subscription to the serving route
/// asks upstream for it.
#[test]
fn a_shed_skip_is_unknown_again() {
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
	assert_eq!(routes.skips.hole_end(1), Some(3), "kept as `a` was replaced");
	routes.skips.forget();
	let mut late = history(&logical);
	b.finish_at(Position::group(5)).unwrap();
	assert!(!late.is_skipped(1..3));
	assert_eq!(late.skipped_below(3), 0);
	assert_eq!(drain_skips(&mut late), []);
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
/// only that copy holds (`ResumeReader.tla`'s `CleanEndIsComplete`).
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

/// A session's copy whose info is still in flight, and its fetch handler.
fn pending_copy() -> (track::Request, track::Requests) {
	let request = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	let dynamic = request.requests();
	(request, dynamic)
}

/// The logical track `routes` serves, before any copy is spliced.
fn unaccepted(routes: &Producer) -> track::Request {
	track::Request::new(Arc::new(broadcast::Info::default()), "video").routes(routes.consume())
}

/// A fetch reaches the copy whose info is in flight at once, but its group is handed out
/// only once the front splices that copy.
#[test]
#[cfg(feature = "async")]
fn a_fetch_goes_to_a_staged_copy_before_its_info() {
	let routes = Producer::new();
	let logical = unaccepted(&routes);
	let (request, dynamic) = pending_copy();
	let staged = routes.stage(request.consume());
	let mut fetching = logical.consume().fetch_group(0, None);
	assert!((&mut fetching).now_or_never().is_none());
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("the fetch reached the staged copy")
		.unwrap()
		.expect("a live track");

	let copy = request.accept(crate::track::Info::timed());
	let mut group = fill
		.accept(0, crate::track::Info::timed())
		.unwrap()
		.expect("a fresh group");
	group.write_frame(Frame::new(ts(0), b"early".as_ref())).unwrap();
	group.finish().unwrap();
	assert!(
		(&mut fetching).now_or_never().is_none(),
		"a group is never handed out before its copy's info passes"
	);

	let _logical = logical.accept(crate::track::Info::timed());
	routes.splice(copy.consume(), staged);
	let mut fetched = fetching.now_or_never().expect("spliced").unwrap();
	assert_eq!(read(&mut fetched), Some(b"early".to_vec()));
}

/// A staged copy withdrawn before it is spliced (its info refused) answers nothing: the
/// fetch asks the next route.
#[test]
#[cfg(feature = "async")]
fn a_withdrawn_stage_refetches_from_the_next_route() {
	let routes = Producer::new();
	let logical = unaccepted(&routes);
	let (refused, refused_dynamic) = pending_copy();
	let staged = routes.stage(refused.consume());
	let mut fetching = logical.consume().fetch_group(0, None);
	assert!((&mut fetching).now_or_never().is_none());
	let fill = refused_dynamic
		.requested_fill()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("a live track");
	let wrong = refused.accept(crate::track::Info::timed());
	let mut group = fill
		.accept(0, crate::track::Info::timed())
		.unwrap()
		.expect("a fresh group");
	group.write_frame(Frame::new(ts(0), b"wrong".as_ref())).unwrap();
	group.finish().unwrap();
	drop(staged);
	drop(wrong);

	let (request, dynamic) = pending_copy();
	let staged = routes.stage(request.consume());
	assert!((&mut fetching).now_or_never().is_none());
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.expect("asked again of the next route")
		.unwrap()
		.expect("a live track");
	let copy = request.accept(crate::track::Info::timed());
	let mut group = fill
		.accept(0, crate::track::Info::timed())
		.unwrap()
		.expect("a fresh group");
	group.write_frame(Frame::new(ts(0), b"right".as_ref())).unwrap();
	group.finish().unwrap();
	let _logical = logical.accept(crate::track::Info::timed());
	routes.splice(copy.consume(), staged);
	let mut fetched = fetching.now_or_never().expect("spliced").unwrap();
	assert_eq!(read(&mut fetched), Some(b"right".to_vec()));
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

/// What a staged copy answered is handed out only if that copy is spliced: once another
/// copy serves instead, the fetch asks that one.
#[test]
#[cfg(feature = "async")]
fn a_fetch_asks_the_serving_copy_over_a_stage_never_spliced() {
	let routes = Producer::new();
	let logical = unaccepted(&routes);
	let (request, dynamic) = pending_copy();
	let _staged = routes.stage(request.consume());
	let mut fetching = logical.consume().fetch_group(0, None);
	assert!((&mut fetching).now_or_never().is_none());
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("a live track");
	let _staged_copy = request.accept(crate::track::Info::timed());
	let mut group = fill
		.accept(0, crate::track::Info::timed())
		.unwrap()
		.expect("a fresh group");
	group.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	group.finish().unwrap();
	assert!((&mut fetching).now_or_never().is_none());

	let _logical = logical.accept(crate::track::Info::timed());
	let b = copy();
	let b_dynamic = b.requests();
	routes.serve(b.consume());
	assert!(
		(&mut fetching).now_or_never().is_none(),
		"the stage's answer is not handed out"
	);
	let fill = b_dynamic
		.requested_fill()
		.now_or_never()
		.expect("asked of the serving copy")
		.unwrap()
		.expect("a live track");
	let mut group = fill
		.accept(0, crate::track::Info::timed())
		.unwrap()
		.expect("a fresh group");
	group.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	group.finish().unwrap();
	let mut fetched = fetching.now_or_never().expect("answered").unwrap();
	assert_eq!(read(&mut fetched), Some(b"x".to_vec()));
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

/// The serving copy's drop is reported once, while a route failure is no verdict:
/// another route may still deliver the group.
#[test]
fn a_resumed_reader_reports_what_its_serving_copy_gives_up() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	assert_eq!(dropped(&mut sub), []);

	// The upstream subscription feeding the copy dropped it for itself alone: the copy's
	// handler is asked for it again.
	let _handler = a.requests();
	a.drop_received(1..2, Vec::new());
	assert_eq!(dropped(&mut sub), []);
	a.drop_groups(2..4);
	assert_eq!(dropped(&mut sub), [(2..4, StreamError::NotFound)]);
	assert_eq!(dropped(&mut sub), []);
	write(&a, 3);
	write(&a, 4);
	assert_eq!(drain(&mut sub, false), [4, 3]);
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

/// The boundary group the serving copy gave up waits while a copy it replaced may still
/// deliver it, and goes out once that copy is past the reader's budget, a budget after
/// the serving copy holds a newer group.
#[kio::test]
async fn a_drop_waits_while_a_replaced_copy_may_still_deliver_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(1));
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	assert_eq!(dropped(&mut sub), []);
	// Group 1 is the boundary, still arriving on the old route.
	let mut open = a.create_empty(group::Info { start: 1 }).unwrap();
	open.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();

	let b = copy();
	routes.serve(b.consume());
	// Only the new route gave group 1 up; the old one still holds it.
	b.drop_groups(1..2);
	assert_eq!(dropped(&mut sub), []);
	// The boundary group is the latest, so nothing is past the budget until a newer one.
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(dropped(&mut sub), []);
	write(&b, 2);
	assert_eq!(dropped(&mut sub), []);

	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(dropped(&mut sub), [(1..2, StreamError::NotFound)]);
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

/// A run the serving copy gave up as stale itself waits like any drop while a replaced copy
/// may still deliver it, then goes out: no new upstream subscription supersedes it.
#[kio::test]
async fn a_held_back_stale_run_judged_here_is_reported() {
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
	b.give_up(1..2, track::Hole::stale(budget));
	write(&b, 2);
	assert_eq!(dropped(&mut sub), []);
	kio::clock::sleep(budget / 2).await;
	assert_eq!(dropped(&mut sub), [], "the old route may still deliver it");
	kio::clock::sleep(budget / 2).await;
	assert_eq!(dropped(&mut sub), [(1..2, StreamError::Old)]);
}

/// A run a replaced route held back is dropped with that route: the route serving next
/// may still deliver it.
#[test]
fn a_drop_a_replaced_route_held_back_is_no_verdict_on_the_next() {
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
	// Held back: the copy b replaced may still deliver group 1.
	b.drop_groups(1..2);
	assert_eq!(dropped(&mut sub), []);

	let c = copy();
	routes.serve(c.consume());
	b.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	assert_eq!(dropped(&mut sub), []);
	assert_eq!(drain(&mut sub, false), [1]);
	write(&c, 2);
	assert_eq!(drain(&mut sub, false), [2]);
	assert_eq!(dropped(&mut sub), []);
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

/// A lowered start judges by the route serving now, though no read synced the reader to it
/// yet: a lookup by a stale generation finds no serving copy and passes the verdict by.
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_judges_by_the_route_serving_now() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	a.drop_groups(1..2);
	let b = copy();
	b.drop_groups(1..2);
	routes.serve(b.consume());
	let settled: Vec<_> = (settled_drops(&sub, 1..2).into_iter())
		.map(|(run, hole)| (run, hole.error()))
		.collect();
	assert_eq!(settled, [(1..2, StreamError::NotFound)]);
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

/// A lowered start walks many kept skips interleaved with the serving copy's stale verdicts
/// that do not settle the reader, scanning those verdicts only up to each next skip.
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_walks_kept_skips_among_unsettled_verdicts() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	const SKIPS: u64 = 30_000;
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
		let mut sub = subscribe(if routed { &logical } else { &a }, HOUR);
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

/// A run the serving copy's own cursor wrote off as stale is its verdict, not a received one
/// a new upstream subscription supersedes: it is still reported after the copy lets go of a
/// stale run its upstream judged.
#[kio::test]
async fn a_stale_run_judged_here_outlives_a_superseded_one() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let budget = Duration::from_secs(1);
	let mut sub = subscribe(&logical, budget);
	assert_eq!(dropped(&mut sub), []);
	write(&a, 2000);
	assert_eq!(drain(&mut sub, false), [2000]);
	// Lands late, then ages past the budget under 2000: the copy writes it off.
	write(&a, 3);
	a.drop_groups(1..2);
	kio::clock::sleep(budget * 2).await;
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	let first = sub
		.poll_drop(&kio::Waiter::noop())
		.map(|(run, hole)| (run, hole.error()));
	assert_eq!(first, Poll::Ready((0..1, StreamError::Old)));
	// The upstream judged 5000 stale, then a new upstream subscription superseded it.
	a.give_up(5000..5001, track::Hole::stale(budget));
	a.supersede_stale();
	assert_eq!(
		dropped(&mut sub),
		[(1..2, StreamError::NotFound), (2..2000, StreamError::Old)]
	);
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

/// A reader floored at the last sequence holds back nothing for a replaced copy that may
/// still deliver, since nothing it may deliver is in range.
#[test]
fn a_reader_floored_at_the_last_sequence_reports_no_drop() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	let b = copy();
	routes.serve(b.consume());
	let mut sub = sub.with_range(u64::MAX..);
	assert_eq!(dropped(&mut sub), []);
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

/// A replaced route that only stalled lends the replacement its head the same way.
#[test]
#[cfg(feature = "async")]
fn a_stalled_route_lends_its_head_to_the_replacement() {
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
	let dynamic = b.requests();
	routes.serve(b.consume());
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!(request.frame_start(), 1);
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);

	assert_eq!(read_cached(&b.consume(), 0), [b"a".to_vec(), b"b".to_vec()]);
}

/// Cache policy dropping a group frees its frames: nothing is kept for a successor.
#[test]
#[cfg(feature = "async")]
fn an_evicted_group_hands_nothing_to_the_replacement() {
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
	open.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();

	let b = copy();
	let dynamic = b.requests();
	routes.serve(b.consume());
	assert!(fetched.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!(request.frame_start(), 1);
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut fetched), Some(b"b".to_vec()));
	assert_eq!(read(&mut fetched), None);
	let _whole = b.consume().fetch_group(0, None);
	assert!(
		dynamic.requested_fill_group().now_or_never().is_some(),
		"the head was not kept"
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

/// The same holds for a plain reader of a compressed group whose inflated copy shed the
/// frame while the stored slice stays.
#[test]
#[cfg(feature = "async")]
fn a_fetched_plain_reader_past_a_shed_inflated_front_gets_evicted() {
	let info = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let routes = Producer::new();
	let a = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info.clone());
	routes.serve(a.consume());
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	let mut drain = open.consume();
	// Two frames that compress to almost nothing, but inflate past the tail together.
	for _ in 0..2 {
		open.write_frame(Frame::new(ts(0), vec![0u8; 31 << 20])).unwrap();
		assert!(read(&mut drain).is_some());
	}
	let logical = track::Request::new(Arc::new(broadcast::Info::default()), "video")
		.routes(routes.consume())
		.accept(info);
	let mut fetched = logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap();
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

#[test]
#[cfg(feature = "async")]
fn a_group_both_routes_deliver_is_handed_out_once() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let b = copy();
	for (track, keys) in [(&a, 0..2), (&b, 0..3)] {
		for key in keys {
			let mut group = track.create_empty(group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
			group.finish().unwrap();
		}
	}

	assert_eq!(recv(&mut sub).start, 1);
	assert_eq!(recv(&mut sub).start, 0);
	routes.serve(b.consume());
	assert_eq!(recv(&mut sub).start, 2);
	assert!(sub.recv_group().now_or_never().is_none());
}

/// The largest follows the serving copy across a failover without moving back,
/// and ends only with the route.
#[test]
#[cfg(feature = "async")]
fn largest_follows_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 3);
	assert_eq!(sub.largest().now_or_never(), Some(Some(Position::group(3))));

	// The route fails: its copy's stream ends, the logical track's does not.
	a.clone().abort(Error::Dropped).unwrap();
	assert!(sub.largest().now_or_never().is_none());

	// The replacement starts behind what is already known.
	let b = copy();
	write(&b, 2);
	routes.serve(b.consume());
	assert!(sub.largest().now_or_never().is_none());
	write(&b, 4);
	assert_eq!(sub.largest().now_or_never(), Some(Some(Position::group(4))));

	routes.end(Ok(()));
	drop(b);
	assert_eq!(sub.largest().now_or_never(), Some(None));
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
	assert!(consumer.poll_grouped(&noop).is_pending(), "no copy serves");
	let a = copy();
	routes.serve(a.consume());
	assert!(consumer.poll_grouped(&noop).is_pending(), "the copy holds no group");
	write(&a, 0);
	assert!(consumer.poll_grouped(&noop).is_ready());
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
	impl futures::task::ArcWake for Flag {
		fn wake_by_ref(flag: &Arc<Self>) {
			flag.0.store(true, Ordering::SeqCst);
		}
	}

	let routes = Producer::new();
	let mut consumer = logical(&routes).consume();
	let flag = Arc::new(Flag(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(futures::task::waker(flag.clone()));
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
	let Poll::Ready(Ok(Some(reserved))) = sub.poll_peek_group(ordered, track::Pick::Next, &kio::Waiter::noop()) else {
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

/// A front's key-order reader holds back a gap above a time start its serving copy still
/// waits to place, as a plain reader does: the group containing it may land below the gap.
#[test]
fn a_front_holds_a_gap_above_a_waiting_time_start() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let serving = received_copy();
	serving.anchored();
	routes.serve(serving.consume());
	write(&serving, 2000);
	serving.drop_groups(1500..1600);
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(1500),
			end: None,
			..Default::default()
		}])
		.with_max(None);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let waiter = kio::Waiter::noop();
	let mut read = || -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = sub.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, .. } => format!("gap {range:?}"),
			});
		}
		items
	};
	assert_eq!(read(), Vec::<String>::new(), "the gap waits on the start");
	serving.time_starts([(1500, Some(1000))]);
	write(&serving, 1000);
	serving.skip_groups(1001..1500);
	serving.skip_groups(1600..2000);
	assert_eq!(read(), ["group 1000", "gap 1500..1600", "group 2000"]);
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
	let holes = [track::Hole::Drop, track::Hole::stale(HOUR), track::Hole::superseded()];
	// The copy's own lowest group, if any, and where the read starts.
	for (below, from) in [(None, 0), (None, 1), (Some(0), 1)] {
		for hole in &holes {
			let case = format!("{hole:?}, {below:?} from {from}");
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = received_copy();
			if let Some(key) = below {
				write(&a, key);
			}
			routes.serve(a.consume());
			let subscription = Subscription::default()
				.with_ranges([track::Range::groups(from..)])
				.with_max(HOUR);
			let front = logical.consume().subscribe(subscription.clone());
			let mut front = front.now_or_never().unwrap().unwrap().ordered();
			let plain = a.consume().subscribe(subscription);
			let mut plain = plain.now_or_never().unwrap().unwrap().ordered();
			// A time start at `from` places at the group below it, when the copy holds one.
			let first: Vec<String> = below.iter().map(|key| format!("group {key}")).collect();
			assert_eq!(read(&mut front), first, "front: {case}");
			assert_eq!(read(&mut plain), first, "plain: {case}");
			a.give_up(from..4, hole.clone());
			write(&a, 4);
			let expected = [format!("gap {:?}", from..4), "group 4".to_string()];
			let (front, plain) = (read(&mut front), read(&mut plain));
			assert_eq!(front, plain, "front vs plain: {case}");
			assert_eq!(front, expected, "front: {case}");
		}
	}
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

/// A front's ordered read reports its serving copy's refusal of a range before a group it
/// holds that another range covers, keeping the group, as a plain read does.
#[test]
fn a_fronts_held_group_waits_behind_its_copys_refusal() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	routes.serve(a.consume());
	let since = |times: &[u64]| {
		Subscription::default()
			.with_ranges(times.iter().map(|&time| crate::track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}))
			.with_max(None)
	};
	let mut ordered = logical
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

/// A front's key-order reader reports a group that lands on its copy after the read passed
/// its key, as old, with when it landed, and never one it handed out. A key the copy's
/// publisher never produced is waited for within the budget, then passed.
#[test]
fn a_front_reports_a_late_arrival_as_a_gap() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	// Held, so the publisher may still create a key below its newest group.
	let _requests = a.requests();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, SHORT).ordered();
	let waiter = kio::Waiter::noop();
	let read = |sub: &mut track::Ordered| -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = sub.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, landed } => {
					format!("gap {range:?} ({error}, landed {})", landed.is_some())
				}
			});
		}
		items
	};
	write(&a, 0);
	write(&a, 5);
	assert_eq!(read(&mut sub), ["group 0"], "1 may still be created");
	elapse(&a, 2 * SHORT);
	assert_eq!(read(&mut sub), ["group 5"]);
	write(&a, 3);
	assert_eq!(read(&mut sub), ["gap 3..4 (old, landed true)"]);
	write(&a, 6);
	assert_eq!(read(&mut sub), ["group 6"]);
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

/// A front served by another front reports a late arrival on the inner copy too.
#[test]
fn a_nested_front_reports_a_late_arrival_as_a_gap() {
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let b = copy();
	// Held, so the publisher may still create a key below its newest group.
	let _requests = b.requests();
	inner_routes.serve(b.consume());
	let routes = Producer::new();
	let outer = logical(&routes);
	routes.serve(inner.consume());
	let mut sub = subscribe(&outer, SHORT).ordered();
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
	write(&b, 0);
	write(&b, 5);
	assert_eq!(read(&mut sub), ["group 0"], "1 may still be created");
	elapse(&b, 2 * SHORT);
	assert_eq!(read(&mut sub), ["group 5"]);
	write(&b, 3);
	assert_eq!(read(&mut sub), ["gap 3..4 (old)"]);
}

/// A group the window names under the local floor never lands on a copy, so it is no reason
/// to hold an ordered copy's cursor on a group the window leaves out.
#[test]
fn an_ordered_reader_owes_no_window_group_under_its_local_floor() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	routes.serve(a.consume());
	write(&a, 10);
	let mut open = a.create_empty(group::Info { start: 100 }).unwrap();
	open.write_frame(Frame::new(ts(100), b"x".as_ref())).unwrap();
	let subscription = Subscription::default()
		.with_ranges([
			track::Range {
				start: crate::track::Start::Time(10),
				end: Some(10),
				..Default::default()
			},
			track::Range {
				start: crate::track::Start::Time(100),
				end: Some(200),
				..Default::default()
			},
		])
		.with_max(None);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
		.with_range(60..);
	// The window resolves before any group is read.
	assert_eq!(peek(&mut sub, true).key(), 100);
	let starts: Vec<_> = sub
		.resolved_keys([0, 1])
		.into_iter()
		.map(|at| at.map(|at| at.start))
		.collect();
	assert_eq!(starts, [Some(10), Some(100)]);

	// The replacement places time 100 at group 80, the newest it holds at or before it, which
	// the window leaves out. Group 10 is still owed, but under the local floor.
	a.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// Published in order, so its ordered cursor waits on no group between.
	let b = copy();
	append(&b, 80);
	append(&b, 120);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, true), [120]);
}

/// A window group the replacement declares skipped never lands on it, so it is no reason to
/// hold its ordered cursor on a group the window leaves out.
#[test]
fn an_ordered_reader_owes_no_window_group_its_copy_declares_skipped() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	routes.serve(a.consume());
	write(&a, 10);
	let mut open = a.create_empty(group::Info { start: 100 }).unwrap();
	open.write_frame(Frame::new(ts(100), b"x".as_ref())).unwrap();
	let subscription = Subscription::default()
		.with_ranges([
			track::Range {
				start: crate::track::Start::Time(10),
				end: Some(30),
				..Default::default()
			},
			track::Range {
				start: crate::track::Start::Time(100),
				end: Some(200),
				..Default::default()
			},
		])
		.with_max(None);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(peek(&mut sub, true).key(), 10);
	assert_eq!(drain(&mut sub, true), [10]);

	// The replacement places time 100 at group 80, which the window leaves out, and skips the
	// rest of the first range. Published in order, so its ordered cursor waits on no group
	// between.
	a.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let b = copy();
	b.skip_groups(11..31);
	append(&b, 80);
	append(&b, 120);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, true), [120]);
}

/// A failed copy receives nothing more, so a window group under its cursor is no reason to
/// hold it: it hands out what it holds and its failure is judged.
#[test]
fn an_ordered_reader_does_not_hold_a_failed_copy_for_a_group_it_can_no_longer_receive() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	routes.serve(a.consume());
	write(&a, 10);
	let mut open = a.create_empty(group::Info { start: 100 }).unwrap();
	open.write_frame(Frame::new(ts(100), b"x".as_ref())).unwrap();
	let subscription = Subscription::default()
		.with_ranges([
			track::Range {
				start: crate::track::Start::Time(10),
				end: Some(30),
				..Default::default()
			},
			track::Range {
				start: crate::track::Start::Time(100),
				end: Some(200),
				..Default::default()
			},
		])
		.with_max(None);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(peek(&mut sub, true).key(), 10);
	assert_eq!(drain(&mut sub, true), [10]);

	// The replacement holds group 80, which the window leaves out, then fails without 11 to
	// 30 ever landing on it.
	a.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let b = received_copy();
	write(&b, 80);
	write(&b, 120);
	routes.serve(b.consume());
	// Open, it may still receive 11 to 30, which the failed copy no longer can: the switch
	// asks it for them, and its cursor stays on 80.
	assert_eq!(drain(&mut sub, true), [0u64; 0]);
	b.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(drain(&mut sub, true), [120]);
}

/// A late arrival the reader's ranges leave out is no gap of its own: it is neither reported
/// nor held, and widening the ranges does not report it later, as the read never goes back.
#[test]
fn a_front_ignores_a_late_arrival_its_ranges_exclude() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR).ordered().with_range(50..);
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
	write(&a, 50);
	write(&a, 60);
	a.skip_groups(51..60);
	assert_eq!(read(&mut sub), ["group 50", "group 60"]);
	for key in (0..40).step_by(2) {
		write(&a, key);
		assert!(read(&mut sub).is_empty(), "group {key} is outside the ranges");
	}
	let mut sub = sub.with_range(..);
	let widened = read(&mut sub);
	assert!(
		widened.is_empty(),
		"an ordered read never goes back, so widening reports no gap and returns no group: {widened:?}"
	);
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

/// A reader that ran out of a finished track under a cap and ranges short of its last
/// group reads that group once both widen past it, whichever widens last, as a
/// publisher's reader does when an update reaches for the rest of an ended track.
#[test]
fn a_widened_reader_reads_a_finished_tracks_group_it_ran_out_before() {
	for ranges_first in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let mut a = copy();
		routes.serve(a.consume());
		write(&a, 407);
		a.finish_at(Position::group(408)).unwrap();
		let history = Subscription::default()
			.with_ranges([track::Range {
				start: crate::track::Start::Time(0),
				end: Some(406),
				..Default::default()
			}])
			.with_max(HOUR);
		let sub = logical.consume().subscribe(history).now_or_never().unwrap().unwrap();
		let mut sub = sub.with_range(0..407);
		let Poll::Ready(ended) = sub.poll_recv_group(&kio::Waiter::noop()) else {
			panic!("the history read ends")
		};
		assert!(ended.unwrap().is_none(), "ranges_first={ranges_first}");

		let everything = sub.subscription().with_ranges([track::Range {
			start: crate::track::Start::Oldest,
			end: None,
			..Default::default()
		}]);
		let mut sub = match ranges_first {
			true => {
				sub.update(everything).unwrap();
				assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "the cap still ends at 407");
				sub.with_range(0..)
			}
			false => {
				let mut sub = sub.with_range(0..);
				assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "the ranges still end at 407");
				sub.update(everything).unwrap();
				sub
			}
		};
		assert_eq!(drain(&mut sub, false), [407], "ranges_first={ranges_first}");
	}
}

/// Lowering a resumed reader's floor offers the groups below the old floor that only a
/// copy it already let go cached: the serving route is asked for just those, whether it
/// caches them or gets them once asked. An ordered reader never goes back, so it asks
/// for nothing.
#[test]
fn a_lowered_floor_asks_the_serving_route_for_a_released_copys_groups() {
	for (cached, ordered) in [(true, false), (false, false), (true, true)] {
		let case = format!("cached={cached}, ordered={ordered}");
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = history(&logical).with_range(4..);
		for key in 0..6 {
			write(&a, key);
		}
		let held: &[u64] = if ordered { &[4, 5] } else { &[5, 4] };
		assert_eq!(drain(&mut sub, ordered), held, "{case}");

		let b = copy();
		if cached {
			for key in 0..6 {
				write(&b, key);
			}
		}
		routes.serve(b.consume());
		write(&b, 6);
		assert_eq!(drain(&mut sub, ordered), [6]);
		assert_eq!(copies(&routes), 1, "the replaced copy is let go: {case}");
		assert_eq!(b.subscription().unwrap().start(), Some(5));

		let mut sub = sub.with_range(1..).with_range(4..).with_range(1..);
		let asked = if ordered { 5 } else { 1 };
		assert_eq!(b.subscription().unwrap().start(), Some(asked), "{case}");
		assert_eq!(copies(&routes), if ordered { 1 } else { 2 }, "asked once: {case}");
		if !cached {
			assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new());
			for key in 1..4 {
				write(&b, key);
			}
		}
		let lowered: &[u64] = if ordered { &[] } else { &[3, 2, 1] };
		assert_eq!(drain(&mut sub, ordered), lowered, "{case}");
		write(&b, 7);
		assert_eq!(drain(&mut sub, ordered), [7], "{case}");
	}
}

/// Replacing ranges below the serving copy's resume point places them where its cache
/// holds them, not at that resume point, and the groups between are asked of the route.
#[test]
fn replaced_ranges_below_the_resume_point_place_where_the_cache_holds_them() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	for key in 0..6 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [5, 4, 3, 2, 1, 0]);
	let b = copy();
	for key in 0..6 {
		write(&b, key);
	}
	routes.serve(b.consume());
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	assert_eq!(copies(&routes), 1, "the replaced copy is let go");

	let ranges = sub.subscription().with_ranges([track::Range {
		start: crate::track::Start::Time(2),
		end: None,
		..Default::default()
	}]);
	sub.update(ranges).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "every group went out");
	assert_eq!(sub.resolved_range(0).map(|resolved| resolved.start), Some(2));
}

/// A range an edit adds below the serving copy's resume point is asked of the route for
/// the groups that resume point cut off, as a whole replacement's would be.
#[test]
#[cfg(feature = "async")]
fn an_added_range_below_the_resume_point_backfills_from_the_route() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let late = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(4),
			end: None,
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical.consume().subscribe(late).now_or_never().unwrap().unwrap();
	for key in 0..6 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [5, 4]);
	let b = copy();
	for key in 0..6 {
		write(&b, key);
	}
	routes.serve(b.consume());
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	assert_eq!(copies(&routes), 1, "the replaced copy is let go");

	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(
			1,
			track::Range {
				start: crate::track::Start::Time(1),
				end: None,
				..Default::default()
			},
		)],
	})
	.unwrap();
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [1, 2, 3]);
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
		start: crate::track::Start::Live {
			min: Some(Duration::from_secs(30)),
			max: None,
		},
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

/// A range an edit adds with a time start inside a group under the serving copy's resume
/// point starts at that group, which the copy's cache holds.
#[test]
#[cfg(feature = "async")]
fn an_added_time_start_below_the_resume_point_reads_the_group_holding_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let late = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(4),
			end: None,
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical.consume().subscribe(late).now_or_never().unwrap().unwrap();
	for key in [0, 2, 4, 6] {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [6, 4]);
	let b = copy();
	for key in [0, 2, 4, 6] {
		write(&b, key);
	}
	routes.serve(b.consume());
	write(&b, 8);
	assert_eq!(drain(&mut sub, false), [8]);

	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(
			1,
			track::Range {
				start: crate::track::Start::Time(3),
				end: None,
				..Default::default()
			},
		)],
	})
	.unwrap();
	assert_eq!(drain(&mut sub, false), [2], "group 2 holds time 3");
}

/// A time start an edit adds under the serving copy's resume point, over history the
/// reader's budget folded before any range held it, reads the groups the route holds there:
/// placed at its time, it owes what the fold took, which the backfill then asks for.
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
	write(&a, 12);
	assert_eq!(drain(&mut sub, false), [12]);
	let b = copy();
	for key in [7, 10, 12] {
		write(&b, key);
	}
	routes.serve(b.consume());
	write(&b, 13);
	assert_eq!(drain(&mut sub, false), [13]);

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
	})
	.unwrap();
	assert_eq!(drain(&mut sub, false), [7]);
}

/// A live join an edit adds with a Min Age reaching under the serving copy's resume point
/// starts at the group holding its live edge minus the Min Age, which the copy's cache
/// holds, as the copy resolved it before its resume point raised it.
#[test]
#[cfg(feature = "async")]
fn an_added_live_join_below_the_resume_point_reads_the_group_its_min_age_reaches() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let late = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(4),
			end: None,
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical.consume().subscribe(late).now_or_never().unwrap().unwrap();
	for key in [0, 2, 4, 6] {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [6, 4]);
	let b = copy();
	for key in [0, 2, 4, 6] {
		write(&b, key);
	}
	routes.serve(b.consume());
	write(&b, 8);
	assert_eq!(drain(&mut sub, false), [8]);

	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(
			1,
			track::Range::from(track::Start::Live {
				min: Some(Duration::from_millis(6)),
				max: Some(HOUR),
			}),
		)],
	})
	.unwrap();
	assert_eq!(drain(&mut sub, false), [2], "group 2 holds time 2, 6 ms behind group 8");
}

/// Ranges only an unanswered replacement can place, around its resume point: one wholly
/// below it ends where it asks, and one above it starting at a time inside a group starts
/// at that group.
#[test]
#[cfg(feature = "async")]
fn a_replacement_places_time_anchors_around_its_resume_point() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let range = |start: u64, end: Option<u64>| track::Range {
		start: crate::track::Start::Time(start),
		end,
		..Default::default()
	};
	let late = Subscription::default().with_ranges([range(4, None)]).with_max(HOUR);
	let mut sub = logical.consume().subscribe(late).now_or_never().unwrap().unwrap();
	for key in 0..6 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [5, 4]);
	a.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();

	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	assert!(sub.recv_group().now_or_never().is_none());
	let ranges = sub.subscription().with_ranges([range(1, Some(2)), range(9, None)]);
	sub.update(ranges).unwrap();
	assert!(sub.recv_group().now_or_never().is_none());

	let b = b.accept(crate::track::Info::timed());
	for key in [0, 1, 2, 3, 4, 5, 6, 8, 10] {
		write(&b, key);
	}
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [1, 2, 8, 10], "group 8 holds time 9");
}

/// Edits past what the reader's log holds reach its copy as one whole ask, keyed as the
/// reader keys its ranges, so the reader's next edit names the range it replaces there.
#[test]
fn a_copy_asked_whole_keys_its_ranges_as_the_reader_does() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let range = |start: u64| track::Range {
		start: crate::track::Start::Time(start),
		end: None,
		..Default::default()
	};
	let edit = |retire: u64, add: (u64, track::Range)| track::Edit {
		placed: Default::default(),
		retire: vec![retire],
		add: vec![add],
	};
	let start = Subscription::default().with_ranges([range(0)]).with_max(HOUR);
	let mut sub = logical.consume().subscribe(start).now_or_never().unwrap().unwrap();
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
	// Edited behind the reader's back, which a subscriber's own edit never is: each edit
	// logs two keys, past the 64 the log keeps beyond twice the ranges.
	let reader = routes.readers.lock().unwrap().iter().find_map(Weak::upgrade).unwrap();
	let channel = reader.lock().unwrap().subscription.clone();
	for key in 1..=40 {
		channel.edit(edit(key - 1, (key, range(key)))).unwrap();
	}
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
	assert_eq!(a.subscription().unwrap().ranges, [range(40)]);

	sub.edit(edit(40, (41, range(41)))).unwrap();
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
	assert_eq!(
		a.subscription().unwrap().ranges,
		[range(41)],
		"the edit replaced the range"
	);
}

#[test]
fn a_fresh_nested_reader_ends_after_its_outer_reader_already_passed_its_groups() {
	let routes = Producer::new();
	let outer = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&outer, HOUR);
	for key in 0..4 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, true), [0, 1, 2, 3]);

	let nested_routes = Producer::new();
	let nested = logical(&nested_routes);
	let b = copy();
	for key in 0..4 {
		write(&b, key);
	}
	nested_routes.serve(b.consume());
	routes.serve(nested.consume());
	let waiter = kio::Waiter::noop();
	assert!(sub.poll_next_group(&waiter).is_pending());

	// The nested reader has handed nothing out itself. Its containing reader's
	// past prefix must also release the replaced copy when its serving copy ends.
	let c = copy();
	for key in 0..4 {
		write(&c, key);
	}
	let c = c.finish().unwrap();
	nested_routes.serve(c.consume());
	assert!(matches!(sub.poll_next_group(&waiter), Poll::Ready(Ok(None))));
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

/// A switch backfills the reader's gaps from where its ranges start, not from where the
/// copy it replaced was raised to: a group still missing below that copy's resume point
/// is asked of the next route too.
#[test]
fn a_second_switch_backfills_below_the_replaced_copys_resume_point() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(3),
			end: None,
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	write(&a, 3);
	write(&a, 7);
	assert_eq!(drain(&mut sub, false), [7, 3], "5 is missing");

	// b resumes at 7, placing the range's start there, and lacks 5 too.
	let b = received_copy();
	write(&b, 7);
	write(&b, 8);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [8]);

	let c = received_copy();
	routes.serve(c.consume());
	assert!(drain(&mut sub, false).is_empty());
	write(&c, 5);
	write(&c, 9);
	let mut rest = drain(&mut sub, false);
	rest.sort();
	assert_eq!(rest, [5, 9]);
}

/// A copy that resolves a time start below where the reader's window placed it offers
/// a key-order read a group outside that window. The read leaves the copy's cursor
/// below it while the window still owes a group under it, which may yet land on that
/// copy, and moves past it once nothing under it is owed.
#[test]
fn a_key_order_read_waits_below_a_group_outside_its_window_only_while_one_is_owed() {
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

	// b holds 5 but not 10, so it places the second range at 5.
	let b = received_copy();
	write(&b, 5);
	routes.serve(b.consume());
	assert!(drain(&mut sub, true).is_empty(), "0 is owed below 5");
	for key in [0, 10, 11] {
		write(&b, key);
	}
	// Its own range from 5 waits for the keys up to 10 unless they were never produced.
	b.skip_groups(6..10);
	sub.set_range(..);
	assert_eq!(drain(&mut sub, true), [0, 10, 11]);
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

/// An ordered read replays the capped copies' groups once while the serving route is still
/// pending, and the serving copy, once ready, reads on from the boundary.
#[test]
fn ordered_replay_reads_capped_copies_while_a_nested_route_waits() {
	for nested in [false, true] {
		let routes = Producer::new();
		let inner = logical(&routes);
		let outer_routes = Producer::new();
		let outer = logical(&outer_routes);
		outer_routes.serve(inner.consume());
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(if nested { &outer } else { &inner }, HOUR);
		sub.set_range(..0);
		for key in 0..4 {
			write(&a, key);
		}
		assert!(
			drain(&mut sub, true).is_empty(),
			"subscribe the nested reader before switching"
		);
		let b = copy();
		for key in 0..4 {
			write(&b, key);
		}
		routes.serve(b.consume());
		assert!(drain(&mut sub, true).is_empty());
		let c = track::Request::new(Arc::new(broadcast::Info::default()), "video");
		routes.serve(c.consume());
		assert!(drain(&mut sub, true).is_empty());
		sub.set_range(..);
		assert_eq!(drain(&mut sub, true), [0, 1, 2, 3], "nested={nested}");
		let c = c.accept(crate::track::Info::timed());
		for key in 0..5 {
			write(&c, key);
		}
		assert_eq!(drain(&mut sub, true), [4], "a newly ready copy inherits the floor");
		let _c = c.finish().unwrap();
		assert!(
			matches!(sub.poll_next_group(&kio::Waiter::noop()), Poll::Ready(Ok(None))),
			"nested end propagates past covered copies"
		);
	}
}

/// A bounded read whose whole window was handed out ends after a route switch, to a copy
/// with nothing or only a group already read, though the replaced copy is still live.
#[test]
fn a_read_range_ends_after_a_switch_to_a_repeating_route() {
	for ordered in [false, true] {
		for repeats in [false, true] {
			let case = format!("ordered={ordered}, repeats={repeats}");
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = copy();
			routes.serve(a.consume());
			let subscription = Subscription::default().with_max(HOUR).with_range(0..1);
			let mut sub = logical
				.consume()
				.subscribe(subscription)
				.now_or_never()
				.unwrap()
				.unwrap();
			write(&a, 0);
			assert_eq!(drain(&mut sub, ordered), [0], "{case}");
			let b = copy();
			if repeats {
				write(&b, 0);
			}
			routes.serve(b.consume());
			let res = match ordered {
				true => sub.poll_next_group(&kio::Waiter::noop()),
				false => sub.poll_recv_group(&kio::Waiter::noop()),
			};
			let res = res.map(|res| res.map(|group| group.map(|group| group.start)));
			assert!(
				matches!(res, Poll::Ready(Ok(None))),
				"{case}: the read ends, got {res:?}"
			);
			// A widening reads past the boundary from the serving route, not the capped copy.
			write(&a, 1);
			write(&b, 1);
			sub.update(Subscription::default().with_max(HOUR).with_range(0..2))
				.unwrap();
			assert_eq!(drain(&mut sub, ordered), [1], "{case}");
		}
	}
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

/// A bounded read takes the boundary group the serving copy gave up from the copy it
/// replaced, which still holds it, and ends once it has.
#[test]
fn a_bounded_read_takes_the_boundary_group_from_the_replaced_copy() {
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
	assert_eq!(drain(&mut sub, false), [0]);
	let mut open = a.create_empty(group::Info { start: 1 }).unwrap();
	open.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();

	let b = copy();
	routes.serve(b.consume());
	b.drop_groups(1..2);
	assert_eq!(drain(&mut sub, false), [1]);
	open.finish().unwrap();
	// The serving copy places the window's end once a group past it lands.
	write(&b, 2);
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A bounded read whose serving copy resumed past a gap no replaced copy filled ends once
/// those copies are let go: a gap inside the local floor and cap was given up with them, and
/// one the local range keeps out is given up by the asked copy's fills, as on one cursor.
#[kio::test]
async fn a_read_range_past_a_given_up_gap_ends() {
	for (start, end) in [(2, 3), (2, 4), (0, 2)] {
		let case = format!("{start}..{end}");
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let budget = Duration::from_secs(1);
		// A live join through group 4, so the copies are given up within its budget.
		let subscription = Subscription::default().with_ranges([track::Range {
			start: track::Start::within(budget),
			end: Some(4),
			..Default::default()
		}]);
		let mut sub = logical
			.consume()
			.subscribe(subscription)
			.now_or_never()
			.unwrap()
			.unwrap();
		for sequence in [0, 1, 3] {
			write(&a, sequence);
		}
		assert_eq!(drain(&mut sub, false), [3, 1, 0], "{case}");
		let b = received_copy();
		routes.serve(b.consume());
		write(&b, 4);
		assert_eq!(drain(&mut sub, false), [4], "{case}");
		assert!(
			sub.poll_recv_group(&kio::Waiter::noop()).is_pending(),
			"{case}: the replaced copies may still deliver group 2"
		);
		sub.set_range(start..end);
		kio::clock::sleep(budget).await;
		let res = sub
			.poll_recv_group(&fresh())
			.map(|res| res.map(|group| group.map(|group| group.start)));
		assert!(matches!(res, Poll::Ready(Ok(None))), "{case}: {res:?}");
	}
}

/// A replaced copy is bounded only once the new copy delivers its first group: a group
/// buffered on it is still read, before a later group on the serving copy in key order.
#[test]
fn key_reads_take_a_replaced_copys_lower_buffered_group() {
	replaced_copy_reads_lowest(true);
}

#[test]
fn arrival_reads_take_a_replaced_copys_lower_buffered_group() {
	replaced_copy_reads_lowest(false);
}

fn replaced_copy_reads_lowest(ordered: bool) {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, ordered), [0]);
	write(&a, 1);
	let b = copy();
	routes.serve(b.consume());
	write(&b, 2);
	// An arrival read takes the newer group first, in Group Order, but still reads the
	// replaced copy's.
	let read: &[u64] = if ordered { &[1, 2] } else { &[2, 1] };
	assert_eq!(drain(&mut sub, ordered), read);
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

#[test]
fn a_reserved_group_survives_eviction_and_nested_route_replacement() {
	for ordered in [false, true] {
		for nested in [false, true] {
			let routes = Producer::new();
			let inner = logical(&routes);
			let outer_routes = Producer::new();
			let outer = logical(&outer_routes);
			outer_routes.serve(inner.consume());
			let a = copy();
			routes.serve(a.consume());
			// Oldest first, so the arrival read reserves group 1 too.
			let subscription = Subscription::default().with_max(HOUR).ordered(track::Order::Ascending);
			let logical = if nested { &outer } else { &inner };
			let mut sub = logical
				.consume()
				.subscribe(subscription)
				.now_or_never()
				.unwrap()
				.unwrap();
			a.skip_groups(0..1);
			let mut one = a.create_empty(group::Info { start: 1 }).unwrap();
			one.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();
			let one = one.finish().unwrap();
			write(&a, 3);
			let reserved = peek(&mut sub, ordered);
			assert_eq!(reserved.key(), 1);
			one.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
			let b = copy();
			routes.serve(b.consume());
			write(&b, 2);
			let group = sub.take(reserved).unwrap();
			assert_eq!(group.start, 1, "ordered={ordered}, nested={nested}");
			// Group 3, the boundary, is the replaced copy's; group 2 is backfilled.
			assert_eq!(drain(&mut sub, ordered), [2, 3], "ordered={ordered}, nested={nested}");
		}
	}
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

#[test]
fn arrival_reads_still_deliver_a_lower_group_that_arrives_later() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let b = copy();
	routes.serve(b.consume());
	write(&b, 2);
	assert_eq!(drain(&mut sub, false), [2]);
	write(&b, 1);
	assert_eq!(drain(&mut sub, false), [1]);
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

/// A group below the boundary the old route was still sending when the new route took
/// over arrives once polled: the old copy stays while it may still land, and goes once its
/// publisher drops it or the reader's budget passes, a budget after the serving copy holds
/// a group past the boundary.
#[kio::test]
async fn an_arrival_reader_gets_a_group_still_in_flight_on_the_replaced_route() {
	for outcome in ["lands", "dropped", "expired"] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(1));
		write(&a, 0);
		assert_eq!(drain(&mut sub, false), [0]);
		write(&a, 2);

		let b = copy();
		routes.serve(b.consume());
		write(&b, 3);
		assert_eq!(drain(&mut sub, false), [3, 2]);
		let held = |routes: &Producer| {
			let readers = routes.readers.lock().unwrap();
			let reader = readers.iter().find_map(Weak::upgrade).unwrap();
			let reader = reader.lock().unwrap();
			let a = a.consume();
			reader.copies.iter().any(|copy| copy.track.same_channel(&a))
		};
		assert!(held(&routes), "group 1 may still land on {outcome}");

		match outcome {
			"lands" => {}
			"dropped" => a.drop_groups(1..2),
			_ => {
				kio::clock::sleep(Duration::from_secs(1)).await;
				assert!(sub.poll_recv_group(&fresh()).is_pending());
			}
		}
		if outcome != "lands" {
			assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
			assert!(!held(&routes), "nothing lacked is left on {outcome}");
		}
		write(&a, 1);
		let expected: &[u64] = if outcome == "lands" { &[1] } else { &[] };
		assert_eq!(drain(&mut sub, false), expected, "{outcome}");
	}
}

/// A replaced copy kept only for a group still read from it delivers nothing more once the
/// reader's budget passed since the serving copy superseded it.
#[kio::test]
async fn an_expired_copy_kept_for_a_read_delivers_no_more_groups() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(1));
	write(&a, 0);
	let _reading = recv(&mut sub);
	let b = copy();
	routes.serve(b.consume());
	write(&b, 2);
	assert_eq!(drain(&mut sub, false), [2]);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert_eq!(copies(&routes), 2, "kept for the group still read");
	write(&a, 1);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
}

/// An ordered reader past the new copy's first group skips what the old route still
/// sends below it, so it keeps nothing for that.
#[test]
fn an_ordered_reader_keeps_no_copy_for_a_group_it_passed() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(1));
	write(&a, 0);
	assert_eq!(drain(&mut sub, true), [0]);
	let b = copy();
	routes.serve(b.consume());
	append(&b, 2);
	assert_eq!(drain(&mut sub, true), [2]);
	assert_eq!(drain(&mut sub, true), Vec::<u64>::new());
	assert_eq!(copies(&routes), 1);
}

/// A replaced copy stays bounded just below the serving copy's first group: a group it gets
/// past that bound is the serving route's to deliver, whatever the serving copy hands out
/// later and however it ends.
#[test]
fn a_replaced_copy_keeps_its_bound_as_the_serving_copy_goes_on() {
	for ended in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		write(&a, 1);
		// Still read, so the replaced copy stays.
		let _reading = recv(&mut sub);
		assert_eq!(drain(&mut sub, false), [0]);
		let b = copy();
		routes.serve(b.consume());
		write(&b, 2);
		assert_eq!(drain(&mut sub, false), [2]);
		write(&b, 4);
		assert_eq!(drain(&mut sub, false), [4]);
		write(&a, 3);
		if !ended {
			assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
			continue;
		}
		let _b = b.finish().unwrap();
		assert!(matches!(
			sub.poll_recv_group(&kio::Waiter::noop()),
			Poll::Ready(Ok(None))
		));
	}
}

/// A switch asks the serving route for the groups below the boundary from the lowest one
/// no replaced copy holds, and the replaced copy, capped there, delivers nothing past it.
#[test]
fn a_switch_backfills_from_the_lowest_group_no_replaced_copy_holds() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	// Held, though not yet handed out.
	write(&a, 2);
	write(&a, 3);
	let b = copy();
	routes.serve(b.consume());
	// Group 2 is the replaced copy's to drain, group 1 the serving route's to fill.
	assert_eq!(drain(&mut sub, false), [3, 2]);
	{
		let readers = routes.readers.lock().unwrap();
		let reader = readers.iter().find_map(Weak::upgrade).unwrap();
		let reader = reader.lock().unwrap();
		let spans: Vec<_> = reader.copies.iter().map(|copy| (copy.floor, copy.end())).collect();
		// The replaced copy stays while group 1 may still land on it.
		assert_eq!(spans, [(None, Some(4)), (Some(1), Some(3)), (Some(3), None)]);
	}
	write(&b, 1);
	assert_eq!(drain(&mut sub, false), [1]);
	write(&a, 4);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	write(&b, 4);
	assert_eq!(drain(&mut sub, false), [4]);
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
	a.evict(1);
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
			true => a.evict_for_debt(2),
			false => a.evict(2),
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
	a.evict(2);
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
			a.evict(2);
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
			a.evict(2);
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

/// A group a replaced copy drops, as a relay that lost it does, is still waited for on the
/// serving route the switch asked for it, while one its publisher skipped is passed: a skip
/// is the track's, a drop only that route's.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_passes_a_group_a_replaced_copy_skipped_but_not_one_it_dropped() {
	for skipped in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, true), [0]);
		// Group 1 is still in flight on the copy the switch replaces.
		write(&a, 2);
		let mut b = received_copy();
		// Its session asked the feed from below the resume point, as the switch's backfill does.
		b.request_start(Some(1)).unwrap();
		write(&b, 3);
		routes.serve(b.consume());
		assert_eq!(drain(&mut sub, true), [0u64; 0], "skipped {skipped}");
		assert!(asked_for(&b, 1), "{:?}", b.subscription());
		if skipped {
			a.skip_groups(1..2);
			assert_eq!(drain(&mut sub, true), [2, 3]);
			continue;
		}
		a.drop_groups(1..2);
		assert_eq!(drain(&mut sub, true), [0u64; 0], "the serving route still owes 1");
		write(&b, 1);
		assert_eq!(drain(&mut sub, true), [1, 2, 3]);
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
	a.evict(2);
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
	a.evict(2);
	let request = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(request.consume());
	assert_eq!(drain(&mut sub, true), [1]);
	let b = request.accept(crate::track::Info::timed());
	b.received();
	write(&b, 2);
	write(&b, 3);
	assert_eq!(drain(&mut sub, true), [2, 3]);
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
	a.evict(2);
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
			a.evict(1);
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

/// A range an edit adds above the resume point rechecks none of the groups below it, so a
/// group the switch left to a replaced copy to drain is still asked of the serving route
/// once that copy's cache loses it.
#[test]
#[cfg(feature = "async")]
fn a_range_added_above_the_resume_point_keeps_the_drain_watched() {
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
	assert_eq!(peek(&mut sub, false).key(), 3);
	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(
			1,
			track::Range {
				start: crate::track::Start::Time(10),
				end: None,
				..Default::default()
			},
		)],
	})
	.unwrap();
	assert_eq!(peek(&mut sub, false).key(), 3);
	a.evict(2);
	assert_eq!(drain(&mut sub, false), [3, 1]);
	write(&b, 2);
	assert_eq!(drain(&mut sub, false), [2]);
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

/// A replaced copy that gets a handed-out group only after the reader polled on backs it:
/// the serving copy's group failing continues from the old copy's.
#[test]
fn a_group_the_replaced_copy_gets_late_backs_the_serving_copys() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, ordered), [0]);
		let b = copy();
		routes.serve(b.consume());

		let mut failing = b.create_empty(group::Info { start: 1 }).unwrap();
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

		// The old route finishes group 1 only now, and the new route's copy of it fails.
		let mut whole = a.create_empty(group::Info { start: 1 }).unwrap();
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

/// A new copy that ends cleanly before delivering a group does not end the track while
/// the copy it replaced may still deliver a group below that end.
#[test]
fn a_clean_end_waits_for_a_group_the_replaced_copy_still_carries() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(1));
	write(&a, 0);
	write(&a, 2);
	assert_eq!(drain(&mut sub, false), [2, 0]);

	// The new route has only the group already handed out, and ends there.
	let b = copy();
	write(&b, 2);
	let b = b.finish().unwrap();
	routes.serve(b.consume());
	let noop = kio::Waiter::noop();
	assert!(sub.poll_recv_group(&noop).is_pending(), "group 1 may still land");

	write(&a, 1);
	assert_eq!(drain(&mut sub, false), [1]);
	assert!(matches!(sub.poll_recv_group(&noop), Poll::Ready(Ok(None))));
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

/// An error a group read from a copy whose route then failed is no verdict on the group:
/// the read continues from the next route.
#[test]
#[cfg(feature = "async")]
fn a_failed_routes_group_error_continues_from_the_next_route() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	open.handle().abort(Error::Stream(StreamError::NotFound)).unwrap();
	a.clone().abort(Error::Dropped).unwrap();
	assert!(reading.read_frame().now_or_never().is_none(), "no verdict yet");

	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	whole.finish().unwrap();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
}

/// A copy whose route failed still continues a failed group it finished: a failed track
/// keeps its finished groups and drops its open ones, so only a whole group is taken.
#[test]
#[cfg(feature = "async")]
fn a_failed_group_continues_from_a_failed_route_that_finished_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let b = copy();
	routes.serve(b.consume());
	let c = copy();
	routes.serve(c.consume());

	// Every route holds group 1: a whole, b cut off by its route failing, c failing after a frame.
	let mut whole = a.create_empty(group::Info { start: 1 }).unwrap();
	whole.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	whole.write_frame(Frame::new(ts(2), b"b".as_ref())).unwrap();
	whole.finish().unwrap();
	let mut partial = b.create_empty(group::Info { start: 1 }).unwrap();
	partial.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	b.clone().abort(Error::Dropped).unwrap();
	let mut failing = c.create_empty(group::Info { start: 1 }).unwrap();
	failing.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(reading.start, 1);
	// a's route fails too, after it finished the group.
	a.clone().abort(Error::Dropped).unwrap();
	failing
		.handle()
		.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
	drop(partial);
}

/// A group the serving copy failed after handing it out continues from a replaced copy
/// that holds it whole, in either read order, even once the reader read on past it. One
/// that failed before is never handed out, as an evicted group is not.
#[test]
#[cfg(feature = "async")]
fn a_group_the_serving_copy_failed_continues_from_a_replaced_copy() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, ordered), [0]);
		let b = copy();
		routes.serve(b.consume());

		// Both routes hold group 1: the old one whole, the serving one failing after a frame.
		let mut whole = a.create_empty(group::Info { start: 1 }).unwrap();
		whole.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
		whole.write_frame(Frame::new(ts(2), b"b".as_ref())).unwrap();
		whole.finish().unwrap();
		let mut failing = b.create_empty(group::Info { start: 1 }).unwrap();
		failing.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
		let noop = kio::Waiter::noop();
		let res = match ordered {
			true => sub.poll_next_group(&noop),
			false => sub.poll_recv_group(&noop),
		};
		let Poll::Ready(Ok(Some(mut reading))) = res else {
			panic!("expected group 1");
		};
		assert_eq!(reading.start, 1);
		// Reading on must not let go of the replaced copy while the group still needs it.
		assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new());
		failing.abort();
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		assert_eq!(read(&mut reading), None);
	}
}

/// A replaced copy whose route fails still backs a group handed out while it held it
/// whole, even once the reader polled on and saw that copy end.
#[test]
#[cfg(feature = "async")]
fn a_failed_group_continues_from_a_backup_whose_route_ended() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, ordered), [0]);
		let b = copy();
		routes.serve(b.consume());

		let mut whole = a.create_empty(group::Info { start: 1 }).unwrap();
		whole.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
		whole.write_frame(Frame::new(ts(2), b"b".as_ref())).unwrap();
		whole.finish().unwrap();
		let mut failing = b.create_empty(group::Info { start: 1 }).unwrap();
		failing.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
		let res = match ordered {
			true => sub.poll_next_group(&kio::Waiter::noop()),
			false => sub.poll_recv_group(&kio::Waiter::noop()),
		};
		let Poll::Ready(Ok(Some(mut reading))) = res else {
			panic!("expected group 1");
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		// The old route goes away, and the reader polls on and sees its copy end.
		a.clone().abort(Error::Dropped).unwrap();
		assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new());
		failing
			.handle()
			.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		assert_eq!(read(&mut reading), None);
	}
}

/// A group read past where the copy continuing it closes it short ends with an error, not
/// cleanly at the frames read: no route said the group ends there.
#[test]
#[cfg(feature = "async")]
fn a_short_close_below_the_frames_read_fails_the_group() {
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

	// The route replacing a holds one frame of the group, then a fails and b closes the
	// group there, short of a known end.
	let b = copy();
	routes.serve(b.consume());
	let mut second = b.create_empty(group::Info { start: 1 }).unwrap();
	second.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	a.clone().abort(Error::Dropped).unwrap();
	second.finish().unwrap();
	let fails = |reading: &mut group::Consumer| {
		let Poll::Ready(res) = reading.poll_read_frame(&kio::Waiter::noop()) else {
			panic!("the group ends");
		};
		assert!(
			res.is_err(),
			"ended {:?}",
			res.map(|frame| frame.map(|frame| frame.payload))
		);
	};
	// Every later read fails too, so a batch that swallowed the first error still sees it,
	// even once a route holding the whole group serves.
	fails(&mut reading);
	let c = copy();
	routes.serve(c.consume());
	let mut whole = c.create_empty(group::Info { start: 1 }).unwrap();
	for (ms, frame) in [(1, b"a"), (2, b"b"), (3, b"c")] {
		whole.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
	}
	whole.finish().unwrap();
	fails(&mut reading);
	fails(&mut reading);
	drop(first);
}

/// A copy continuing a group that closes it below only frames the reader skipped ends the
/// read cleanly, as an empty range does: it read nothing the close takes back.
#[test]
#[cfg(feature = "async")]
fn a_short_close_below_skipped_frames_ends_the_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	let mut first = a.create_empty(group::Info { start: 1 }).unwrap();
	first.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	reading.skip_to(2);
	assert!(reading.poll_read_frame(&kio::Waiter::noop()).is_pending());

	let b = copy();
	routes.serve(b.consume());
	let mut second = b.create_empty(group::Info { start: 1 }).unwrap();
	second.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	a.clone().abort(Error::Dropped).unwrap();
	assert!(reading.poll_read_frame(&kio::Waiter::noop()).is_pending());
	second.finish().unwrap();
	assert_eq!(read(&mut reading), None);
	drop(first);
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

/// A group handed out from a replaced copy, then moved to the serving copy once the
/// replaced route gave it up, reads on to its last frame after that copy is let go,
/// in either read order.
#[test]
#[cfg(feature = "async")]
fn a_moved_group_outlives_the_replaced_copy_it_was_handed_out_from() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		// The boundary group, which the serving route has nothing of yet, so it comes from
		// the replaced one.
		a.skip_groups(0..8);
		let mut open = a.create_empty(group::Info { start: 8 }).unwrap();
		open.write_frame(Frame::new(ts(8), b"a".as_ref())).unwrap();
		let b = copy();
		b.skip_groups(0..8);
		let dynamic = b.requests();
		routes.serve(b.consume());

		let res = match ordered {
			true => sub.poll_next_group(&kio::Waiter::noop()),
			false => sub.poll_recv_group(&kio::Waiter::noop()),
		};
		let Poll::Ready(Ok(Some(mut reading))) = res else {
			panic!("expected group 8");
		};
		assert_eq!(reading.start, 8);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		// The replaced route gives it up, so the rest is fetched from the serving route.
		open.handle()
			.abort(Error::Stream(StreamError::DeliveryTimeout))
			.unwrap();
		assert!(reading.read_frame().now_or_never().is_none());
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!((request.key(), request.frame_start()), (8, 1));
		let mut rest = request.accept(None).unwrap().expect("a fresh group");
		assert!(reading.read_frame().now_or_never().is_none());

		// Past the boundary, the replaced copy is let go.
		write(&b, 9);
		assert_eq!(drain(&mut sub, ordered), [9]);
		{
			let readers = routes.readers.lock().unwrap();
			let reader = readers.iter().find_map(Weak::upgrade).unwrap();
			let reader = reader.lock().unwrap();
			let b = b.consume();
			assert!(
				reader.copies.iter().all(|copy| copy.track.same_channel(&b)),
				"ordered={ordered}"
			);
		}

		rest.write_frame(Frame::new(ts(9), b"b".as_ref())).unwrap();
		rest.write_frame(Frame::new(ts(10), b"c".as_ref())).unwrap();
		rest.finish().unwrap();
		assert_eq!(read(&mut reading), Some(b"b".to_vec()), "ordered={ordered}");
		assert_eq!(read(&mut reading), Some(b"c".to_vec()));
		assert_eq!(read(&mut reading), None);
	}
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

/// A replaced copy that may still land a group the reader holds backs that group only
/// within its grace.
#[test]
fn a_replaced_copy_backs_a_held_group_only_within_its_grace() {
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
	assert_eq!(drain(&mut sub, false), [0]);

	let b = copy();
	routes.serve(b.consume());
	write(&b, 1);
	let held = recv(&mut sub);
	assert_eq!(held.start, 1);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	assert_eq!(copies(&routes), 2, "group 1 may still land on the replaced copy");

	pool.poll(opened.saturating_add(budget), &noop);
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert_eq!(copies(&routes), 1, "past its grace");
}

/// A group the new copy replays, already handed out, does not bound the replaced copy:
/// the old route's next group still arrives.
#[test]
fn a_group_the_new_route_replays_bounds_nothing() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::ZERO);
		write(&a, 0);
		assert_eq!(drain(&mut sub, ordered), [0]);
		write(&a, 1);

		let b = copy();
		routes.serve(b.consume());
		write(&b, 0);
		assert_eq!(drain(&mut sub, ordered), [1]);
	}
}

/// A copy delivering a group long after the reader moved past it does not hand it out
/// again, however many groups came between; one never handed out is still delivered.
#[test]
fn a_late_group_is_handed_out_once_however_late() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);

	let b = copy();
	routes.serve(b.consume());
	for key in 2..=2000 {
		write(&b, key);
	}
	assert_eq!(drain(&mut sub, false), (2..=2000).rev().collect::<Vec<_>>());
	assert_eq!(sub.delivered_runs(), 2, "the gap at 1 is within the budget");

	// The replacement's copies of groups 1 and 0 land last: 1 is new, 0 is not.
	write(&b, 1);
	write(&b, 0);
	assert_eq!(drain(&mut sub, false), [1]);
	assert_eq!(sub.delivered_runs(), 1);
}

/// An ordered reader never goes back, late duplicate or not.
#[test]
fn an_ordered_reader_skips_a_late_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, true), [0]);

	let b = copy();
	routes.serve(b.consume());
	for key in 1..=2000 {
		write(&b, key);
	}
	assert_eq!(drain(&mut sub, true), (1..=2000).collect::<Vec<_>>());
	write(&b, 0);
	assert_eq!(drain(&mut sub, true), Vec::<u64>::new());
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

/// Two routes taking turns, each also delivering the other's groups late and out of
/// order, hand out every group once. What the reader remembers does not grow with the
/// groups or the flaps.
#[test]
fn route_flaps_hand_out_every_group_once() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let tracks = [copy(), copy()];
	routes.serve(tracks[0].consume());
	let mut sub = subscribe(&logical, HOUR);
	let mut seen = Vec::new();
	for round in 0..16u64 {
		let (serving, other) = (&tracks[round as usize % 2], &tracks[1 - round as usize % 2]);
		let groups = round * 10..round * 10 + 10;
		// The serving route brings half the round, the reader takes it, then the rest.
		for key in groups.clone().take(5) {
			write(serving, key);
		}
		seen.extend(drain(&mut sub, false));
		for key in groups.clone().skip(5) {
			write(serving, key);
		}
		// The other route takes over and the replaced copy hands out the rest; the
		// other's own copy of the round lands only afterwards, newest first.
		routes.serve(other.consume());
		seen.extend(drain(&mut sub, false));
		for key in groups.clone().rev() {
			write(other, key);
		}
		seen.extend(drain(&mut sub, false));
		assert_eq!(sub.delivered_runs(), 1, "round {round}");
	}
	let mut sorted = seen.clone();
	sorted.sort_unstable();
	assert_eq!(sorted, (0..160).collect::<Vec<_>>(), "handed out: {seen:?}");
}

/// A reader holding an old group open keeps its replaced copy, and moving its group
/// bounds neither repeats a group nor loses one.
#[test]
fn held_groups_and_moved_bounds_hand_out_each_group_once() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	sub.set_range(..=0);
	let mut held = a.create_empty(group::Info { start: 0 }).unwrap();
	held.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let Poll::Ready(Ok(Some(reading))) = sub.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("group 0 is handed out")
	};
	// Past the cap: parked on the copy, not handed out.
	write(&a, 1);
	write(&a, 2);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	let b = copy();
	routes.serve(b.consume());
	for key in [2, 0, 3, 1] {
		write(&b, key);
	}
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	sub.set_range(..);
	let mut seen = drain(&mut sub, false);
	seen.sort_unstable();
	assert_eq!(seen, [1, 2, 3]);
	sub.set_range(..);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	// The replaced copy ends with the held group, declaring no end: another route continues the track.
	held.finish().unwrap();
	a.clone().abort(Error::Dropped).unwrap();
	drop(reading);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	write(&b, 4);
	assert_eq!(drain(&mut sub, false), [4]);
	assert_eq!(sub.delivered_runs(), 1);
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
	assert_eq!(drain(&mut sub, false), [7]);
	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(1, track::Range::groups(3..=3))],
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

/// Across route changes, an endless track with groups missing remembers only the gaps
/// within the reader's budget: one past it is forgotten, one within it still delivered.
#[test]
fn a_resumed_reader_forgets_gaps_past_its_budget() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let tracks = [copy(), copy()];
	routes.serve(tracks[0].consume());
	// Groups present 1ms apart, so the budget spans ten of them.
	let mut sub = subscribe(&logical, Duration::from_millis(10));
	let mut most = 0;
	for key in 0..3000u64 {
		let track = &tracks[(key / 500) as usize % 2];
		// Every 500 groups the other route takes over.
		if key % 500 == 0 {
			routes.serve(track.consume());
		}
		// Every third group never arrives.
		if key % 3 == 1 {
			continue;
		}
		write(track, key);
		assert_eq!(drain(&mut sub, false), [key]);
		most = most.max(sub.delivered_runs());
	}
	// The floor and the four gaps a budget spans, twice over across a route change: the
	// new copy starts at its first group, so the gaps just before it wait for that one
	// to fall past the budget.
	assert_eq!(most, 9);

	// 2998 is within the budget, 2500 far past it.
	write(&tracks[1], 2998);
	write(&tracks[1], 2500);
	assert_eq!(drain(&mut sub, false), [2998]);
}

/// A group below the replacement's resume point that the reader never got is asked of
/// the new route, as one cursor on the logical track would still get it late, and a
/// widened floor hands nothing out twice.
#[test]
#[cfg(feature = "async")]
fn a_group_below_the_replacement_resume_point_is_backfilled() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut group = a.create_empty(group::Info { start: 5 }).unwrap();
	group.write_frame(Frame::new(ts(5), b"x".as_ref())).unwrap();
	group.finish().unwrap();
	assert_eq!(recv(&mut sub).start, 5);

	let b = copy();
	routes.serve(b.consume());
	// Subscribe the replacement before it has anything, so the update moves a ready copy.
	assert!(sub.recv_group().now_or_never().is_none());
	for key in [2, 6] {
		let mut group = b.create_empty(group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
		group.finish().unwrap();
	}

	sub.set_range(..);
	assert_eq!(drain(&mut sub, false), [6, 2]);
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

/// A late group under the serving copy's resume point is asked of its route again, once
/// the backfill that asked for it ran out and was let go.
#[test]
fn a_late_group_under_the_resume_point_is_backfilled_again() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	// Every group from the oldest, so a late group below the first is still in range.
	let mut sub = history(&logical);
	write(&a, 2);
	a.finish_shared().unwrap();
	assert_eq!(recv(&mut sub).start, 2);

	// A switch away and back resumes `a` past 2; the backfill below it finds its track
	// complete and runs out, while `b`'s copies hold the read open.
	let b = received_copy();
	routes.serve(b.consume());
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
	routes.serve(a.consume());
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
	// `b` fails, and 1 lands late on `a` before the read looks again.
	b.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	write(&a, 1);
	assert_eq!(drain(&mut sub, false), [1]);
}

/// A replacement copy keeps each range where the serving copy resolved it: the floor
/// raises a later time range's start rather than lowering it to the floor, and capping
/// the replaced copy never widens a time end.
#[test]
#[cfg(feature = "async")]
fn a_replacement_keeps_a_later_time_range_disjoint() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let ranges = [
		track::Range::groups(0..1),
		track::Range {
			start: crate::track::Start::Time(10_000),
			end: Some(11_000),
			..Default::default()
		},
	];
	let subscription = Subscription::default()
		.with_ranges(ranges)
		.with_max(Duration::from_secs(30))
		.ordered(track::Order::Ascending);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	for key in 0..13 {
		let mut group = a.create_empty(group::Info { start: key * 1000 }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
		group.finish().unwrap();
	}
	assert_eq!(recv(&mut sub).start, 0);

	let b = copy();
	routes.serve(b.consume());
	// The read subscribes the replacement while the replaced copy still serves.
	let mut rest = Vec::new();
	while let Some(Ok(Some(group))) = sub.recv_group().now_or_never() {
		rest.push(group.start);
	}
	for key in 0..13 {
		let mut group = b.create_empty(group::Info { start: key * 1000 }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
		group.finish().unwrap();
	}
	while let Some(Ok(Some(group))) = sub.recv_group().now_or_never() {
		rest.push(group.start);
	}
	rest.sort();
	assert_eq!(rest, vec![10_000, 11_000]);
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
			})
			.unwrap();
		edited.mirror().sync();
		{
			let reader = edited.reader();
			assert!(reader.mirrored.ranges.iter().eq(live.iter()), "step {step}");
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

/// A new copy asked for a reader whose update has yet to reach its copies, as when
/// another thread asks between the update and its mirroring, places the updated live
/// join behind the live edge by the updated delay, as the reader would, then raises it
/// to the boundary: the copy holding the groups behind the edge drains them.
#[test]
fn a_new_copy_places_an_unmirrored_live_join_by_its_delay() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	write(&a, 0);
	let mut sub = subscribe(&logical, HOUR).with_range(0..1);
	assert_eq!(recv(&mut sub).start, 0);
	for key in [1000, 2000, 3000] {
		write(&a, key);
	}
	// A new range, so it resolves afresh rather than where the reader's old one did.
	let behind = Subscription::default().with_ranges([track::Range {
		start: track::Start::Live {
			min: Some(Duration::from_millis(1500)),
			max: None,
		},
		end: Some(1_000_000),
		..Default::default()
	}]);
	let reader = routes.readers.lock().unwrap().iter().find_map(Weak::upgrade).unwrap();
	let channel = reader.lock().unwrap().subscription.clone();
	channel.update(behind).unwrap();

	let b = copy();
	let _held = routes.subscribe(&b.consume(), logical.subscription().unwrap(), 1);
	assert_eq!(
		b.subscription().unwrap().start(),
		Some(3000),
		"the join 1.5s behind the edge at 3000, raised to it"
	);
}

/// As [`a_new_copy_places_an_unmirrored_live_join_by_its_delay`], from a failed copy: its
/// cache places nothing, so the new copy is asked for the updated start as given, raised
/// to the boundary at the largest group the failed copy holds.
#[test]
fn a_new_copy_takes_no_placement_of_an_unmirrored_range_from_a_failed_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	write(&a, 0);
	let mut sub = subscribe(&logical, HOUR).with_range(0..1);
	assert_eq!(recv(&mut sub).start, 0);
	for key in [1000, 2000] {
		write(&a, key);
	}
	a.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let later = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(1500),
			end: None,
			..Default::default()
		}])
		.with_max(HOUR);
	let reader = routes.readers.lock().unwrap().iter().find_map(Weak::upgrade).unwrap();
	let channel = reader.lock().unwrap().subscription.clone();
	channel.update(later).unwrap();

	let b = copy();
	let _held = routes.subscribe(&b.consume(), logical.subscription().unwrap(), 1);
	assert_eq!(
		b.subscription().unwrap().start(),
		Some(2000),
		"not the failed copy's 1000, nor the start as given"
	);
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

/// A replacement updated to a time range it cannot resolve yet asks for that range,
/// not everything from the floor: before it answers, and once it answers with nothing
/// to resolve it against.
#[test]
fn a_replacement_keeps_an_updated_time_start() {
	let routes = Producer::new();
	let a = copy();
	routes.serve(a.consume());
	let sub = routes.consume().subscribe(Subscription::default().into(), None);
	let mut reader = sub.reader.lock().unwrap();
	let copy = &mut reader.copies[0];
	copy.floor = Some(0);
	let ranges = vec![track::Range {
		start: crate::track::Start::Time(10_000),
		end: None,
		..Default::default()
	}];
	let updated = Subscription::default().with_ranges(ranges.clone());
	assert!(matches!(copy.sub, Sub::Pending(_)));
	let updated = Mirrored::of(&updated);
	copy.update(&updated, &Change::All);
	assert_eq!(copy.wire_all(&updated).ranges, ranges);
	assert!(copy.poll_ready((0, None), &kio::Waiter::noop()).is_ready());
	assert_eq!(copy.wire_all(&updated).ranges, ranges);
}

/// A copy that already answered resolves ranges the reader replaced against its cache,
/// rather than asking with its resolution of the ranges it was first asked.
#[test]
fn an_answered_copy_resolves_replaced_ranges() {
	let routes = Producer::new();
	let a = copy();
	for sequence in 0..5 {
		write(&a, sequence);
	}
	routes.serve(a.consume());
	let sub = routes.consume().subscribe(Subscription::default().into(), None);
	let mut reader = sub.reader.lock().unwrap();
	let copy = &mut reader.copies[0];
	copy.floor = Some(0);
	assert!(copy.poll_ready((0, None), &kio::Waiter::noop()).is_ready());
	// Two behind the newest frame, at 4.
	let updated = Subscription::default().with_ranges([track::Range::from(track::Start::Live {
		min: Some(Duration::from_millis(2)),
		max: None,
	})]);
	let updated = Mirrored::of(&updated);
	copy.update(&updated, &Change::All);
	let wire = copy.wire_all(&updated);
	assert_eq!(wire.ranges[0].start, updated.ranges[&0].start);
	assert_eq!(wire.placed.get(&0), Some(&2));
}

/// A replacement asked for a range reaching back past where the reader got to, while
/// still unanswered, hands out each group the reader lacks below that point once: the
/// backfill under its resume point carries them, and nothing comes twice.
#[test]
#[cfg(feature = "async")]
fn a_pending_replacement_hands_out_the_groups_below_the_floor_once() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(30));
	let mut five = a.create_empty(group::Info { start: 5000 }).unwrap();
	five.write_frame(Frame::new(ts(5000), b"x".as_ref())).unwrap();
	assert_eq!(recv(&mut sub).start, 5000);

	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	// The read subscribes the replacement, which has not answered yet.
	assert!(sub.recv_group().now_or_never().is_none());
	// No start: from the oldest group.
	let back = sub.subscription().with_ranges([track::Range::ALL]);
	sub.update(back).unwrap();
	assert!(sub.recv_group().now_or_never().is_none());

	let b = b.accept(crate::track::Info::timed());
	for key in 0..7 {
		let mut group = b.create_empty(group::Info { start: key * 1000 }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
		group.finish().unwrap();
	}
	let mut rest = Vec::new();
	while let Some(Ok(Some(group))) = sub.recv_group().now_or_never() {
		rest.push(group.start);
	}
	assert_eq!(rest, vec![6000, 4000, 3000, 2000, 1000, 0]);
}

/// A reader that moves its start to exactly the replacement's resume point, while that
/// replacement is an empty received copy, takes no late group below it: group 8, which
/// holds time 8, already went out from the old route, and group 7 lies under the window
/// whichever copy it lands on, as for a plain reader of the route. So too once the old
/// route failed, leaving the empty replacement the only copy that can place the start.
#[test]
fn a_start_moved_to_the_resume_point_takes_no_late_group_below_it() {
	for fail in [false, true] {
		for ordered in [false, true] {
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = received_copy();
			for key in [5, 6, 8] {
				write(&a, key);
			}
			routes.serve(a.consume());
			let mut sub = history(&logical);
			let mut got = drain(&mut sub, ordered);
			let b = received_copy();
			routes.serve(b.consume());
			got.extend(drain(&mut sub, ordered));
			if fail {
				a.clone()
					.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
					.unwrap();
				got.extend(drain(&mut sub, ordered));
			}
			let from = sub.subscription().with_ranges([track::Range {
				start: track::Start::Time(8),
				end: None,
				..Default::default()
			}]);
			sub.update(from).unwrap();
			got.extend(drain(&mut sub, ordered));
			if !fail {
				write(&a, 7);
				got.extend(drain(&mut sub, ordered));
			}
			write(&b, 7);
			got.extend(drain(&mut sub, ordered));
			write(&b, 9);
			got.extend(drain(&mut sub, ordered));
			// An arrival read takes the groups it holds newest first.
			let expected = if ordered { [5, 6, 8, 9] } else { [8, 6, 5, 9] };
			assert_eq!(got, expected, "fail={fail} ordered={ordered}");
		}
	}
}

/// Ranges widened while only an unanswered replacement can place them keep the switch's
/// backfill pending: the read it answers in asks for the groups below its resume point,
/// which come once without waiting on a later group.
#[test]
#[cfg(feature = "async")]
fn a_range_widened_before_the_replacement_answers_backfills_once() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(5),
			end: None,
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	write(&a, 5);
	drop(recv(&mut sub));
	a.abort(Error::Dropped).unwrap();

	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	// The read subscribes the replacement, which has not answered yet.
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	let back = sub.subscription().with_ranges([track::Range {
		start: crate::track::Start::Time(1),
		end: None,
		..Default::default()
	}]);
	sub.update(back).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	let b = b.accept(crate::track::Info::timed());
	for key in 0..5 {
		write(&b, key);
	}
	let mut rest = drain(&mut sub, false);
	rest.sort_unstable();
	assert_eq!(rest, [1, 2, 3, 4]);
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
}

/// A route's backfill widened by a later resume point asks for the wider span even once
/// it answered for the narrower one: a bounded range keeps the reader's end, not the
/// backfill's earlier cap.
#[kio::test]
async fn a_widened_backfill_reaches_past_its_earlier_cap() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let b = copy();
	// The latest group, past the range's end at 11, which it resolves without handing out.
	write(&a, 1001);
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(0),
			end: Some(10),
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	write(&a, 2);
	assert_eq!(drain(&mut sub, false), [2]);
	// B resumes at 2, so its backfill asks for the groups below it.
	routes.serve(b.consume());
	write(&b, 4);
	assert_eq!(drain(&mut sub, false), [4]);

	// C never answers, so B's copy keeps delivering uncapped.
	let c = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);

	// B returns at 6, widening its backfill past 2.
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	for key in [1, 3, 5] {
		write(&b, key);
	}
	let mut late = drain(&mut sub, false);
	late.sort_unstable();
	assert_eq!(late, [1, 3, 5]);
	drop(c);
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
	track::Producer,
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

/// The serving copy refusing to place a time start fails the read at once, as a plain
/// reader's refusal does, though a copy it replaced still has a late group to hand out.
#[test]
fn the_serving_copys_refusal_fails_the_read_over_a_replaced_copys_late_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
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
	// The new copy resumes the range at the boundary, a time it holds no group for.
	b.refuse_time(2, Error::Stream(StreamError::NotFound));
	write(&a, 1);
	let res = sub
		.poll_recv_group(&kio::Waiter::noop())
		.map(|res| res.map(|group| group.map(|group| group.start)));
	assert!(
		matches!(res, Poll::Ready(Err(Error::Stream(StreamError::NotFound)))),
		"{res:?}"
	);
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

/// A time start that reached back past every group a copy held stays unplaced once read,
/// but waits on a replaced copy only up to its range's end: a group past it holds neither
/// the start nor anything in range.
#[test]
#[cfg(feature = "async")]
fn an_unplaced_time_start_waits_on_a_replaced_copy_only_to_its_end() {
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
	write(&b, 9);
	// Not anchored: its backfill reaches the range back past every group it holds.
	let mut c = received_copy();
	c.start_at(10).unwrap();
	write(&c, 10);
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	write(&b, 7);
	assert_eq!(drain(&mut sub, false), [7]);
	assert_eq!(copies(&routes), 1, "group 8 is past the range");
	b.skip_groups(0..7);
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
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

/// A copy updated while pending, then answering, hands its own resolution of the
/// updated ranges to the copy replacing it, rather than leaving the replacement to
/// resolve them from whatever it caches.
#[test]
#[cfg(feature = "async")]
fn a_copy_updated_while_pending_passes_on_its_resolution() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(30));
	let mut zero = a.create_empty(group::Info { start: 0 }).unwrap();
	zero.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	assert_eq!(recv(&mut sub).start, 0);

	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	// The read subscribes the replacement, which has not answered yet.
	assert!(sub.recv_group().now_or_never().is_none());
	let ranges = [track::Range {
		start: crate::track::Start::Time(10_000),
		end: None,
		..Default::default()
	}];
	sub.update(sub.subscription().with_ranges(ranges)).unwrap();
	assert!(sub.recv_group().now_or_never().is_none());

	let b = b.accept(crate::track::Info::timed());
	for key in 0..13 {
		let mut group = b.create_empty(group::Info { start: key * 1000 }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
		group.finish().unwrap();
	}
	while let Some(Ok(Some(_))) = sub.recv_group().now_or_never() {}

	let c = copy();
	routes.serve(c.consume());
	assert!(sub.recv_group().now_or_never().is_none());
	let start = c.subscription().expect("subscribed").ranges[0].start;
	assert!(
		matches!(start, crate::track::Start::Time(group) if group >= 10_000),
		"the replacement asks from where b resolved the time: {start:?}"
	);
}

/// A copy still unanswered passes on where the reader's ranges resolved to the copy that
/// replaces it, through a changed preference that keeps the ranges.
#[test]
#[cfg(feature = "async")]
fn an_unanswered_copy_passes_on_its_resolution_through_an_update() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	for sequence in 0..=10 {
		write(&a, sequence);
	}
	routes.serve(a.consume());
	// Two behind the newest frame, at 10.
	let subscription = Subscription::default().with_ranges([track::Range::from(track::Start::Live {
		min: Some(Duration::from_millis(2)),
		max: None,
	})]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(recv(&mut sub).start, 10);

	let (b, _requests) = pending_copy();
	routes.serve(b.consume());
	sub.update(sub.subscription().prioritized(3)).unwrap();
	let c = copy();
	routes.serve(c.consume());
	// Resolved, then raised to the boundary: placed there, its lag placing nothing.
	let asked = c.subscription().expect("subscribed");
	let placed = track::Start::Live {
		min: Some(Duration::ZERO),
		max: None,
	};
	assert_eq!((asked.ranges[0].start, asked.placed.get(&0)), (placed, Some(&10)));
}

/// A live join stays where it was placed while a time end settles, though a later copy,
/// asked before the reader read anything, resolves it at its own latest group.
#[test]
fn a_placed_start_stays_while_a_time_end_settles() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	for sequence in 0..=5 {
		write(&a, sequence);
	}
	routes.serve(a.consume());
	let range = track::Range {
		start: track::Start::Live {
			min: Some(Duration::ZERO),
			max: None,
		},
		end: Some(1_000_000),
		..Default::default()
	};
	let subscription = Subscription::default().with_ranges([range]).with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	let noop = kio::Waiter::noop();
	assert!(sub.poll_finished(&noop).is_pending());
	assert_eq!(sub.floor(), Some(5));

	let b = copy();
	for sequence in 0..=9 {
		write(&b, sequence);
	}
	routes.serve(b.consume());
	assert!(sub.poll_finished(&noop).is_pending());
	assert_eq!(sub.floor(), Some(5));
}

/// A live join a front's reader asks for resolves on the copy serving now, where that
/// copy's upstream answered it.
#[test]
#[cfg(feature = "async")]
fn the_serving_copy_places_a_live_join() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	a.received();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, Duration::from_secs(30));
	let mut zero = a.create_empty(group::Info { start: 0 }).unwrap();
	zero.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	assert_eq!(recv(&mut sub).start, 0);

	let b = copy();
	b.received();
	b.anchored();
	b.answers_joins();
	routes.serve(b.consume());
	let joined = sub
		.subscription()
		.with_ranges([track::Range::from(track::Start::Live {
			min: Some(Duration::ZERO),
			max: None,
		})])
		.with_max(Duration::from_secs(30));
	sub.update(joined).unwrap();
	assert!(sub.recv_group().now_or_never().is_none());
	let mut group = b.create_empty(group::Info { start: 1000 }).unwrap();
	group.write_frame(Frame::new(ts(1000), b"x".as_ref())).unwrap();
	group.finish().unwrap();
	assert!(
		sub.recv_group().now_or_never().is_none(),
		"only its upstream's answer places it"
	);
	b.answer_join(Some(Duration::ZERO), None, Some(1000), Duration::MAX);
	let group = sub.recv_group().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(group.start, 1000);
}

/// A changed preference reaches the serving copy without the reader polling again,
/// through the subscriber or its control: a reader demoting a track it stopped reading
/// would otherwise keep its old priority upstream.
#[test]
#[cfg(feature = "async")]
fn an_update_reaches_the_copy_without_a_read() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, Duration::from_secs(30));
	assert_eq!(a.subscription().unwrap().policy().priority, 0);

	sub.update(sub.subscription().prioritized(-2)).unwrap();
	assert_eq!(a.subscription().unwrap().policy().priority, -2);
	sub.control().update(sub.subscription().prioritized(3)).unwrap();
	assert_eq!(a.subscription().unwrap().policy().priority, 3);
}

/// Capping a replaced copy past a time end keeps the end: a group below the cap that
/// starts past the end stays out.
#[test]
#[cfg(feature = "async")]
fn capping_a_replaced_copy_keeps_its_time_end() {
	let routes = Producer::new();
	let a = copy();
	routes.serve(a.consume());
	let mut first = a.create_empty(group::Info { start: 3000 }).unwrap();
	first.write_frame(Frame::new(ts(3000), b"x".as_ref())).unwrap();
	first.finish().unwrap();
	let range = track::Range {
		start: crate::track::Start::Time(3000),
		end: Some(3500),
		..Default::default()
	};
	let subscription = Subscription::default()
		.with_ranges([range])
		.with_max(Duration::from_secs(30));
	let sub = routes.consume().subscribe(subscription.into(), None);
	let mut reader = sub.reader.lock().unwrap();
	let (groups, mirrored) = (reader.groups, reader.mirrored.clone());
	let old = &mut reader.copies[0];
	old.replaced = true;
	old.until = Some(Some(3800));
	old.update(&mirrored, &Change::Scalars);
	assert_eq!(
		old.wire_all(&mirrored).ranges,
		vec![range],
		"the time end is inside the cap"
	);

	for key in [3600, 3700] {
		write(&a, key);
	}
	let Poll::Ready(Ok(copy)) = old.poll_ready(groups, &kio::Waiter::noop()) else {
		panic!("the copy answered");
	};
	let mut read = Vec::new();
	while let Some(Ok(Some(group))) = copy.recv_group().now_or_never() {
		read.push(group.start);
	}
	assert_eq!(read, vec![3000]);
}

/// A replaced copy capped at or below where a range starts says nothing of that range, and
/// one capped at or below where it ends says nothing of its end; a cap past either lets
/// the copy place it. A window only a capped copy can place waits instead of taking a
/// range the cap cut short.
#[test]
fn a_capped_copy_places_only_what_its_cap_leaves_whole() {
	let end = Some(3500);
	// Groups 3000 and 3600: the range ends at 3501.
	for (cap, placed) in [(2999, None), (3000, None), (3001, Some(3501))] {
		let routes = Producer::new();
		let a = copy();
		write(&a, 3000);
		write(&a, 3600);
		routes.serve(a.consume());
		let range = track::Range {
			start: crate::track::Start::Time(3000),
			end,
			..Default::default()
		};
		let subscription = Subscription::default().with_ranges([range]).with_max(HOUR);
		let sub = routes.consume().subscribe(subscription.into(), None);
		let mut reader = sub.reader.lock().unwrap();
		let (groups, mirrored) = (reader.groups, reader.mirrored.clone());
		let old = &mut reader.copies[0];
		old.replaced = true;
		assert!(old.poll_ready(groups, &kio::Waiter::noop()).is_ready());
		old.cap(cap - 1, None, &mirrored);
		let window = reader.window();
		assert_eq!(window.is_settled(), placed.is_some(), "{end:?} capped at {cap}");
		assert_eq!(window.end(), placed, "{end:?} capped at {cap}");
	}
}

/// Bounding a replaced copy keeps its live join where the copy resolved it, though its
/// cache moved on since.
#[test]
fn capping_a_replaced_copy_keeps_where_its_live_join_resolved() {
	let routes = Producer::new();
	let a = copy();
	for sequence in 0..=10 {
		write(&a, sequence);
	}
	routes.serve(a.consume());
	// Two behind the newest frame, at 10: group 8.
	let join = track::Start::Live {
		min: Some(Duration::from_millis(2)),
		max: None,
	};
	let subscription = Subscription::default().with_ranges([track::Range::from(join)]);
	let sub = routes.consume().subscribe(subscription.into(), None);
	let mut reader = sub.reader.lock().unwrap();
	let (groups, mirrored) = (reader.groups, reader.mirrored.clone());
	let old = &mut reader.copies[0];
	assert!(old.poll_ready(groups, &kio::Waiter::noop()).is_ready());
	for sequence in 11..=20 {
		write(&a, sequence);
	}
	old.replaced = true;
	old.until = Some(Some(12));
	let asked = old.wire_all(&mirrored);
	assert_eq!(
		asked.ranges,
		[track::Range {
			start: join,
			end: Some(12),
			..Default::default()
		}]
	);
	assert_eq!(asked.placed.get(&0), Some(&8));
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

#[test]
#[cfg(feature = "async")]
fn a_replaced_route_yields_to_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut first = a.create_empty(group::Info { start: 0 }).unwrap();
	first.write_frame(Frame::new(ts(0), b"a0".as_ref())).unwrap();
	assert_eq!(recv(&mut sub).start, 0);

	let b = copy();
	routes.serve(b.consume());
	// Both routes go on to group 1; only the serving one's copy counts.
	for (track, payload) in [(&a, b"a1"), (&b, b"b1")] {
		let mut group = track.create_empty(group::Info { start: 1 }).unwrap();
		group.write_frame(Frame::new(ts(1), payload.as_ref())).unwrap();
		group.finish().unwrap();
	}
	let mut next = recv(&mut sub);
	assert_eq!(next.start, 1);
	assert_eq!(read(&mut next), Some(b"b1".to_vec()));
}

#[test]
#[cfg(feature = "async")]
fn a_group_no_route_continues_is_given_up_once_stale() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(2));
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	// The replacement starts past the group and cannot fetch it; the replaced route
	// stays up but quiet.
	let b = copy();
	routes.serve(b.consume());
	for key in 1..=2 {
		let mut group = b.create_empty(group::Info { start: key * 1000 }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"b".as_ref())).unwrap();
		group.finish().unwrap();
	}
	assert!(reading.read_frame().now_or_never().is_none(), "not stale yet");

	let mut group = b.create_empty(group::Info { start: 3000 }).unwrap();
	group.write_frame(Frame::new(ts(3000), b"b".as_ref())).unwrap();
	assert!(matches!(
		reading.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Old)))
	));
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
		let logical = track::Request::new(Arc::new(broadcast::Info::default()), "video")
			.routes(routes.consume())
			.accept(info());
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

/// A live join that came placed keeps its place in the demand on a new copy once the reader
/// changes its other ranges, before its copies hear of it: resolved afresh against the
/// serving copy's cache, it would start nearer the live edge than where it was placed.
#[test]
fn the_fronts_subscription_keeps_a_placed_join_across_an_unmirrored_edit() {
	for max in [None, Some(HOUR)] {
		let routes = Producer::new();
		let a = copy();
		for sequence in 0..=10 {
			write(&a, sequence);
		}
		routes.serve(a.consume());
		let join = track::Range {
			start: track::Start::Live {
				min: Some(Duration::from_millis(5)),
				max,
			},
			end: Some(1_000_000),
			..Default::default()
		};
		// Holds no group this test writes.
		let later = track::Range {
			start: track::Start::Time(500),
			end: Some(600),
			..Default::default()
		};
		let placed = |ranges: Vec<track::Range>| Subscription {
			placed: [(0, 3)].into(),
			..Subscription::default()
				.with_ranges(ranges)
				.ordered(track::Order::Ascending)
		};
		let preferences = track::Preferences::from(placed(vec![join]));
		let mut sub = routes.consume().subscribe(preferences.clone(), None);
		// Peeked, not taken: the reader handed out nothing, so no boundary raises the join.
		let mut record = Record::default();
		let Poll::Ready(Ok(Some(candidate))) =
			sub.poll_peek_group(false, track::Pick::Next, false, &mut record, &kio::Waiter::noop())
		else {
			panic!("a group to reserve")
		};
		assert_eq!(candidate.key(), 3);
		preferences.update(placed(vec![join, later])).unwrap();
		let asked = routes.subscription(Subscription::default(), 1);
		assert_eq!(asked.ranges[0].start, join.start);
		assert_eq!(asked.placed.get(&0), Some(&3), "max={max:?}");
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
	// A live join `back` behind the newest frame, a range of its own for each.
	let join = |back| track::Start::Live {
		min: Some(Duration::from_millis(back)),
		max: None,
	};
	let ranges = |back| {
		Subscription::default().with_ranges([track::Range {
			start: join(back),
			end: Some(1_000_000 + back),
			..Default::default()
		}])
	};
	let preferences = track::Preferences::from(ranges(5));
	let mut sub = routes.consume().subscribe(preferences.clone(), None);
	let mut record = Record::default();
	let Poll::Ready(Ok(Some(candidate))) =
		sub.poll_peek_group(false, track::Pick::Next, false, &mut record, &kio::Waiter::noop())
	else {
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
	// Resolved at 5, raised to 20, the largest group held, which the copy drains to.
	assert_eq!(start(), (join(5), Some(20)));

	// Changed, but not yet mirrored into the copies.
	preferences.update(ranges(0)).unwrap();
	assert_eq!(start(), (join(0), Some(20)));

	sub.mirror().sync();
	let (b, _requests) = pending_copy();
	routes.serve(b.consume());
	assert_eq!(start(), (join(0), Some(20)));
	preferences.update(ranges(3)).unwrap();
	assert_eq!(start(), (join(3), None), "left for the copy to place");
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
	let join = |back| track::Start::Live {
		min: Some(Duration::from_millis(back)),
		max: None,
	};
	let ranges = |back| {
		Subscription::default()
			.with_ranges([track::Range {
				start: join(back),
				end: Some(1_000_000 + back),
				..Default::default()
			}])
			.ordered(track::Order::Ascending)
	};
	let preferences = track::Preferences::from(ranges(5));
	let mut sub = routes.consume().subscribe(preferences.clone(), None);
	let mut record = Record::default();
	let Poll::Ready(Ok(Some(candidate))) =
		sub.poll_peek_group(false, track::Pick::Next, false, &mut record, &kio::Waiter::noop())
	else {
		panic!("a group to reserve")
	};
	assert_eq!(sub.take(candidate).unwrap().start, 5);
	let start = || {
		let asked = routes.subscription(Subscription::default(), 1);
		(asked.ranges[0].start, asked.placed.get(&0).copied())
	};
	assert_eq!(start(), (join(5), Some(10)));

	a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	// Changed, but not yet mirrored into the copies.
	preferences.update(ranges(3)).unwrap();
	assert_eq!(start(), (join(3), None), "left for the next copy to place");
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
		let Poll::Ready(Ok(Some(candidate))) =
			sub.poll_peek_group(false, track::Pick::Next, false, &mut record, &kio::Waiter::noop())
		else {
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
					sub.poll_peek_group(false, track::Pick::Next, false, &mut record, &kio::Waiter::noop()),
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
/// change log holds, whether they leave the other ranges as they were or not: placing it
/// afresh against the copy's cache now would pass over groups the reader still owes.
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
			start: track::Start::Live {
				min: Some(Duration::from_millis(5)),
				max: None,
			},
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
			let Poll::Ready(Ok(Some(candidate))) =
				sub.poll_peek_group(false, track::Pick::Next, false, &mut record, &kio::Waiter::noop())
			else {
				panic!("a group to reserve")
			};
			sub.take(candidate).unwrap().start
		};
		assert_eq!(next(&mut sub), 5);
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
		assert_eq!(next(&mut sub), 6, "{left:?}: still placed at 5");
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
	let demand = front.subscription().unwrap();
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
	let demand = front.subscription().unwrap();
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
	assert_eq!(routes.subscription(front.subscription().unwrap(), 3).start(), None);
	drop(pending);
	drop(second);
	assert_eq!(routes.subscription(demand, 1).start(), Some(10));
}

/// A front resumes a new copy at the boundary, past the largest group held, whichever
/// reader is behind: what that reader lacks below it is the capped copy's to drain.
#[test]
fn the_fronts_subscription_resumes_at_the_boundary_whichever_reader_is_behind() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut first = subscribe(&front, HOUR);
	let mut second = subscribe(&front, HOUR);
	let resume = || routes.subscription(front.subscription().unwrap(), 2).resume;
	write(&a, 5);
	assert_eq!(recv(&mut first).start, 5);
	assert_eq!(recv(&mut second).start, 5);
	write(&a, 10);
	assert_eq!(recv(&mut second).start, 10);
	assert_eq!(resume(), Some(Position::new(10, 1)), "the first reader is behind");
	assert_eq!(recv(&mut first).start, 10);
	write(&a, 15);
	assert_eq!(recv(&mut first).start, 15);
	assert_eq!(resume(), Some(Position::new(15, 1)), "the second reader is behind");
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
	assert!(reading.poll_read_frame(&waiter).is_pending());
	let b = copy();
	routes.serve(b.consume());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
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
		track::Producer,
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

#[test]
#[cfg(feature = "async")]
fn recovered_groups_and_frames_expire_against_the_new_route() {
	for partial in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(2));
		let open = a.create_empty(group::Info { start: 0 }).unwrap();
		let mut frame = open
			.create_frame(crate::frame::Info {
				size: 4,
				timestamp: ts(0),
			})
			.unwrap();
		frame.write(b"a".as_ref()).unwrap();
		let mut reading = recv(&mut sub);
		let mut chunks = reading.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert!(chunks.read_chunk().now_or_never().unwrap().is_ok());

		let b = copy();
		let replacement = b.create_empty(group::Info { start: 0 }).unwrap();
		let mut replacement_frame = replacement
			.create_frame(crate::frame::Info {
				size: 4,
				timestamp: ts(0),
			})
			.unwrap();
		replacement_frame.write(b"ab".as_ref()).unwrap();
		routes.serve(b.consume());
		assert_eq!(&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..], b"b");
		// Transfer the group cursor too, while its next frame is still pending.
		assert!(reading.read_frame().now_or_never().is_none());
		for key in 1..=4 {
			let mut next = b.create_empty(group::Info { start: key }).unwrap();
			next.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
			next.finish().unwrap();
		}
		if partial {
			assert!(matches!(
				chunks.read_chunk().now_or_never(),
				Some(Err(Error::Stream(StreamError::Old)))
			));
		} else {
			assert!(matches!(
				reading.read_frame().now_or_never(),
				Some(Err(Error::Stream(StreamError::Old)))
			));
		}
	}
}

/// A read that moves a group onto a new route judges it within the reader's own window:
/// newer groups that route holds for others never expire it, and groups in the window do,
/// even below where the new route's subscription starts.
#[test]
#[cfg(feature = "async")]
fn a_recovered_group_expires_only_within_the_readers_window() {
	// The last of the reader's groups, a live join from the first, the group past them the
	// old route holds, the groups the new route holds past the one read, and whether they
	// expire it.
	let cases = [
		(None, None, 1..5, true),
		(Some(0), None, 1..5, false),
		// The old route's group 4 puts the boundary past the window, so the new route's own
		// subscription asks for nothing: its groups 1 to 3 are the reader's all the same.
		(Some(3), Some(4), 1..4, true),
	];
	for (end, held, newer, expires) in cases {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let subscription = Subscription::default().with_ranges([track::Range {
			start: track::Start::within(Duration::from_secs(2)),
			end,
			..Default::default()
		}]);
		let mut sub = logical
			.consume()
			.subscribe(subscription)
			.now_or_never()
			.unwrap()
			.unwrap();
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		assert!(reading.read_frame().now_or_never().is_none());
		if let Some(key) = held {
			write(&a, key);
		}

		let b = copy();
		let mut replacement = b.create_empty(group::Info { start: 0 }).unwrap();
		replacement.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		routes.serve(b.consume());
		// The stalled read moves onto the new route's copy.
		assert!(reading.read_frame().now_or_never().is_none());
		for key in newer {
			let mut next = b.create_empty(group::Info { start: key }).unwrap();
			next.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
			next.finish().unwrap();
		}
		let read = reading.read_frame().now_or_never();
		match expires {
			true => assert!(
				matches!(read, Some(Err(Error::Stream(StreamError::Old)))),
				"end={end:?}"
			),
			false => assert!(read.is_none(), "end={end:?}"),
		}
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

/// A group a replaced copy got past its cap is no group it drains: a later switch asks the
/// next route for it, though that copy stays for a group still read from it.
#[test]
fn a_group_past_a_replaced_copys_cap_is_backfilled() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	for key in 0..=4 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [4, 3, 2, 1, 0]);
	let mut open = a.create_empty(group::Info { start: 5 }).unwrap();
	open.write_frame(Frame::new(ts(5), b"x".as_ref())).unwrap();
	let reading = recv(&mut sub);
	assert_eq!(reading.start, 5);
	let b = received_copy();
	routes.serve(b.consume());
	write(&b, 7);
	assert_eq!(drain(&mut sub, false), [7]);
	// Past the cap at 5, so a never hands it out.
	write(&a, 6);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	let c = received_copy();
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	write(&c, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	drop(reading);
}

/// A bounded reader of keys up to `end`, with an hour's budget.
fn subscribe_until(logical: &track::Producer, end: u64) -> track::Subscriber {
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

/// A bounded read waits for a backfill of a group a replaced copy holds only past its
/// cap, which that copy never hands out.
#[test]
fn a_bounded_read_waits_for_a_group_held_past_a_replaced_copys_cap() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe_until(&logical, 7);
	for key in 0..=4 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [4, 3, 2, 1, 0]);
	let mut open = a.create_empty(group::Info { start: 5 }).unwrap();
	open.write_frame(Frame::new(ts(5), b"x".as_ref())).unwrap();
	let reading = recv(&mut sub);
	let b = received_copy();
	routes.serve(b.consume());
	write(&b, 7);
	assert_eq!(drain(&mut sub, false), [7]);
	// Past the cap at 5, so a never hands it out, and b's route is gone.
	write(&a, 6);
	b.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	let mut c = received_copy();
	routes.serve(c.consume());
	// Its live feed starts at the resume point, so 6 comes only as a fill.
	c.start_at(7).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	write(&c, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	drop(reading);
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

/// An unbounded read asks the serving route again for a group a replaced copy gave up and
/// then ran out past, as a bounded one does: its downstream reader may still be owed it.
#[test]
fn an_unbounded_read_asks_again_for_a_group_a_drained_replaced_copy_lacks() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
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
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert!(asked_for(&b, 3), "{:?}", b.subscription());
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
}

/// A group one route refused to backfill is still asked of the next route, though the
/// reader's preferences never changed.
#[test]
fn a_group_one_route_refused_is_backfilled_by_the_next() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	for key in 0..=4 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [4, 3, 2, 1, 0]);
	let mut open = a.create_empty(group::Info { start: 5 }).unwrap();
	open.write_frame(Frame::new(ts(5), b"x".as_ref())).unwrap();
	let reading = recv(&mut sub);
	let b = received_copy();
	routes.serve(b.consume());
	write(&b, 7);
	assert_eq!(drain(&mut sub, false), [7]);
	write(&a, 6);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	// c's backfill of group 6 fails with its route.
	let c = received_copy();
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	c.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	let d = received_copy();
	routes.serve(d.consume());
	write(&d, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	drop(reading);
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
		let resume = routes.subscription(front.subscription().unwrap(), 2).resume;
		assert_eq!(resume, Some(Position::new(7, 1)), "keeper_first={keeper_first}");
		drop(reading);
	}
}

/// A stalled read still waiting for the new route to continue it is judged within the
/// reader's window too: the new route's groups in it expire the read, though its
/// subscription starts past them.
#[test]
#[cfg(feature = "async")]
fn a_pending_recovery_expires_within_the_readers_window() {
	// The last of the reader's groups, a live join from the first, the group past them the
	// old route holds, the groups the new route holds, and whether they expire it.
	for (end, held, newer, expires) in [(3, Some(4), 1..4, true), (0, None, 1..5, false)] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let subscription = Subscription::default().with_ranges([track::Range {
			start: track::Start::within(Duration::from_secs(2)),
			end: Some(end),
			..Default::default()
		}]);
		let mut sub = logical
			.consume()
			.subscribe(subscription)
			.now_or_never()
			.unwrap()
			.unwrap();
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		assert!(reading.read_frame().now_or_never().is_none());
		if let Some(key) = held {
			write(&a, key);
		}

		// The new route never has group 0, so the read waits on it.
		let b = copy();
		routes.serve(b.consume());
		assert!(reading.read_frame().now_or_never().is_none());
		for key in newer {
			let mut next = b.create_empty(group::Info { start: key }).unwrap();
			next.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
			next.finish().unwrap();
		}
		let read = reading.read_frame().now_or_never();
		match expires {
			true => assert!(
				matches!(read, Some(Err(Error::Stream(StreamError::Old)))),
				"end={end}: {read:?}"
			),
			false => assert!(read.is_none(), "end={end}: {read:?}"),
		}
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

/// A cold route widens its fill to the group's head, but the caller still reads from
/// the frame it asked for.
#[test]
#[cfg(feature = "async")]
fn a_widened_route_fetch_keeps_the_callers_start() {
	let routes = Producer::new();
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let logical = logical(&routes);
	let options = group::Fetch {
		frame_start: 2,
		..Default::default()
	};
	let mut fetching = logical.consume().fetch_group(0, options);
	let waiter = kio::Waiter::noop();
	assert!(kio::Task::poll(&mut *fetching, &waiter).is_pending());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!(request.frame_start(), 0, "the cold copy fills from the head");
	let mut group = request.accept(None).unwrap().expect("a fresh group");
	for frame in 0..4u8 {
		group.write_frame(Frame::new(ts(0), vec![frame])).unwrap();
	}
	group.finish().unwrap();
	let Poll::Ready(Ok(mut group)) = kio::Task::poll(&mut *fetching, &waiter) else {
		panic!("the fill did not resolve the fetch");
	};
	assert_eq!(group.index(), 2);
	let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(&frame.payload[..], &[2]);
}

#[test]
#[cfg(feature = "async")]
fn a_pending_recovery_fetch_does_not_disable_expiry() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(2));
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let b = copy();
	let _dynamic = b.requests();
	routes.serve(b.consume());
	assert!(reading.read_frame().now_or_never().is_none());
	for key in 1..=4 {
		let mut group = b.create_empty(group::Info { start: key * 1000 }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"b".as_ref())).unwrap();
		group.finish().unwrap();
	}
	assert!(matches!(
		reading.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Old)))
	));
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

/// A flap back to the route being read is no route change for an in-flight group, so
/// a sparse group the reader never polled across it keeps reading its own copy.
#[test]
#[cfg(feature = "async")]
fn an_unpolled_flap_back_keeps_reading_a_sparse_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let mut group = a.create_empty(group::Info { start: 0 }).unwrap();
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
	let object = |group: group::Producer, id: u64, payload: &'static [u8]| {
		let header = crate::frame::Header {
			info: crate::frame::Info {
				size: payload.len() as u64,
				timestamp: ts(id),
			},
			fields: Some(Arc::new(super::super::object::Fields {
				id,
				properties: Default::default(),
			})),
			inflated: None,
		};
		let mut frame = group.create_object(header).unwrap();
		frame.write(bytes::Bytes::from_static(payload)).unwrap();
		frame.finish().unwrap()
	};
	group = object(group, 6, b"a");
	group = object(group, 8, b"b");
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::MAX);
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	routes.serve(copy().consume());
	routes.serve(a.consume());
	assert!(reading.read_frame().now_or_never().is_none());
	let _group = object(group, 9, b"c");
	assert_eq!(read(&mut reading), Some(b"c".to_vec()));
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
	assert!(reading.poll_read_frame(&waiter).is_pending());
	routes.serve(copy().consume());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
}

/// As [`a_fetched_group_outlives_its_delivery_giving_up`], mid-frame: the rest's request
/// giving up after only the frame's header arrived ends the fetch rather than asking the
/// route for the same frame again.
#[test]
#[cfg(feature = "async")]
fn a_fetched_frame_recovers_once_from_its_delivery_giving_up() {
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
		let res = chunks.read_chunk().now_or_never();
		assert!(dynamic.requested_fill_group().now_or_never().is_none(), "{reset:?}");
		assert!(
			matches!(&res, Some(Err(Error::Stream(code))) if *code == reset),
			"{reset:?}: {res:?}"
		);
	}
}

/// A fetch answered from a group still arriving over a subscription outlives that
/// delivery giving up on it, as too old, by preempting it as too far behind, or past its
/// delivery timeout: the route is asked for the rest instead, once. The rest's own request
/// giving up the same way stands, so a route preempting every answer costs one request.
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
		assert!(fetched.read_frame().now_or_never().is_none(), "{reset:?}");

		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!((request.key(), request.frame_start()), (0, 1), "{reset:?}");
		let mut rest = request.accept(None).unwrap().expect("a fresh group");
		rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		assert_eq!(read(&mut fetched), Some(b"b".to_vec()), "{reset:?}");
		if again {
			// The rest's own request giving up the same way ends the fetch: the copy it
			// landed in answers, and the route is not asked again.
			rest.handle().abort(Error::Stream(reset.clone())).unwrap();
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
/// fetched group once without asking that route again. Too far behind judges only a
/// subscription's delivery, so it is no verdict on a fetch's first copy (see
/// `a_fetched_group_outlives_its_delivery_giving_up`).
#[test]
#[cfg(feature = "async")]
fn a_verdict_is_never_asked_of_its_own_route() {
	let verdicts = [
		Error::WrongSize,
		Error::Stream(StreamError::GroupTooLarge),
		Error::Stream(StreamError::MalformedTrack),
		Error::Stream(StreamError::TooFarBehind),
		Error::Stream(StreamError::Unauthorized),
	];
	for err in verdicts {
		for fetched in [false, true] {
			if fetched && matches!(err, Error::Stream(StreamError::TooFarBehind)) {
				continue;
			}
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

/// A verdict moves once to the newer route serving, and ends the group when that route's
/// copy repeats it.
#[test]
#[cfg(feature = "async")]
fn a_verdict_every_route_repeats_ends_the_group_once() {
	for fetched in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		let a_requests = a.requests();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = match fetched {
			true => logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap(),
			false => recv(&mut sub),
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		let b = copy();
		let b_requests = b.requests();
		routes.serve(b.consume());
		let mut repeat = b.create_empty(group::Info { start: 0 }).unwrap();
		repeat.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		open.handle().abort(Error::WrongSize).unwrap();
		assert!(reading.read_frame().now_or_never().is_none(), "fetched={fetched}");
		repeat.handle().abort(Error::WrongSize).unwrap();

		for _ in 0..2 {
			let res = reading.read_frame().now_or_never();
			assert!(matches!(res, Some(Err(Error::WrongSize))), "fetched={fetched}: {res:?}");
		}
		assert!(
			a_requests.requested_fill_group().now_or_never().is_none(),
			"fetched={fetched}"
		);
		assert!(
			b_requests.requested_fill_group().now_or_never().is_none(),
			"fetched={fetched}"
		);
	}
}

/// A peer resetting the group with a delivery code continues it from the route's next copy.
#[test]
#[cfg(feature = "async")]
fn a_delivery_failure_continues_from_the_next_route() {
	for code in [StreamError::Internal, StreamError::Cancel, StreamError::ControlTimeout] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		let b = copy();
		let dynamic = b.requests();
		routes.serve(b.consume());
		open.handle().abort(Error::Stream(code.clone())).unwrap();
		assert!(reading.read_frame().now_or_never().is_none(), "{code:?}");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		let mut rest = request.accept(None).unwrap().expect("a fresh group");
		rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		rest.finish().unwrap();
		assert_eq!(read(&mut reading), Some(b"b".to_vec()), "{code:?}");
		assert_eq!(read(&mut reading), None, "{code:?}");
	}
}

/// A fetched frame read to its end no longer holds the logical track, so a caller
/// keeping the handle does not stop the track from parking.
#[test]
#[cfg(feature = "async")]
fn a_read_frame_releases_the_track() {
	let routes = Producer::new();
	let a = copy();
	routes.serve(a.consume());
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();

	let logical = logical(&routes);
	let demand = logical.demand();
	let mut fetched = logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap();
	assert!(demand.is_wanted(), "an open fetched group holds the track");
	let mut frame = fetched.next_frame().now_or_never().unwrap().unwrap().unwrap();
	drop(fetched);
	assert!(demand.is_wanted(), "an unread frame holds the track");
	assert_eq!(frame.read_all().now_or_never().unwrap().unwrap(), b"a".as_ref());
	assert!(!demand.is_wanted(), "a read frame does not");
}

#[test]
#[cfg(feature = "async")]
fn ending_the_front_releases_a_stalled_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let _open = a.create_empty(group::Info { start: 0 }).unwrap();
	let mut reading = recv(&mut sub);
	assert!(reading.read_frame().now_or_never().is_none());
	routes.end(Err(Error::Stream(StreamError::Unroutable)));
	assert!(matches!(
		reading.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::Unroutable)))
	));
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
	// One behind the newest frame, at 5.
	let subscription = Subscription::default()
		.with_ranges([track::Range::from(track::Start::Live {
			min: Some(Duration::from_millis(1)),
			max: Some(std::time::Duration::ZERO),
		})])
		.with_max(Duration::from_secs(10));
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut read = drain(&mut sub, false);
	read.sort();
	assert_eq!(read, [4, 5]);
	assert_eq!(sub.floor(), Some(4));
	assert_eq!(sub.next_in_range(0), Some(4));

	let b = copy();
	routes.serve(b.consume());
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	let readers = routes.readers.lock().unwrap();
	let reader = readers[0].upgrade().unwrap();
	assert_eq!(reader.lock().unwrap().copies.len(), 1, "the first copy was let go");
	drop(readers);
	assert_eq!(sub.floor(), Some(4));
	assert_eq!(sub.next_in_range(0), Some(4));
}

/// Ranges replaced once a route switch let the first copy go still resolve, from the
/// serving copy, whose failover cap bounds what it delivers and not where they resolve.
#[test]
#[cfg(feature = "async")]
fn replaced_ranges_resolve_after_the_first_copy_is_let_go() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);

	let b = copy();
	routes.serve(b.consume());
	for key in 1..=5 {
		write(&b, key);
	}
	assert!(!drain(&mut sub, false).is_empty());
	{
		let readers = routes.readers.lock().unwrap();
		let reader = readers[0].upgrade().unwrap();
		let reader = reader.lock().unwrap();
		assert_eq!(reader.copies.len(), 1, "the first copy was let go");
		assert!(reader.copies[0].floor.is_some(), "the serving copy has a failover cap");
	}

	// A live join one behind the newest frame, at 5.
	let subscription = Subscription::default()
		.with_ranges([
			track::Range::groups(0..1),
			track::Range::from(track::Start::Live {
				min: Some(Duration::from_millis(1)),
				max: Some(std::time::Duration::ZERO),
			}),
		])
		.with_max(Duration::from_secs(10));
	sub.update(subscription).unwrap();
	drain(&mut sub, false);
	assert_eq!(
		sub.next_in_range(1),
		Some(4),
		"the live join resolved on the serving copy"
	);
	assert_eq!(sub.floor(), Some(0));
}

/// A time end resolves on the serving copy even when the start is already absolute.
#[test]
#[cfg(feature = "async")]
fn a_resumed_reader_reports_starts_within_its_time_end() {
	for start in [
		track::Start::Time(0),
		track::Start::Live {
			min: Some(Duration::ZERO),
			max: Some(std::time::Duration::ZERO),
		},
	] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		write(&a, 0);
		routes.serve(a.consume());
		let subscription = Subscription::default()
			.with_ranges([track::Range {
				start,
				end: Some(1),
				..Default::default()
			}])
			.with_max(HOUR);
		let mut sub = logical
			.consume()
			.subscribe(subscription)
			.now_or_never()
			.unwrap()
			.unwrap();
		let _ = sub.poll_start(&kio::Waiter::noop());
		// Where the range starts once delivery starts at `from`, none past its end.
		let start = |sub: &mut track::Subscriber, from: u64| {
			let resolved = sub.resolved_range(0)?;
			let from = resolved.start.max(from);
			resolved.end.is_none_or(|end| end > from).then_some(from)
		};
		assert_eq!(start(&mut sub, 0), Some(0));
		for key in 1..3 {
			write(&a, key);
		}
		assert_eq!(start(&mut sub, 10), None);
		assert_eq!(
			start(&mut sub, 0),
			Some(0),
			"the start stays pinned while the end settles"
		);
	}
}

/// A resumed reader names the next group its ranges cover, so a reader waiting on each
/// group in key walks over the gap between two ranges instead of waiting for it.
#[test]
#[cfg(feature = "async")]
fn a_resumed_reader_names_the_next_group_in_range() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range::groups(0..1), track::Range::groups(10..11)])
		.with_max(Duration::from_secs(10));
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	for key in [0, 5, 10] {
		write(&a, key);
	}
	let mut read = drain(&mut sub, false);
	read.sort();
	assert_eq!(read, [0, 10]);
	assert_eq!(
		sub.next_in_range(1),
		Some(10),
		"the gap between the ranges is never read"
	);
	assert_eq!(sub.next_in_range(11), None);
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
fn a_recovered_group_keeps_its_new_copy_subscribed_during_another_switch() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let _open = a.create_empty(group::Info { start: 0 }).unwrap();
	let mut reading = recv(&mut sub);
	let b = copy();
	let mut replacement = b.create_empty(group::Info { start: 0 }).unwrap();
	replacement.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	let c = copy();
	routes.serve(c.consume());
	assert!(sub.recv_group().now_or_never().is_none());
	let readers = routes.readers.lock().unwrap();
	let reader = readers[0].upgrade().unwrap();
	assert!(reader.lock().unwrap().copies.iter().any(|copy| copy.generation == 2));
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

/// Replay every ordering of independent actions, with the return to A following
/// the switch to B. The payload is the oracle, independent of route bookkeeping.
#[test]
#[cfg(feature = "async")]
fn route_flap_interleavings_preserve_readers() {
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	enum Event {
		SwitchToB,
		ReturnToA,
		FinishA,
		FinishB,
		Update,
		Cancel,
	}

	#[cfg(feature = "async")]
	fn run(events: &[Event], wake_only: bool) {
		let routes = Producer::new();
		let logical = logical(&routes);
		let copies = [copy(), copy()];
		routes.serve(copies[0].consume());
		let mut writers: Vec<_> = copies
			.iter()
			.map(|copy| Some(copy.create_empty(group::Info { start: 0 }).unwrap()))
			.collect();
		writers[0]
			.as_mut()
			.unwrap()
			.write_frame(Frame::new(ts(0), b"first".as_ref()))
			.unwrap();
		let mut subscriptions = [
			Some(subscribe(&logical, Duration::from_secs(10))),
			Some(subscribe(&logical, Duration::from_secs(10))),
		];
		let control = subscriptions[1].as_ref().unwrap().control();
		let mut groups = subscriptions.each_mut().map(|sub| Some(recv(sub.as_mut().unwrap())));
		let wakes = [Arc::new(Wake::default()), Arc::new(Wake::default())];
		let waiters = wakes.each_ref().map(|wake| kio::Waiter::new(wake.clone().into()));
		let mut received: [Vec<Vec<u8>>; 2] = Default::default();
		let mut ended = [false; 2];

		let mut poll = |groups: &mut [Option<group::Consumer>; 2], initial: bool| {
			for i in 0..2 {
				let woken = wakes[i].0.swap(false, std::sync::atomic::Ordering::Relaxed);
				if ended[i] || (!initial && wake_only && !woken) {
					continue;
				}
				let Some(group) = &mut groups[i] else { continue };
				loop {
					match group.poll_read_frame(&waiters[i]) {
						Poll::Ready(Ok(Some(frame))) => received[i].push(frame.payload.to_vec()),
						Poll::Ready(Ok(None)) => {
							ended[i] = true;
							break;
						}
						Poll::Ready(Err(err)) => panic!("{events:?}, wake_only={wake_only}, reader={i}: {err}"),
						Poll::Pending => break,
					}
				}
			}
		};
		poll(&mut groups, true);
		for event in events {
			match event {
				Event::SwitchToB => routes.serve(copies[1].consume()),
				Event::ReturnToA => routes.serve(copies[0].consume()),
				Event::FinishA | Event::FinishB => {
					let index = usize::from(*event == Event::FinishB);
					let mut writer = writers[index].take().unwrap();
					if index == 1 {
						writer.write_frame(Frame::new(ts(0), b"first".as_ref())).unwrap();
					}
					writer.write_frame(Frame::new(ts(1), b"second".as_ref())).unwrap();
					writer.finish().unwrap();
				}
				Event::Update => control
					.update(Subscription::default().prioritized(7).with_max(Duration::from_secs(2)))
					.unwrap(),
				Event::Cancel => {
					groups[0] = None;
					subscriptions[0] = None;
				}
			}
			poll(&mut groups, false);
		}
		assert_eq!(
			received[1],
			[b"first".to_vec(), b"second".to_vec()],
			"{events:?}, wake_only={wake_only}"
		);
		assert!(ended[1], "{events:?}, wake_only={wake_only}: missing group end");
		assert!(
			[b"first".to_vec(), b"second".to_vec()].starts_with(&received[0]),
			"{events:?}: cancelled reader replayed content"
		);
		assert!(
			subscriptions[1].as_mut().unwrap().recv_group().now_or_never().is_none(),
			"{events:?}: duplicate group"
		);
		let demand = copies[0].subscription().expect("surviving reader");
		assert_eq!(demand.policy().priority, 7, "{events:?}");
		assert_eq!(demand.widest(), Duration::from_secs(2), "{events:?}");
		drop(groups);
		drop(subscriptions);
		drop(control);
		for copy in &copies {
			assert!(copy.subscription().is_none(), "{events:?}: cancelled demand survived");
		}
	}

	#[cfg(feature = "async")]
	fn walk(events: &mut Vec<Event>, remaining: &[Event]) {
		if remaining.is_empty() {
			for wake_only in [false, true] {
				run(events, wake_only);
			}
			return;
		}
		for (i, event) in remaining.iter().enumerate() {
			if *event == Event::ReturnToA && !events.contains(&Event::SwitchToB) {
				continue;
			}
			events.push(*event);
			let mut next = remaining.to_vec();
			next.remove(i);
			walk(events, &next);
			events.pop();
		}
	}
	walk(
		&mut Vec::new(),
		&[
			Event::SwitchToB,
			Event::ReturnToA,
			Event::FinishA,
			Event::FinishB,
			Event::Update,
			Event::Cancel,
		],
	);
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
		start: track::Start::within(HOUR),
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
		start: track::Start::within(HOUR),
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
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let budget = Duration::from_secs(1);
		let mut sub = subscribe(if routed { &logical } else { &a }, budget);
		write(&a, 0);
		write(&a, 5);
		// Held, so the replaced copy stays subscribed.
		let _held = recv(&mut sub);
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
		assert_eq!(drain(&mut sub, false), [6, 2, 1], "routed {routed}");
	}
}

/// A replaced copy past the reader's budget is read again once the budget widens, so its
/// late groups outlive the serving copy's stale verdict as they do on one track: compaction
/// judges a copy as the pick does now, not by the verdict letting copies go last made.
#[kio::test]
async fn a_widened_budget_keeps_an_expired_copys_late_groups() {
	let ms = Duration::from_millis;
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(if routed { &logical } else { &a }, ms(1000));
		write(&a, 0);
		write(&a, 5);
		// Held, so the replaced copy stays subscribed once it expires.
		let _held = recv(&mut sub);
		assert_eq!(drain(&mut sub, false), [0]);
		let b = copy();
		if routed {
			routes.serve(b.consume());
		}
		write(if routed { &b } else { &a }, 6);
		// Read within the budget, so no gap below 6 is stale yet.
		kio::clock::sleep(ms(900)).await;
		assert_eq!(drain(&mut sub, false), [6]);
		// A budget past 6 superseding it, the replaced copy expires and goes unread.
		kio::clock::sleep(ms(1500)).await;
		assert!(sub.poll_recv_group(&fresh()).is_pending());
		for key in [4, 2, 1] {
			write(&a, key);
		}
		// Wide enough to read the copy again, not to keep 4: 5 arrived past it.
		sub.update(Subscription::default().with_max(ms(2000))).unwrap();
		assert_eq!(drain(&mut sub, false), [2, 1], "routed {routed}");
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
		let mut sub = subscribe(if routed { &logical } else { &a }, ms(1000));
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
		let mut sub = subscribe(if routed { &logical } else { &a }, ms(1000));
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
		let mut sub = subscribe(&logical, ms(1000));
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
		let mut sub = subscribe(&logical, ms(1000));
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

/// A replaced copy a full budget past the newer group that superseded it hands out none of
/// its late groups, though they are fresh by their own successors there.
#[kio::test]
async fn an_expired_copys_late_groups_stay_unread() {
	let ms = Duration::from_millis;
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, ms(1000));
	write(&a, 0);
	write(&a, 5);
	// Held, so the replaced copy stays subscribed once it expires.
	let _held = recv(&mut sub);
	assert_eq!(drain(&mut sub, false), [0]);
	let b = copy();
	routes.serve(b.consume());
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	kio::clock::sleep(ms(1500)).await;
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	for key in [4, 2, 1] {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
}

/// A backfill of the serving route goes once it delivered what it was asked for, when the
/// only key the local floor keeps out under the resume point is skipped: nothing is left to
/// ask that route, so no copy is kept for the ask.
#[test]
fn a_backfill_goes_once_every_kept_out_key_is_skipped() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.skip_groups(1..2);
	write(&a, 3);
	routes.serve(a.consume());
	let mut sub = subscribe_until(&logical, 5);
	assert_eq!(drain(&mut sub, false), [3, 0]);
	let mut sub = sub.with_range(2..6);
	let b = copy();
	write(&b, 4);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [4]);
	assert!(asked_for(&b, 2), "{:?}", b.subscription());
	write(&b, 2);
	assert_eq!(drain(&mut sub, false), [2]);
	assert!(!asked_for(&b, 2), "{:?}", b.subscription());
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
		start: track::Start::within(HOUR),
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
		start: track::Start::within(HOUR),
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
	let logical = track::Request::new(broadcast.clone(), "audio")
		.routes(routes.consume())
		.accept(crate::track::Info::timed());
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
	let logical = track::Request::new(broadcast.clone(), "audio")
		.routes(routes.consume())
		.accept(crate::track::Info::timed());
	let source = track::Producer::new(broadcast, "audio", crate::track::Info::timed());
	source.received();
	routes.serve(source.consume());
	let sub = match logical
		.consume()
		.subscribe(Subscription::default().with_max(Duration::from_secs(1)))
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
	let logical = track::Request::new(broadcast.clone(), "audio")
		.routes(routes.consume())
		.accept(crate::track::Info::timed());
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
	let logical = track::Request::new(logical_broadcast, "sparse")
		.routes(routes.consume())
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
		let logical = track::Request::new(broadcast.clone(), "video")
			.routes(routes.consume())
			.accept(crate::track::Info::timed());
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
	// Tight source capacity keeps the newest few declared skips while evicting older ones
	// well before the 16-run full-scan watermark.
	let source_pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(3 * 1024));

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
	let outer = track::Request::new(outer_broadcast, "nested")
		.routes(outer_routes.consume())
		.accept(crate::track::Info::timed().with_max_age(None));
	let inner_routes = Producer::new();
	let inner = track::Request::new(inner_broadcast, "nested")
		.routes(inner_routes.consume())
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
		"source pool must evict older skips to exercise short skip retention"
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
