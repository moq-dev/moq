use moq_net::frame::Frame;
use std::task::Poll;

use serde_json::{Value, json};

use super::*;

/// The next key of a scale-less track, whose writes name their group keys: keys only have to
/// increase, so one counter serves every track a test writes.
fn key() -> moq_net::Timestamp {
	thread_local!(static KEY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
	moq_net::Timestamp::unscaled(KEY.with(|key| key.replace(key.get() + 1)))
}

/// A bare timestamp, or one the track's millisecond scale can't hold, is refused before encoding: a header
/// publishes no group, and an op leaves the open group to carry on rather than rolling it.
#[test]
fn a_timed_track_refuses_a_timestamp_it_cannot_carry() {
	let (mut producer, mut track) = producer_on(Config::default(), timed());
	let at = moq_net::Timestamp::from_millis(100).unwrap();
	let huge = moq_net::Timestamp::from_scale((1 << 61) - 1, 1).unwrap();
	let largest =
		|track: &mut moq_net::track::Consumer| track.largest().now_or_never().flatten().map(|position| position.group);
	let refused = |result: crate::Result<()>| {
		assert!(matches!(result, Err(crate::Error::Net(moq_net::Error::Timestamp(_)))));
	};

	refused(producer.push(&rec(1), huge));
	refused(producer.push(&rec(1), key()));
	assert_eq!(largest(&mut track), None, "a refused header published a group");

	producer.push(&rec(1), at).unwrap();
	refused(producer.push(&rec(2), huge));
	refused(producer.pop(1u64, huge));
	producer.push(&rec(2), at).unwrap();
	assert_eq!(largest(&mut track), Some(100), "a refused op rolled the group");

	let _finished = producer.finish().unwrap();
	assert_eq!(
		drain(&mut consumer(track)),
		vec![
			Event::Checkpoint {
				index: 0,
				records: vec![rec(1)]
			},
			Event::Push {
				index: 1,
				value: rec(2)
			},
		]
	);
}

#[test]
fn events_carry_their_frames_timestamp() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed())
		.unwrap();
	let handle = track.consume();
	let mut live = consumer(handle.clone());
	let mut producer = Producer::new(track, Config::default());
	let at = |ms| moq_net::Timestamp::from_millis(ms).unwrap();

	producer.push(&rec(1), at(100)).unwrap();
	producer.push(&rec(2), at(200)).unwrap();
	producer.pop(1u64, at(300)).unwrap();
	let events: Vec<_> = drain_timed(&mut live).into_iter().map(|e| (e.value, e.at)).collect();
	assert_eq!(
		events,
		vec![
			(
				Event::Checkpoint {
					index: 0,
					records: vec![rec(1)]
				},
				at(100)
			),
			(
				Event::Push {
					index: 1,
					value: rec(2)
				},
				at(200)
			),
			(Event::Pop(0..1), at(300)),
		]
	);

	// A reader joining at a later group learns of the retained record from its header, so it
	// gets the header frame's time rather than the record's original push time.
	producer.cut().unwrap();
	producer.push(&rec(3), at(400)).unwrap();
	// Joining at the latest group, as the default subscription does.
	let mut late = consumer(handle);
	let events: Vec<_> = drain_timed(&mut late).into_iter().map(|e| (e.value, e.at)).collect();
	assert_eq!(
		events,
		vec![(
			Event::Checkpoint {
				index: 1,
				records: vec![rec(2), rec(3)]
			},
			at(400)
		)]
	);
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

fn producer(config: Config) -> (Producer<Value>, moq_net::track::Consumer) {
	producer_on(config, moq_net::track::Info::default())
}

fn producer_on(config: Config, info: moq_net::track::Info) -> (Producer<Value>, moq_net::track::Consumer) {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", info)
		.unwrap();
	let consumer = track.consume();
	(Producer::new(track, config), consumer)
}

/// Dropping a finished window changes nothing a reader sees: every group finished, so one
/// still draining gets the rest of the window and the clean end.
#[test]
fn dropping_a_finished_window_still_drains() {
	let (mut producer, track) = producer(Config::default());
	let mut consumer = consumer(track);
	producer.push(&rec(0), key()).unwrap();
	producer.push(&rec(1), key()).unwrap();
	let waiter = kio::Waiter::noop();
	let mut next = || match consumer.poll_next(&waiter) {
		Poll::Ready(next) => next.unwrap().map(|event| event.value),
		Poll::Pending => panic!("expected a window event or its end"),
	};
	assert!(matches!(next(), Some(Event::Checkpoint { index: 0, .. })));

	drop(producer.finish().unwrap());
	assert!(matches!(next(), Some(Event::Push { index: 1, .. })));
	assert!(next().is_none());
}

fn consumer(track: moq_net::track::Consumer) -> Consumer<Value> {
	Consumer::new(track, consumer::Config::default())
}

/// A timed track whose newest group starts at ten seconds, so a group a frame at [`rewound`]
/// would open is refused for starting before it.
fn rejecting_track() -> moq_net::track::Producer {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", timed())
		.unwrap();
	track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(10_000).unwrap(),
			bytes::Bytes::from_static(b"{}"),
		))
		.unwrap()
		.finish()
		.unwrap();
	track
}

/// Before [`rejecting_track`]'s newest group, so a group opened at it is refused.
fn rewound() -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(1_000).unwrap()
}

/// Drain every event currently available without blocking.
fn drain(consumer: &mut Consumer<Value>) -> Vec<Event<Value>> {
	drain_timed(consumer).into_iter().map(|event| event.value).collect()
}

/// Drain every event currently available, with its frame timestamp.
fn drain_timed(consumer: &mut Consumer<Value>) -> Vec<crate::Timed<Event<Value>>> {
	let waiter = kio::Waiter::noop();
	let mut out = Vec::new();
	while let Poll::Ready(Ok(Some(event))) = consumer.poll_next(&waiter) {
		out.push(event);
	}
	out
}

fn rec(n: u64) -> Value {
	json!({ "n": n })
}

#[test]
fn consumer_resumes_at_a_checkpoint_after_losing_a_group() {
	// Any failure is that group's gap: its publisher gave it up for now, or skipped it for good.
	for skip in [false, true] {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", timed())
			.unwrap();
		let mut consumer = consumer(track.consume());
		let mut encoder = Encoder::<Value>::new(Config::default().with_ops(false));

		let first = encoder.push(&rec(0)).unwrap();
		let payload = first.payload.clone();
		first.commit();
		let lost = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, payload))
			.unwrap();
		assert_eq!(
			drain(&mut consumer),
			vec![Event::Checkpoint {
				index: 0,
				records: vec![rec(0)]
			}]
		);
		match skip {
			true => lost.skip(),
			false => lost.abort(),
		}

		let second = encoder.push(&rec(1)).unwrap();
		let payload = second.payload.clone();
		second.commit();
		track
			.append_group(Frame::new(moq_net::Timestamp::from_millis(1).unwrap(), payload))
			.unwrap()
			.finish()
			.unwrap();
		let _track = track.finish().unwrap();

		assert_eq!(
			drain(&mut consumer),
			vec![Event::Push {
				index: 1,
				value: rec(1)
			}]
		);
	}
}

/// A refused frame costs its group, so no later op in it is misnumbered: the next header
/// restates what was missed, at the publisher's indices.
#[test]
fn consumer_resumes_at_a_checkpoint_after_a_refused_frame() {
	let first = || {
		vec![Event::Checkpoint {
			index: 0,
			records: vec![json!("A")],
		}]
	};
	let header = r#"{"offset":0,"records":["A"]}"#;
	for (frames, before) in [
		// A repeated key, malformed JSON, and an op that cannot apply.
		(vec![header, r#"{"push":{"a":1,"a":2}}"#, r#"{"push":"B"}"#], first()),
		(vec![header, r#"{"push":"#, r#"{"push":"B"}"#], first()),
		(vec![header, r#"{"pop":2}"#, r#"{"push":"B"}"#], first()),
		// A refused header leaves a later header-shaped frame unread too.
		(
			vec![
				r#"{"offset":0,"offset":0,"records":[]}"#,
				r#"{"offset":7,"records":["B"]}"#,
			],
			vec![],
		),
	] {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", timed())
			.unwrap();
		let mut consumer = consumer(track.consume());
		let mut at = 0..;
		let mut frame = |payload: &str| {
			let at = moq_net::Timestamp::from_millis(at.next().unwrap()).unwrap();
			Frame::new(at, bytes::Bytes::copy_from_slice(payload.as_bytes()))
		};

		let mut group = track.append_group(frame(frames[0])).unwrap();
		for payload in &frames[1..] {
			group.write_frame(frame(payload)).unwrap();
		}
		group.finish().unwrap();
		assert_eq!(drain(&mut consumer), before, "{frames:?}");

		let mut group = track
			.append_group(frame(r#"{"offset":0,"records":["A","X","B"]}"#))
			.unwrap();
		group.write_frame(frame(r#"{"push":"C"}"#)).unwrap();
		group.finish().unwrap();
		let _track = track.finish().unwrap();

		let missed = if before.is_empty() {
			Event::Checkpoint {
				index: 0,
				records: vec![json!("A"), json!("X"), json!("B")],
			}
		} else {
			Event::Checkpoint {
				index: 1,
				records: vec![json!("X"), json!("B")],
			}
		};
		assert_eq!(
			drain(&mut consumer),
			[
				missed,
				Event::Push {
					index: 3,
					value: json!("C")
				}
			],
			"{frames:?}"
		);
		assert_eq!(consumer.range(), 0..4);
		// The refusal never ends the reader: only the track does.
		assert!(matches!(
			consumer.poll_next(&kio::Waiter::noop()),
			Poll::Ready(Ok(None))
		));
	}
}

/// A record of the wrong type is reported, not read past: every later header restates it, so
/// the reader would otherwise stall in silence.
#[test]
fn a_record_of_the_wrong_type_permanently_ends_the_subscription() {
	for frames in [
		vec![r#"{"offset":0,"records":["one"]}"#],
		vec![r#"{"offset":0,"records":[]}"#, r#"{"push":"one"}"#],
	] {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", timed())
			.unwrap();
		let mut consumer = Consumer::<u64>::new(track.consume(), consumer::Config::default());
		let frame = |payload: &str| {
			Frame::new(
				moq_net::Timestamp::ZERO,
				bytes::Bytes::copy_from_slice(payload.as_bytes()),
			)
		};
		let mut group = track.append_group(frame(frames[0])).unwrap();
		for payload in &frames[1..] {
			group.write_frame(frame(payload)).unwrap();
		}
		let waiter = kio::Waiter::noop();
		assert!(track.demand().wanted());
		assert!(matches!(consumer.poll_next(&waiter), Poll::Ready(Err(_))), "{frames:?}");
		assert!(!track.demand().wanted());
		assert!(matches!(consumer.poll_next(&waiter), Poll::Ready(Err(_))));
		assert!(consumer.update(Default::default()).is_err());
		assert!(matches!(consumer.poll_info(&waiter), Poll::Ready(Err(_))));
	}
}

/// A joiner under the ratio reads the open group, and one over it gets the window restated in a
/// fresh group, where it reads the same records with none of the ops before it.
#[test]
fn a_joiner_over_the_ratio_gets_a_fresh_header() {
	let waiter = kio::Waiter::noop();
	let (mut producer, _track) = producer_on(
		Config::default(),
		moq_net::track::Info::default().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
	);

	// A 32 byte header and a 16 byte push: under the ratio.
	producer.push(&rec(0), moq_net::Timestamp::unscaled(0)).unwrap();
	producer.push(&rec(1), moq_net::Timestamp::unscaled(1)).unwrap();
	let _early = producer.consume();
	assert!(producer.poll_refresh(&waiter).is_pending(), "a join under the ratio");

	producer.push(&rec(2), moq_net::Timestamp::unscaled(2)).unwrap();
	producer.pop(1, moq_net::Timestamp::unscaled(3)).unwrap();
	assert!(producer.poll_refresh(&waiter).is_pending(), "no join, no refresh");
	let mut late = producer.consume();
	assert!(matches!(producer.poll_refresh(&waiter), Poll::Ready(Ok(()))));
	assert!(producer.poll_refresh(&waiter).is_pending(), "answered once");

	let mut fresh = std::iter::from_fn(|| match late.poll_recv_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => Some(group),
		_ => None,
	})
	.last()
	.expect("the fresh group");
	// Restated at the newest key written.
	assert_eq!(fresh.start, 3);
	let Poll::Ready(Ok(Some(header))) = fresh.poll_read_frame(&waiter) else {
		panic!("expected the restating header");
	};
	assert_eq!(
		serde_json::from_slice::<Value>(&header.payload).unwrap(),
		json!({ "offset": 1, "records": [rec(1), rec(2)] })
	);

	// The next edit rides as an op in the fresh group.
	producer.push(&rec(3), key()).unwrap();
	let Poll::Ready(Ok(Some(op))) = fresh.poll_read_frame(&waiter) else {
		panic!("expected an op in the fresh group");
	};
	assert_eq!(
		serde_json::from_slice::<Value>(&op.payload).unwrap(),
		json!({ "push": rec(3) })
	);
}

/// A timed refresh starts one track tick past the last edit.
#[test]
fn a_refresh_starts_after_the_newest_timestamp() {
	let waiter = kio::Waiter::noop();
	let ms = |n| moq_net::Timestamp::from_millis(n).unwrap();
	let (mut producer, _track) = producer_on(
		Config::default(),
		timed().with_refresh(moq_net::track::Refresh::default().with_ratio(1)),
	);
	for n in 0..4 {
		producer.push(&rec(n), ms(100 + n)).unwrap();
	}
	producer.pop(1, ms(200)).unwrap();

	let mut late = producer.consume();
	assert!(matches!(producer.poll_refresh(&waiter), Poll::Ready(Ok(()))));
	let mut fresh = std::iter::from_fn(|| match late.poll_recv_group(&waiter) {
		Poll::Ready(Ok(Some(group))) => Some(group),
		_ => None,
	})
	.last()
	.expect("the fresh group");
	let Poll::Ready(Ok(Some(header))) = fresh.poll_read_frame(&waiter) else {
		panic!("expected the restating header");
	};
	assert_eq!(header.timestamp, ms(201));
}

/// A group's timestamps never decrease, so an edit below the newest one is refused.
#[test]
fn an_edit_below_the_newest_is_refused() {
	let ms = |n| moq_net::Timestamp::from_millis(n).unwrap();
	let (mut producer, _track) = producer_on(Config::default(), timed());
	producer.push(&rec(0), ms(130)).unwrap();
	assert!(producer.push(&rec(1), ms(110)).is_err());
	producer.push(&rec(2), ms(140)).unwrap();
}

/// Without a ratio no join asks for a group, and a finished producer stops refreshing.
#[test]
fn refresh_needs_a_ratio_and_an_open_track() {
	let (mut producer, _track) = producer(Config::default());
	for n in 0..8 {
		producer.push(&rec(n), key()).unwrap();
	}
	let _late = producer.consume();
	assert!(producer.poll_refresh(&kio::Waiter::noop()).is_pending());

	// A clone finishes, so the shared state refuses this handle's refresh.
	let _finished = producer.clone().finish().unwrap();
	assert!(matches!(producer.refresh().now_or_never(), Some(Err(_))));
}

/// A refresh waiting for the first push ends once a clone finishes the track.
#[test]
fn a_refresh_before_the_first_push_ends_with_the_track() {
	let (producer, _track) = producer(Config::default());
	let (waiter, flag) = crate::refresh::flagged();
	assert!(producer.poll_refresh(&waiter).is_pending());
	let _finished = producer.clone().finish().unwrap();
	assert!(flag.take(), "the finish wakes it");
	assert!(matches!(producer.poll_refresh(&waiter), std::task::Poll::Ready(Err(_))));
}

#[test]
fn an_empty_pop_writes_nothing() {
	let (mut producer, mut track) = producer(Config::default());
	producer.pop(5, key()).unwrap();
	let _finished = producer.finish().unwrap();

	// Nothing was ever pushed, so there is nothing to drop and no group to publish.
	assert_eq!(
		track.largest().now_or_never().flatten().map(|position| position.group),
		None
	);
}

#[test]
fn a_rejected_edit_leaves_the_window_unchanged() {
	let track = rejecting_track();
	let mut subscriber = track.subscribe(None).ordered();
	let mut producer = Producer::<Value>::new(track, Config::default());

	// Before the track's newest group, so the header group is refused and publishes nothing.
	assert!(producer.push(&rec(1), rewound()).is_err());
	assert_eq!(producer.range(), 0..0);
	assert!(producer.window().is_empty());

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(group))) = subscriber.poll_next_group(&waiter) else {
		panic!("the track's own group is there");
	};
	assert_eq!(group.start, 10_000);
	assert!(subscriber.poll_next_group(&waiter).is_pending());
}

#[test]
fn the_window_stays_readable_after_finish() {
	let (producer, mut track) = producer(Config::default());
	let mut clone = producer.clone();
	clone.push(&rec(1), key()).unwrap();
	let finished = producer.finish().unwrap();

	assert_eq!(finished.window(), vec![rec(1)]);
	assert_eq!(finished.range(), 0..1);
	let mut mirror = finished.consume();
	assert_eq!(
		mirror.largest().now_or_never().flatten().map(|position| position.group),
		track.largest().now_or_never().flatten().map(|position| position.group)
	);
	// A clone sharing the finished state refuses edits, and finishing it again does nothing.
	assert!(matches!(
		clone.push(&rec(2), key()),
		Err(crate::Error::Net(moq_net::Error::Closed))
	));
	let _finished = clone.finish().unwrap();
}

/// A track another handle already ended still has its open group closed by this producer's
/// finish, which then refuses edits even though the end leaves room below it.
#[test]
fn finish_closes_the_group_on_a_track_already_ended() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default())
		.unwrap();
	let mut subscriber = track.subscribe(None).ordered();
	let mut producer = Producer::<Value>::new(track.clone(), Config::default());
	producer.push(&rec(1), key()).unwrap();
	let _track = track.finish().unwrap();
	let _finished = producer.clone().finish().unwrap();

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_next_group(&waiter) else {
		panic!("expected the window group");
	};
	while let Poll::Ready(Ok(Some(_))) = group.poll_read_frame(&waiter) {}
	assert!(
		matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))),
		"the group ends rather than waiting for a producer that finished"
	);
	assert!(matches!(
		producer.push(&rec(2), key()),
		Err(crate::Error::Net(moq_net::Error::Closed))
	));
	assert!(matches!(
		producer.pop(1, key()),
		Err(crate::Error::Net(moq_net::Error::Closed))
	));
	assert_eq!(producer.window(), vec![rec(1)]);
}

#[test]
fn a_large_gap_is_one_skip_event() {
	let mut decoder = Decoder::<Value>::new(consumer::Config::default());
	let mut group = decoder.group();
	group.decode(br#"{"offset":0,"records":[]}"#).unwrap();
	let mut group = decoder.group();
	group.decode(br#"{"offset":9007199254740991,"records":[]}"#).unwrap();

	assert_eq!(decoder.next_event(), Some(Event::Skip(0..super::encoder::MAX_INDEX)));
	assert_eq!(decoder.next_event(), None);
}

#[test]
fn cut_finishes_the_group_and_the_next_edit_restates() {
	// The superseded first group is inspected too, so it must stay fresh.
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", moq_net::track::Info::default().with_max_age(None))
		.unwrap();
	let replay = moq_net::track::Subscription::default()
		.with_ranges([moq_net::track::Range::ALL.with_order(moq_net::track::Order::Ascending)]);
	let mut groups = track.subscribe(replay);
	let mut producer = Producer::<Value>::new(track, Config::default());

	producer.cut().unwrap();
	producer.push(&rec(0), key()).unwrap();
	producer.push(&rec(1), key()).unwrap();
	producer.cut().unwrap();
	producer.cut().unwrap();
	producer.push(&rec(2), key()).unwrap();

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(mut first))) = groups.poll_recv_group(&waiter) else {
		panic!("the first group is published");
	};
	assert_eq!(first.frame_count(), 2);
	assert!(first.poll_finished(&waiter).is_ready(), "cut finishes the open group");

	let Poll::Ready(Ok(Some(mut second))) = groups.poll_recv_group(&waiter) else {
		panic!("the next edit opens a group");
	};
	let Poll::Ready(Ok(Some(header))) = second.poll_read_frame(&waiter) else {
		panic!("the group starts with a header");
	};
	let header: Value = serde_json::from_slice(&header.payload).unwrap();
	assert_eq!(header, json!({ "offset": 0, "records": [rec(0), rec(1), rec(2)] }));
	assert!(groups.poll_recv_group(&waiter).is_pending());
}

/// A repeated key is refused in a header, in a record, and in the op object itself.
#[test]
fn duplicate_keys_are_refused() {
	let vectors = crate::strict::test::vectors();
	for record in &vectors.refused {
		let mut decoder = Decoder::<Value>::new(consumer::Config::default());
		let mut group = decoder.group();
		let header = format!(r#"{{"offset":0,"records":[{record}]}}"#);
		let err = group.decode(header.as_bytes()).unwrap_err();
		assert!(matches!(err, crate::Error::DuplicateKey), "{header}: {err}");

		group.decode(br#"{"offset":0,"records":[]}"#).unwrap();
		let push = format!(r#"{{"push":{record}}}"#);
		let err = group.decode(push.as_bytes()).unwrap_err();
		assert!(matches!(err, crate::Error::DuplicateKey), "{push}: {err}");
	}
	for record in &vectors.accepted {
		let mut decoder = Decoder::<Value>::new(consumer::Config::default());
		let mut group = decoder.group();
		group
			.decode(format!(r#"{{"offset":0,"records":[{record}]}}"#).as_bytes())
			.unwrap();
		group.decode(format!(r#"{{"push":{record}}}"#).as_bytes()).unwrap();
	}

	let mut decoder = Decoder::<Value>::new(consumer::Config::default());
	let mut group = decoder.group();
	let err = group.decode(br#"{"offset":0,"offset":0,"records":[]}"#).unwrap_err();
	assert!(matches!(err, crate::Error::DuplicateKey), "{err}");
	group.decode(br#"{"offset":0,"records":[]}"#).unwrap();
	let err = group.decode(br#"{"pop":0,"pop":0}"#).unwrap_err();
	assert!(matches!(err, crate::Error::DuplicateKey), "{err}");
}

/// The last frame of each trace is refused, and leaves the group's range as it was.
#[test]
fn malformed_frames_are_refused() {
	const EMPTY: &str = r#"{"offset":0,"records":[]}"#;
	let cases: [(&[&str], &str); 9] = [
		// Indices are integers a double holds exactly, so JS counts them alike.
		(&[], r#"{"offset":9007199254740992,"records":[]}"#),
		(&[r#"{"offset":9007199254740991,"records":[]}"#], r#"{"push":null}"#),
		// A checkpoint starts inside its window.
		(&[], r#"{"offset":2,"start":1,"records":[]}"#),
		// Every group opens with a header, and holds only that one.
		(&[], r#"{"push":null}"#),
		(&[EMPTY], EMPTY),
		// One value per frame.
		(&[], r#"{"offset":0,"records":[]} {}"#),
		(&[EMPTY], r#"{"push":1}junk"#),
		(&[EMPTY], r#"{"pop":0}{"pop":0}"#),
		(&[EMPTY], r#"{"pop":1}"#),
	];
	for (accepted, refused) in cases {
		let mut decoder = Decoder::<Value>::new(consumer::Config::default());
		// An earlier group's header doesn't stand in for this one's.
		decoder.group().decode(EMPTY.as_bytes()).unwrap();
		let mut group = decoder.group();
		for frame in accepted {
			group.decode(frame.as_bytes()).unwrap();
		}
		let range = group.range();
		assert!(group.decode(refused.as_bytes()).is_err(), "{accepted:?} then {refused}");
		assert_eq!(group.range(), range, "{accepted:?} then {refused}");
	}
}
