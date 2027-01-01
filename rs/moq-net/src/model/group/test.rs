use super::*;
use crate::frame::Frame;
use bytes::Bytes;
#[cfg(feature = "async")]
use futures_util::FutureExt;

/// A plain head of `entries` from its group's first object.
fn whole(entries: Vec<Entry>) -> Head {
	Head {
		extent: Extent {
			start: 0,
			end: entries.len(),
			compressed: false,
			meta: false,
			bytes: 0,
		},
		first_object: true,
		entries,
	}
}

/// A group's timestamps never decrease: a frame below its predecessor is refused where it
/// is created, by every write path, and a tie is fine.
#[test]
fn a_frame_below_its_predecessor_is_refused() {
	let ms = |ms| Timestamp::from_millis(ms).unwrap();
	for mode in 0..3 {
		for (start, timestamps, refused) in [
			(0, [0, 40, 40], None),
			(0, [0, 80, 40], Some(2)),
			(10, [15, 12, 20], Some(1)),
		] {
			let mut group = Some(Info { start }.produce());
			let consumer = group.as_ref().unwrap().consume();
			let timestamps = timestamps.map(ms);
			let res = match mode {
				1 => {
					let mut frames = frame::Buffer::<3>::new();
					for timestamp in timestamps {
						frames.push(Frame::new(timestamp, Bytes::new())).unwrap();
					}
					group.as_mut().unwrap().write_frames(&mut frames)
				}
				_ => timestamps.into_iter().try_for_each(|timestamp| match mode {
					0 => group.as_mut().unwrap().write_frame(Frame::new(timestamp, Bytes::new())),
					_ => {
						let frame = group.take().unwrap().create_frame(frame::Info { size: 0, timestamp })?;
						group = Some(frame.finish()?);
						Ok(())
					}
				}),
			};
			let label = format!("mode {mode}, start {start}");
			match refused {
				None => res.unwrap(),
				Some(_) => assert!(
					matches!(res, Err(Error::Stream(StreamError::TimestampMismatch))),
					"{label}: {res:?}"
				),
			}
			// A refused batch writes none of it.
			let written = match (mode, refused) {
				(1, Some(_)) => 0,
				(_, refused) => refused.unwrap_or(3),
			};
			assert_eq!(consumer.frame_count(), written, "{label}");
		}
	}
}

#[test]
fn adopted_heads_keep_the_highest_pts_beside_the_tail() {
	let head = whole(
		[0, 80, 40]
			.into_iter()
			.map(|ms| Entry::plain(Frame::new(Timestamp::from_millis(ms).unwrap(), Bytes::new()).into(), 0))
			.collect(),
	);
	for tail in [None, Some(20), Some(120)] {
		let mut group = Info { start: 0 }.produce();
		group.start_at(3).unwrap();
		if let Some(ms) = tail {
			group
				.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), Bytes::new()))
				.unwrap();
		}
		group.handle.adopt_head(&head);
		let Timeline::Timed { start, latest } = group.handle.state.read().timeline else {
			panic!("adopted timestamps are timed")
		};
		assert_eq!(start, Timestamp::from_millis(0).unwrap());
		assert_eq!(
			latest,
			Timestamp::from_millis(tail.unwrap_or(0).max(80)).unwrap(),
			"tail {tail:?}"
		);
		group.finish().unwrap();
	}
}

#[test]
fn a_zero_group_pts_keeps_its_track_scale_and_untimed_stays_unstamped() {
	let mut timed = Producer::new(
		Info { start: 0 },
		track::Info::default().with_timescale(Timescale::MICRO),
		Default::default(),
	);
	timed
		.write_frame(Frame::new(Timestamp::from_micros(0).unwrap(), Bytes::new()))
		.unwrap();
	assert_eq!(timed.handle.latest(), Some(Timestamp::from_micros(0).unwrap()));
	timed.finish().unwrap();
	let mut untimed = Info { start: 0 }.produce_untimed();
	assert_eq!(untimed.handle.latest(), None);
	untimed
		.write_frame(Frame::new(crate::Timestamp::unscaled(untimed.start), Bytes::new()))
		.unwrap();
	assert_eq!(untimed.handle.latest(), None);
	untimed.finish().unwrap();
}

/// Fields sit beside the frames only from the first fielded one, so every read path
/// must line them up by index across plain frames and prefetch batches.
#[test]
#[cfg(feature = "async")]
fn object_fields_follow_their_frames_through_every_read() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut group = Producer::new(Info::from(0u64), track::Info::default(), cache);
	group
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(group.start),
			Bytes::from_static(b"p"),
		))
		.unwrap();
	let plain = pool.used();
	// Ten fielded frames span two prefetch batches, then plain frames follow.
	for id in 1..=10u64 {
		let header = frame::Header {
			info: frame::Info {
				size: 1,
				timestamp: Timestamp::unscaled(0),
			},
			fields: Some(Arc::new(super::super::object::Fields {
				id: id * 10,
				properties: Default::default(),
			})),
			inflated: None,
		};
		let mut frame = group.create_object(header).unwrap();
		frame.write(Bytes::from_static(b"f")).unwrap();
		group = frame.finish().unwrap();
	}
	assert!(pool.used() > plain + 10, "the metadata table is charged");
	for _ in 0..Prefetch::CAP {
		group
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(group.start),
				Bytes::from_static(b"p"),
			))
			.unwrap();
	}
	let group = group.finish().unwrap();
	let expected = |index: u64| (1..=10).contains(&index).then_some(index * 10);

	let mut objects = group.consume();
	let waiter = kio::Waiter::noop();
	for index in 0..(11 + Prefetch::CAP as u64) {
		let Poll::Ready(Ok(Some(object))) = objects.poll_read_object(&waiter) else {
			panic!("frame {index} is ready");
		};
		assert_eq!(object.fields.map(|fields| fields.id), expected(index), "frame {index}");
	}

	// A public read leaves the batch's fields for a later streamed read to find.
	let mut mixed = group.consume();
	mixed.read_frame().now_or_never().unwrap().unwrap().unwrap();
	for index in 1..Prefetch::CAP as u64 {
		let frame = mixed.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(
			frame.fields.as_ref().map(|fields| fields.id),
			expected(index),
			"frame {index}"
		);
	}
	// Public reads never take a batch's fields, so a plain batch after them must not
	// hand the stale ones to a wire read.
	for _ in 0..Prefetch::CAP {
		mixed.read_frame().now_or_never().unwrap().unwrap().unwrap();
	}
	for index in (2 * Prefetch::CAP as u64)..(11 + Prefetch::CAP as u64) {
		let Poll::Ready(Ok(Some(object))) = mixed.poll_read_object(&waiter) else {
			panic!("frame {index} is ready");
		};
		assert_eq!(object.fields.map(|fields| fields.id), None, "frame {index}");
	}

	drop((objects, mixed));
	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(group);
	assert_eq!(pool.used(), 0);
}

/// A metadata copy keeps each header's object fields, so a relay forwards sparse object
/// IDs and properties from it as it would from a payload copy.
#[test]
#[cfg(feature = "async")]
fn metadata_headers_keep_their_object_fields() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut group = Producer::new_meta(Info::from(0u64), track::Info::default(), cache);
	group
		.set_wire(Wire {
			sparse: false,
			first_object: true,
			first_id: 0,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	for (id, size) in [(0, 5), (7, 3)] {
		group
			.write_object_header(frame::Header {
				info: frame::Info {
					size,
					timestamp: Timestamp::unscaled(0),
				},
				fields: (id != 0).then(|| {
					Arc::new(super::super::object::Fields {
						id,
						properties: Default::default(),
					})
				}),
				inflated: None,
			})
			.unwrap();
	}
	let wire = group.wire().unwrap();
	assert!(wire.sparse, "object 7 at index 1 is sparse");
	assert_eq!(wire.last, Some(7));

	let group = group.finish().unwrap();
	let mut objects = group.consume();
	let waiter = kio::Waiter::noop();
	for (id, size) in [(None, 5), (Some(7), 3)] {
		let Poll::Ready(Ok(Some(object))) = objects.poll_read_object(&waiter) else {
			panic!("object {id:?} is ready");
		};
		assert_eq!(object.fields.map(|fields| fields.id), id);
		assert_eq!(object.inflated, Some(size));
		assert!(object.frame.payload.is_empty());
	}
	drop(objects);
	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(group);
	assert_eq!(pool.used(), 0);
}

#[test]
#[cfg(feature = "async")]
fn terminal_metadata_stays_charged_after_frames_are_released() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut group = Producer::new(Info::from(0u64), track::Info::default(), cache);
	group
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(group.start),
			Bytes::from_static(b"payload"),
		))
		.unwrap();
	let fields = super::super::object::Fields {
		id: 4,
		properties: Default::default(),
	};
	let charged = size_of::<Relay>() as u64 + fields.heap();
	group.set_end_object(fields.clone()).unwrap();
	assert!(matches!(group.set_end_object(fields), Err(Error::MalformedTrack)));
	let group = group.finish().unwrap();
	let consumer = group.consume();
	group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(group);
	assert_eq!(consumer.end_object().unwrap().id, 4);
	assert_eq!(pool.used(), charged);
	drop(consumer);
	assert_eq!(pool.used(), 0);
}

#[test]
#[cfg(feature = "async")]
fn a_leading_gap_may_reach_below_where_the_copy_starts() {
	for (gap, fetchable) in [(Some(6), true), (Some(4), true), (Some(3), false), (None, false)] {
		let mut group = Info { start: 0 }.produce_untimed();
		group.start_at(2).unwrap();
		group
			.set_wire(Wire {
				sparse: true,
				first_object: false,
				first_id: 6,
				extensions: true,
				has_end: true,
				hole: None,
				last: None,
			})
			.unwrap();
		group.mark_gap(6, gap).unwrap();
		assert_eq!(group.wire().unwrap().fetchable(), fetchable, "{gap:?}");
	}
}

/// Timestamp Object IDs skip the ticks between frames with no gap mark, so a timed copy
/// never holds a hole: a FETCH judges its missing head by its first ID instead.
#[test]
#[cfg(feature = "async")]
fn a_timed_copy_skips_ids_without_a_hole() {
	let group = Info { start: 0 }.produce();
	group
		.set_wire(Wire {
			sparse: false,
			first_object: true,
			first_id: 0,
			extensions: true,
			has_end: true,
			hole: None,
			last: Some(0),
		})
		.unwrap();
	group.mark_gap(33, None).unwrap();
	assert!(group.wire().unwrap().fetchable());
}

/// A join's Largest Object resumes the moq-timestamp derivation from the last frame it
/// reached, and always agrees with deriving every frame's ID from frame 0: across ties,
/// skipped ticks, a frame still streaming in, and queries that skip several writes.
#[test]
#[cfg(feature = "async")]
fn the_last_timed_id_matches_a_fresh_derivation() {
	const START: u64 = 1_000;
	let mut group = Info { start: START }.produce();
	let consumer = group.consume();
	let (mut written, mut prior, mut time) = (Vec::new(), None, START);
	let mut fresh = |written: &[u64]| {
		let mut id = None;
		for &dts in written {
			id = Some(crate::ietf::object::timestamp_object_id(START, id, dts).0);
		}
		prior = id;
		id
	};
	// A cheap deterministic mix of ties, single ticks, and gaps.
	let mut seed = 0x9e37_79b9_u64;
	for step in 0..200u64 {
		seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
		if step > 0 {
			time += [0, 0, 1, 33][(seed >> 33) as usize % 4];
		}
		let at = Timestamp::from_millis(time).unwrap();
		written.push(time);
		if step % 7 == 3 {
			// Streamed: its ID counts from the moment its header opens it.
			let mut frame = group.create_frame(frame::Info { size: 1, timestamp: at }).unwrap();
			assert_eq!(
				consumer.last_object_edge().map(|object| object.id),
				fresh(&written),
				"step {step}: open frame"
			);
			frame.write(Bytes::from_static(b"x")).unwrap();
			group = frame.finish().unwrap();
		} else {
			group.write_frame(Frame::new(at, Bytes::from_static(b"x"))).unwrap();
		}
		if !seed.is_multiple_of(3) {
			assert_eq!(
				consumer.last_object_edge().map(|object| object.id),
				fresh(&written),
				"step {step}"
			);
		}
	}
	assert_eq!(consumer.last_object_edge().map(|object| object.id), fresh(&written));
	assert!(prior.unwrap() > written.len() as u64, "the sequence skipped ticks");
}

#[test]
fn demand_watches_readers_without_keeping_the_group_alive() {
	let waiter = kio::Waiter::noop();
	let producer = Info { start: 7 }.produce();
	let mut demand = producer.demand();
	assert_eq!(demand.start(), 7);
	assert!(!demand.wanted());
	assert!(matches!(demand.poll_wanted_changed(&waiter), Poll::Ready(Ok(false))));
	assert!(demand.poll_wanted_changed(&waiter).is_pending());

	let first = producer.consume();
	let second = first.clone();
	assert!(demand.wanted());
	assert!(matches!(demand.poll_wanted_changed(&waiter), Poll::Ready(Ok(true))));
	drop(first);
	assert!(demand.poll_wanted_changed(&waiter).is_pending());

	// A clone reports the current value first, whatever the original last returned.
	let mut clone = demand.clone();
	assert!(matches!(clone.poll_wanted_changed(&waiter), Poll::Ready(Ok(true))));

	drop(second);
	assert!(matches!(demand.poll_wanted_changed(&waiter), Poll::Ready(Ok(false))));
	drop(producer);
	assert!(!demand.wanted());
	assert!(matches!(
		demand.poll_wanted_changed(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
}

/// What outlives a group, such as the [`Fate`] a track keeps, pins none of its frames.
#[test]
fn a_dropped_group_frees_its_frames() {
	let mut group = Info::from(0u64).produce();
	let fate = group.handle().fate();
	let payload = Bytes::from(vec![7; 100]);
	for _ in 0..10 {
		group
			.write_frame(Frame::new(group.key_time(), payload.clone()))
			.unwrap();
	}
	assert!(!payload.is_unique());
	drop(group.finish().unwrap());
	assert!(payload.is_unique(), "a frame outlived its group");
	assert!(!fate.failed());
}

/// The fixed overhead covers the first frame's slot, and each segment of slots after it
/// is charged when it is allocated, whichever way the frame is written. All of it is
/// released with the frames.
#[test]
fn frame_slots_are_charged_and_released() {
	for mode in 0..3 {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut group = Producer::new(Info::from(0u64), track::Info::timed(), cache);
		for index in 0..6 {
			let heap = group.handle.state.read().log.heap();
			let before = pool.used();
			match mode {
				0 => group
					.write_frame(Frame::new(group.key_time(), bytes::Bytes::new()))
					.unwrap(),
				1 => {
					let mut buffer = frame::Buffer::<1>::new();
					buffer.push(Frame::new(Timestamp::ZERO, bytes::Bytes::new())).unwrap();
					group.write_frames(&mut buffer).unwrap();
				}
				_ => {
					let frame = group
						.create_frame(frame::Info {
							size: 0,
							timestamp: Timestamp::ZERO,
						})
						.unwrap();
					group = frame.finish().unwrap();
				}
			}
			let grown = group.handle.state.read().log.heap() - heap;
			assert_eq!(pool.used() - before, grown as u64);
			match index {
				0 => assert_eq!(grown, 0, "the fixed overhead covers the first slot"),
				1 | 5 => assert!(grown > 0, "frame {index} needs a segment"),
				_ => assert_eq!(grown, 0, "frame {index} fits its segment"),
			}
		}
		let consumer = group.consume();
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(group);
		assert_eq!(consumer.cursor.state.read().log.heap(), 0, "the segments are freed");
		assert!(consumer.cursor.state.read().is_empty());
	}
}

#[test]
#[cfg(feature = "async")]
fn basic_frame_reading() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"frame0")))
		.unwrap();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"frame1")))
		.unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	let f0 = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(f0.size, 6);
	let f1 = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(f1.size, 6);
	let end = consumer.next_frame().now_or_never().unwrap().unwrap();
	assert!(end.is_none());
}

#[test]
#[cfg(feature = "async")]
fn read_frame_preserves_timestamp() {
	let mut producer = Info { start: 0 }.produce();
	let timestamp = Timestamp::from_micros(20_000).unwrap();
	producer
		.write_frame(Frame::new(timestamp, Bytes::from_static(b"hello")))
		.unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.timestamp.as_micros().unwrap(), 20_000);
	assert_eq!(frame.payload, Bytes::from_static(b"hello"));
}

/// An untimed frame reads back untimed, and still counts as the group's first frame:
/// an empty group and a group on an untimed track are different answers.
#[test]
#[cfg(feature = "async")]
fn an_untimed_frame_still_starts_the_group() {
	let mut producer = Info { start: 0 }.produce_untimed();
	let waiter = kio::Waiter::noop();
	assert!(
		producer.handle.poll_started(&waiter).is_pending(),
		"nothing presented yet"
	);

	producer
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(producer.start),
			Bytes::from_static(b"hello"),
		))
		.unwrap();
	let producer = producer.finish().unwrap();

	assert!(producer.handle.poll_started(&waiter).is_ready());
	assert_eq!(producer.handle.timestamp(), None);
	assert_eq!(producer.handle.latest(), None);

	let mut consumer = producer.consume();
	let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.timestamp, Timestamp::unscaled(0));
	assert_eq!(frame.payload, Bytes::from_static(b"hello"));
}

/// `is_started()` must already be true by the moment `poll_started` wakes its waiter, across
/// every path that starts a group: a reader woken on `GroupState` release would otherwise see
/// `is_started() == false` while `poll_started` sees the started state and skips registering.
#[test]
fn is_started_is_visible_when_poll_started_wakes() {
	use std::sync::atomic::{AtomicBool, Ordering};
	use std::task::{Wake, Waker};

	struct Observe {
		handle: Handle,
		woken: AtomicBool,
		started_on_wake: AtomicBool,
	}

	impl Wake for Observe {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}

		fn wake_by_ref(self: &Arc<Self>) {
			self.woken.store(true, Ordering::SeqCst);
			assert!(
				!self.handle.cache.spans_locked(),
				"inline reader could deadlock writing a sibling"
			);
			if self.handle.is_started() {
				self.started_on_wake.store(true, Ordering::SeqCst);
			}
		}
	}

	let check = |label: &str, handle: &Handle, start: Box<dyn FnOnce()>| {
		let obs = Arc::new(Observe {
			handle: handle.clone(),
			woken: AtomicBool::new(false),
			started_on_wake: AtomicBool::new(false),
		});
		let waiter = kio::Waiter::new(Waker::from(obs.clone()));
		assert!(handle.poll_started(&waiter).is_pending(), "{label}: starts pending");
		start();
		assert!(obs.woken.load(Ordering::SeqCst), "{label}: poll_started waiter woke");
		assert!(
			obs.started_on_wake.load(Ordering::SeqCst),
			"{label}: is_started() was false when poll_started woke"
		);
		assert!(
			handle.poll_started(&kio::Waiter::noop()).is_ready(),
			"{label}: ready after start"
		);
	};

	// 1. write_frame
	let mut producer = Info { start: 0 }.produce();
	let handle = producer.handle.clone();
	check(
		"write_frame",
		&handle,
		Box::new(move || {
			producer
				.write_frame(Frame::new(
					Timestamp::from_millis(10).unwrap(),
					Bytes::from_static(b"a"),
				))
				.unwrap();
		}),
	);

	// 2. write_frames
	let mut producer = Info { start: 0 }.produce();
	let handle = producer.handle.clone();
	check(
		"write_frames",
		&handle,
		Box::new(move || {
			let mut frames = frame::Buffer::<1>::new();
			frames
				.push(Frame::new(
					Timestamp::from_millis(10).unwrap(),
					Bytes::from_static(b"a"),
				))
				.unwrap();
			producer.write_frames(&mut frames).unwrap();
		}),
	);

	// 3. create_frame (create_object)
	let producer = Info { start: 0 }.produce();
	let handle = producer.handle.clone();
	check(
		"create_frame",
		&handle,
		Box::new(move || {
			let frame = producer
				.create_frame(frame::Info {
					size: 1,
					timestamp: Timestamp::from_millis(10).unwrap(),
				})
				.unwrap();
			drop(frame);
		}),
	);

	// 4. finish_at on an empty group
	let producer = Info { start: 0 }.produce();
	let handle = producer.handle.clone();
	check(
		"finish_at",
		&handle,
		Box::new(move || {
			let _ = producer.finish_at(10).unwrap();
		}),
	);

	// 5. adopt_head (take_head / settle_head)
	let mut donor = Info { start: 0 }.produce();
	donor
		.write_frame(Frame::new(
			Timestamp::from_millis(10).unwrap(),
			Bytes::from_static(b"a"),
		))
		.unwrap();
	let handoff = donor.consume().handoff();
	donor.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(donor);
	let head = handoff.head().expect("salvaged head");

	let mut successor = Info { start: 0 }.produce();
	successor.start_at(1).unwrap();
	let handle = successor.handle.clone();
	check(
		"adopt_head",
		&handle,
		Box::new(move || {
			successor.handle.adopt_head(&head);
		}),
	);
}

/// A track is all timed or all untimed, so a frame that doesn't match it is refused.
#[test]
fn a_mismatched_frame_is_refused() {
	let time = |timed| match timed {
		true => Timestamp::ZERO,
		false => Timestamp::unscaled(0),
	};
	for timed in [false, true] {
		let mut group = if timed {
			Info { start: 0 }.produce()
		} else {
			Info { start: 0 }.produce_untimed()
		};
		let mut frames = frame::Buffer::<2>::new();
		frames.push(Frame::new(time(timed), Bytes::from_static(b"a"))).unwrap();
		frames.push(Frame::new(time(!timed), Bytes::from_static(b"b"))).unwrap();
		assert!(matches!(
			group.write_frames(&mut frames),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
		assert_eq!(frames.len(), 2, "a refused tail leaves the whole batch intact");
		assert_eq!(group.frame_count(), 0, "a refused tail publishes no prefix");
		assert!(!group.handle().is_aborted(), "a bad timestamp does not fail the group");
		group.finish().unwrap();
	}

	let mut untimed = Info { start: 0 }.produce_untimed();
	assert!(matches!(
		untimed.write_frame(Frame::new(untimed.key_time(), Bytes::from_static(b"x"))),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));

	let mut timed = Info { start: 0 }.produce();
	assert!(matches!(
		timed.write_frame(Frame::new(
			crate::Timestamp::unscaled(timed.start),
			Bytes::from_static(b"x")
		)),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	// A scale-less frame carries its group's key, so another key is a mismatch.
	assert!(matches!(
		untimed.write_frame(Frame::new(Timestamp::unscaled(1), Bytes::from_static(b"x"))),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert!(matches!(
		timed.create_frame(frame::Info {
			size: 1,
			timestamp: Timestamp::unscaled(0)
		}),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
}

/// A keyed group's timed frame 0 sits at its key on every write path, or lite-07 could not carry
/// it; later frames only never decrease.
#[test]
fn a_timed_frame_0_off_its_key_is_refused() {
	let at = |ms| Timestamp::from_millis(ms).unwrap();
	let mut group = Info { start: 100 }.produce().keyed();
	assert!(matches!(
		group.write_frame(Frame::new(at(101), Bytes::from_static(b"x"))),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	let mut frames = frame::Buffer::<1>::new();
	frames.push(Frame::new(at(99), Bytes::from_static(b"x"))).unwrap();
	assert!(matches!(
		group.write_frames(&mut frames),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert!(matches!(
		Info { start: 100 }.produce().keyed().create_frame(frame::Info {
			size: 1,
			timestamp: at(101)
		}),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert_eq!(group.frame_count(), 0);
	group
		.write_frame(Frame::new(at(100), Bytes::from_static(b"x")))
		.unwrap();
	group
		.write_frame(Frame::new(at(150), Bytes::from_static(b"y")))
		.unwrap();
	group.finish().unwrap();
}

#[test]
#[cfg(feature = "async")]
fn chunked_frame_reads_whole() {
	let producer = Info { start: 0 }.produce();
	let mut frame = producer
		.create_frame(frame::Info {
			size: 10,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	frame.write(Bytes::from_static(b"hello")).unwrap();
	frame.write(Bytes::from_static(b"world")).unwrap();
	let producer = frame.finish().unwrap();
	let producer = producer.finish().unwrap();

	// Frame data is held in a single per-frame buffer; a whole-frame read returns
	// the full contents in one slice.
	let mut consumer = producer.consume();
	let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.payload, Bytes::from_static(b"helloworld"));
}

#[test]
#[cfg(feature = "async")]
fn chunked_frame_streams_partial() {
	let producer = Info { start: 0 }.produce();
	let mut consumer = producer.consume();

	let mut frame = producer
		.create_frame(frame::Info {
			size: 6,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	frame.write(Bytes::from_static(b"foo")).unwrap();

	// A consumer can stream the in-flight tail before it's finished.
	let mut f = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
	let c1 = f.read_chunk().now_or_never().unwrap().unwrap();
	assert_eq!(c1, Some(Bytes::from_static(b"foo")));
	assert!(f.read_chunk().now_or_never().is_none());

	frame.write(Bytes::from_static(b"bar")).unwrap();
	let _producer = frame.finish().unwrap();

	let c2 = f.read_chunk().now_or_never().unwrap().unwrap();
	assert_eq!(c2, Some(Bytes::from_static(b"bar")));
	let c3 = f.read_chunk().now_or_never().unwrap().unwrap();
	assert_eq!(c3, None);
}

#[test]
#[cfg(feature = "async")]
fn group_finish_returns_none() {
	let producer = Info { start: 0 }.produce();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	let end = consumer.next_frame().now_or_never().unwrap().unwrap();
	assert!(end.is_none());
}

/// Draining the first parked group must not enter an unrelated group's lock.
/// Holding an unrelated group guard makes a backlog walk deadlock.
#[test]
fn draining_a_parked_group_does_not_lock_the_backlog() {
	let broadcast = super::super::broadcast::Producer::new(Default::default());
	let track = broadcast.create_track("parked", track::Info::timed()).unwrap();
	let mut subscriber = track.subscribe(track::Subscription::default().with_max(std::time::Duration::from_secs(3600)));
	let groups: Vec<_> = (0..3)
		.map(|key| {
			let mut group = track.create_empty(Info { start: key }).unwrap();
			group.write_frame(Frame::new(group.key_time(), b"f".as_ref())).unwrap();
			group.finish().unwrap()
		})
		.collect();
	subscriber.set_range(..0);
	let waiter = kio::Waiter::noop();
	assert!(subscriber.poll_recv_group(&waiter).is_pending());
	subscriber.set_range(..1);
	// Held on another thread, so the poll would block on it rather than nest it under this
	// thread's locks, which the lock-order checker reports.
	std::thread::scope(|scope| {
		// Dropped on a failed assert too, so the holder lets go and the scope can join it.
		let (release, release_rx) = std::sync::mpsc::channel::<()>();
		let (held_tx, held) = std::sync::mpsc::channel();
		let unrelated = &groups[2].handle.state;
		scope.spawn(move || {
			let _unrelated = unrelated.read();
			held_tx.send(()).unwrap();
			let _ = release_rx.recv();
		});
		held.recv().unwrap();
		let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("group zero is in range")
		};
		assert_eq!(group.start, 0);
		release.send(()).unwrap();
	});
}

#[test]
#[cfg(feature = "async")]
fn abort_propagates() {
	let producer = Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	producer
		.handle()
		.abort(crate::Error::Stream(crate::StreamError::Cancel))
		.unwrap();

	let result = consumer.next_frame().now_or_never().unwrap();
	assert!(matches!(result, Err(crate::Error::Stream(crate::StreamError::Cancel))));
}

#[test]
fn abort_unwanted_pairs_with_try_consume() {
	let producer = Info { start: 0 }.produce();

	let consumer = producer.handle.try_consume().expect("open");
	assert!(
		!producer
			.handle
			.abort_unwanted(crate::Error::Stream(crate::StreamError::Cancel)),
		"a reader declines the abort"
	);
	drop(consumer);

	assert!(
		producer
			.handle
			.abort_unwanted(crate::Error::Stream(crate::StreamError::Cancel))
	);
	assert!(
		producer.handle.try_consume().is_none(),
		"an aborted group mints no reader"
	);
}

#[test]
fn abort_clears_cached_frames() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"data")))
		.unwrap();

	// A stale consumer that never reads must not pin the cached frames.
	let _consumer = producer.consume();
	assert_eq!(producer.handle.state.read().frames().range(0, usize::MAX).count(), 1);

	producer
		.handle()
		.abort(crate::Error::Stream(crate::StreamError::Cancel))
		.unwrap();

	let state = producer.handle.state.read();
	assert!(state.is_empty(), "cached frames should be dropped on abort");
	assert_eq!(state.cache, 0);
}

/// A failed copy moves its frames to the readers that could resume it, so they outlive
/// the release only as long as one of those readers does; cache policy and an oversized
/// group keep nothing.
#[test]
fn an_abort_hands_the_head_to_its_resumers() {
	for (err, kept) in [
		(Error::Stream(StreamError::Cancel), true),
		(Error::Stream(StreamError::Evicted), false),
		(Error::Stream(StreamError::GroupTooLarge), false),
	] {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
		producer
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(producer.start),
				Bytes::from_static(b"a"),
			))
			.unwrap();
		producer
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(producer.start),
				Bytes::from_static(b"b"),
			))
			.unwrap();
		let handoff = producer.consume().handoff();
		assert_eq!(handoff.head().map(|head| head.entries.len()), Some(2), "read live");

		producer.handle().abort(err.clone()).unwrap();
		assert!(producer.handle.state.read().is_empty(), "{err}: released");
		assert_eq!(pool.used() > 0, kept, "{err}: billed only while held");
		let head = handoff.head();
		assert_eq!(head.is_some(), kept, "{err}");
		if let Some(head) = head {
			assert_eq!((head.extent.start, head.first_object, head.entries.len()), (0, true, 2));
			let held = Arc::downgrade(&head);
			drop((head, handoff));
			assert!(held.upgrade().is_none(), "freed with the last resumer");
			assert_eq!(pool.used(), 0, "unbilled with it");
		}
	}
}

/// A resuming reader that stops polling holds a failed copy's head no longer than an
/// idle group stays cached.
#[test]
fn a_held_head_expires_with_the_pool_window() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
	producer
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(producer.start),
			Bytes::from_static(b"a"),
		))
		.unwrap();
	let handoff = producer.consume().handoff();
	producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(producer);
	assert!(handoff.head().is_some());

	pool.step(std::time::Duration::from_secs(2));
	pool.sweep();
	assert!(handoff.head().is_none(), "the sweep drops a held head past the window");
	assert_eq!(pool.used(), 0);
}

/// A peer's reset carrying a policy code abandons the copy and lends its frames on, while
/// the same code decided here is this node's cache policy and frees them.
#[test]
fn only_a_local_policy_code_releases_the_copy() {
	for code in [StreamError::Old, StreamError::Evicted] {
		for received in [true, false] {
			let pool = cache::Pool::unbounded();
			let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
			let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
			producer
				.write_frame(Frame::new(
					crate::Timestamp::unscaled(producer.start),
					Bytes::from_static(b"a"),
				))
				.unwrap();
			let handoff = producer.consume().handoff();
			let err = Error::Stream(code.clone());
			match received {
				true => producer.handle().abort_received(err).unwrap(),
				false => producer.handle().abort(err).unwrap(),
			}
			assert_eq!(handoff.head().is_some(), received, "{code:?} received={received}");
		}
	}
}

/// A head lent to a copy for a group still to arrive is billed to that copy's pool like a
/// failed copy's held head, and reclaimed the same way: refused when the pool is full, and
/// dropped once idle past the window.
#[test]
fn a_lent_head_is_billed_and_expires_with_the_pool_window() {
	let source = cache::Track::new(
		cache::Pool::unbounded(),
		Default::default(),
		Default::default(),
		kio::Weak::new(),
	);
	let mut producer = Producer::new(Info::from(0u64), track::Info::default(), source);
	producer
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(producer.start),
			Bytes::from_static(b"a"),
		))
		.unwrap();
	let head = producer.consume().handoff().head().unwrap();

	let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let loan = Handoff::lent(head.clone(), &cache).expect("room for it");
	assert!(pool.used() > 0, "billed while lent");
	pool.step(std::time::Duration::from_secs(2));
	pool.sweep();
	assert!(loan.head().is_none(), "the sweep drops an idle loan");
	assert_eq!(pool.used(), 0);

	let full = cache::Pool::new(cache::Config::default().with_capacity(1));
	let cache = cache::Track::new(full, Default::default(), Default::default(), kio::Weak::new());
	assert!(Handoff::lent(head, &cache).is_none(), "a full pool lends nothing");
}

/// The registry the sweep expires held heads from grows with the heads held, not with
/// every group that failed, and gives back what a burst grew it to once they expire.
#[test]
fn the_held_registry_follows_the_heads_held() {
	const BURST: usize = 64;
	let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let fail = |key: u64| {
		let mut producer = Producer::new(Info::from(key), track::Info::default(), cache.clone());
		producer
			.write_frame(Frame::new(
				crate::Timestamp::unscaled(producer.start),
				Bytes::from_static(b"a"),
			))
			.unwrap();
		let handoff = producer.consume().handoff();
		producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		drop(producer);
		handoff
	};

	// Recovery adopts each head as soon as its group fails.
	for key in 0..BURST as u64 {
		drop(fail(key));
	}
	assert!(pool.held_capacity() < BURST, "adopted hand-offs pinned the registry");

	// Readers that stop polling hold every head until the window passes.
	let held: Vec<_> = (0..BURST as u64).map(fail).collect();
	assert!(pool.held_capacity() >= BURST);
	pool.step(std::time::Duration::from_secs(2));
	pool.sweep();
	assert!(held.iter().all(|handoff| handoff.head().is_none()));
	assert!(pool.held_capacity() < BURST, "the sweep kept a burst's allocation");
}

/// A failed copy's head is held only while the pool has room for it.
#[test]
fn a_full_pool_holds_no_head() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1));
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
	producer
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(producer.start),
			Bytes::from_static(b"a"),
		))
		.unwrap();
	let handoff = producer.consume().handoff();
	producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(producer);
	assert!(handoff.head().is_none());
	assert_eq!(pool.used(), 0);
}

/// The in-flight frame's unwritten remainder counts against the live tail, so an
/// adoption cannot take the group past it once the frame finishes streaming.
#[test]
fn an_open_frame_reserves_its_remainder_from_adoption() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
	let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
	tail.start_at(1).unwrap();
	let adopter = tail.handle();
	let _frame = tail
		.create_frame(frame::Info {
			size: MAX_CACHE_BYTES - 1,
			timestamp: Timestamp::unscaled(0),
		})
		.unwrap();
	let head = whole(vec![Entry::plain(
		Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"ab")).into(),
		0,
	)]);
	adopter.adopt_head(&head);
	assert_eq!(
		adopter.state.read().offset,
		1,
		"the head does not fit beside the open frame"
	);
}

/// A copy's extent names exactly the head it would lend, live or once it failed, and a
/// successor adopts that head exactly when it says it takes one of that extent.
#[test]
fn an_extent_answers_for_its_head() {
	const HELD: std::ops::Range<usize> = 2..5;
	for failed in [false, true] {
		for offset in 0..8 {
			let track = || {
				let pool = cache::Pool::unbounded();
				cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new())
			};
			let mut source = Producer::new(Info::from(0u64), track::Info::default(), track());
			source.start_at(HELD.start as u64).unwrap();
			let handoff = source.consume().handoff();
			assert_eq!(handoff.extent(), None, "it holds nothing yet");
			for _ in HELD {
				source
					.write_frame(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"ab")))
					.unwrap();
			}
			if failed {
				source.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
			}
			let extent = handoff.extent().unwrap();
			let head = handoff.head().unwrap();
			assert_eq!(extent, head.extent);
			assert_eq!((extent.start..extent.end, head.entries.len()), (HELD, HELD.len()));
			assert_eq!(extent.bytes, (HELD.len() * (2 + size_of::<Entry>())) as u64);

			let mut successor = Producer::new(Info::from(0u64), track::Info::default(), track());
			successor.start_at(offset as u64).unwrap();
			let adopter = successor.handle();
			let adopts = adopter.adopts(&extent);
			assert_eq!(adopts, HELD.start < offset && offset <= HELD.end, "from frame {offset}");
			adopter.adopt_head(&head);
			assert_eq!(adopter.state.read().offset < offset, adopts, "from frame {offset}");
			assert!(!adopter.adopts(&extent), "one adoption is enough");
		}
	}
}

/// A head that does not fit beside the live tail is refused by its extent from then on, so no
/// later poll builds it again; one starting above it still may.
#[test]
fn a_head_too_large_is_refused_unread_after_once() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
	let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
	tail.start_at(2).unwrap();
	let adopter = tail.handle();
	let _frame = tail
		.create_frame(frame::Info {
			size: MAX_CACHE_BYTES - 1,
			timestamp: Timestamp::unscaled(0),
		})
		.unwrap();
	let entry = Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"ab")).into(), 0);
	let head = whole(vec![entry; 2]);
	assert!(adopter.adopts(&head.extent));
	adopter.adopt_head(&head);
	assert_eq!(adopter.state.read().offset, 2, "it does not fit");
	assert!(!adopter.adopts(&head.extent));
	assert!(adopter.adopts(&Extent {
		start: 1,
		..head.extent
	}));
}

/// A head's slots count against the live tail, so a head of empty frames that would
/// take the group's slots past it is not adopted.
#[test]
#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
fn an_adopted_head_counts_its_slots() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
	let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
	let count = MAX_CACHE_BYTES as usize / size_of::<Entry>() + 1;
	tail.start_at(count as u64).unwrap();
	let adopter = tail.handle();
	let entry = Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::new()).into(), 0);
	let head = whole(vec![entry; count]);
	adopter.adopt_head(&head);
	assert_eq!(adopter.state.read().offset, count, "the head's slots do not fit");
}

/// An adopted head leads the fields and the wire header, whether the header was set
/// before the adoption or arrives after it.
#[test]
#[cfg(feature = "async")]
fn an_adopted_head_keeps_fields_and_the_wire_aligned() {
	let fields = |id| {
		Some(Arc::new(super::super::object::Fields {
			id,
			properties: Default::default(),
		}))
	};
	let head = whole(vec![
		Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"a")).into(), 0),
		Entry {
			owner: kio::Mutex::new(None),
			frame: Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"b")).into(),
			fields: fields(1),
			inflated: 0,
			end: 0,
		},
	]);
	let wire = Wire {
		sparse: false,
		first_object: false,
		first_id: 2,
		extensions: true,
		has_end: true,
		hole: None,
		last: None,
	};
	for wired_first in [true, false] {
		let pool = cache::Pool::unbounded();
		let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
		tail.start_at(2).unwrap();
		if wired_first {
			tail.set_wire(wire.clone()).unwrap();
		}
		let mut reader = tail.consume().with_range(2..);
		let before = pool.used();
		tail.handle.adopt_head(&head);
		assert!(pool.used() >= before + 2, "the adopted frames are charged");
		if !wired_first {
			tail.set_wire(wire.clone()).unwrap();
		}
		let written = tail.handle.state.read().wire().cloned().unwrap();
		assert_eq!(
			(written.first_object, written.first_id, written.last),
			(true, 0, Some(1))
		);
		tail.mark_gap(2, None).unwrap();
		assert!(
			tail.handle.state.read().wire().unwrap().fetchable(),
			"no gap below the stream"
		);
		tail.write_frame(Frame::new(
			crate::Timestamp::unscaled(tail.start),
			Bytes::from_static(b"c"),
		))
		.unwrap();
		let tail = tail.finish().unwrap();

		let waiter = kio::Waiter::noop();
		let mut whole = tail.consume();
		let mut read = Vec::new();
		while let Poll::Ready(Ok(Some(object))) = whole.poll_read_object(&waiter) {
			read.push((
				object.frame.payload.contiguous(0),
				object.fields.map(|fields| fields.id),
			));
		}
		assert_eq!(
			read,
			[
				(Bytes::from_static(b"a"), None),
				(Bytes::from_static(b"b"), Some(1)),
				(Bytes::from_static(b"c"), None)
			]
		);
		let next = reader.read_frame().now_or_never().unwrap().unwrap();
		assert_eq!(
			next.map(|frame| frame.payload),
			Some(Bytes::from_static(b"c")),
			"a reader keeps its place"
		);
	}
}

/// A head adopted into a copy that already holds its terminal object, and no frame,
/// leaves the head's last object as the newest data object, not the terminal one.
#[test]
#[cfg(feature = "async")]
fn an_adopted_head_below_a_terminal_object_is_the_last_data() {
	let head = whole(vec![
		Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"a")).into(), 0),
		Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::from_static(b"b")).into(), 0),
	]);
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
	let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
	tail.start_at(2).unwrap();
	tail.set_wire(Wire {
		sparse: false,
		first_object: false,
		first_id: 2,
		extensions: false,
		has_end: true,
		hole: None,
		last: None,
	})
	.unwrap();
	tail.set_end_object(super::super::object::Fields {
		id: 2,
		properties: Default::default(),
	})
	.unwrap();
	assert_eq!(tail.handle.last_data_object(), None, "no data object yet");
	tail.handle.adopt_head(&head);
	assert_eq!(tail.handle.state.read().offset, 0, "the head is adopted");
	assert_eq!(tail.handle.last_data_object(), Some(1));
}

#[test]
#[cfg(feature = "async")]
fn drop_unfinished_clears_cached_frames() {
	let mut writer = Info { start: 0 }.produce();
	let producer = writer.handle();
	writer
		.write_frame(Frame::new(writer.key_time(), Bytes::from_static(b"data")))
		.unwrap();

	// A stale consumer keeps the channel (and thus the cache) alive.
	let mut consumer = producer.consume();
	assert_eq!(producer.state.read().frames().range(0, usize::MAX).count(), 1);

	// Drop every producer without finishing: the cache is released.
	drop(writer);
	drop(producer);

	let result = consumer.next_frame().now_or_never().unwrap();
	assert!(matches!(result, Err(crate::Error::Stream(crate::StreamError::Cancel))));
}

#[test]
#[cfg(feature = "async")]
fn drop_finished_keeps_cached_frames() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"data")))
		.unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	drop(producer);

	// A cleanly finished group keeps its cache so the consumer can still drain.
	let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.payload, Bytes::from_static(b"data"));
}

#[test]
#[cfg(feature = "async")]
fn pending_then_ready() {
	let mut producer = Info { start: 0 }.produce();
	let mut consumer = producer.consume();

	// Consumer blocks because no frames yet.
	assert!(consumer.next_frame().now_or_never().is_none());

	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"data")))
		.unwrap();
	producer.finish().unwrap();

	let frame = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(frame.size, 4);
}

/// `count` frames of 1 MiB, each naming its index and incompressible.
#[cfg(feature = "async")]
fn mebibytes(count: usize) -> Vec<Bytes> {
	let mut seed = 0x9e37_79b9_7f4a_7c15u64;
	(0..count)
		.map(|index| {
			let mut frame = Vec::with_capacity(1 << 20);
			frame.extend_from_slice(&(index as u64).to_le_bytes());
			while frame.len() < 1 << 20 {
				seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
				frame.extend_from_slice(&seed.to_le_bytes());
			}
			Bytes::from(frame)
		})
		.collect()
}

/// A group grows past its live tail by shedding whole frames from its front: a reader
/// that keeps up reads every frame, a late one gets `Evicted`, and nothing aborts.
#[test]
#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
#[cfg(feature = "async")]
fn a_long_group_sheds_its_front() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut producer = Producer::new(Info::from(0u64), track::Info::default(), cache);
	let mut live = producer.consume();
	let mut late = producer.consume();
	let mut finished = producer.consume();

	let frames = mebibytes(48);
	for (index, frame) in frames.iter().enumerate() {
		producer
			.write_frame(Frame::new(crate::Timestamp::unscaled(producer.start), frame.clone()))
			.unwrap();
		let read = live.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(read.payload, *frame, "frame {index}");
		assert!(pool.used() <= MAX_CACHE_BYTES + (1 << 20), "{} bytes held", pool.used());
	}
	{
		let state = producer.handle.state.read();
		assert!(state.outcome.error().is_none());
		assert_eq!(state.offset, 0);
		assert!((48 - 32..48 - 30).contains(&state.held()), "held from {}", state.held());
	}
	assert!(matches!(
		late.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert!(matches!(
		late.next_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert!(matches!(
		finished.finished().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));

	producer.finish().unwrap();
	assert!(live.read_frame().now_or_never().unwrap().unwrap().is_none());
}

/// A live-tail cap that takes thousands of writes to fill rather than the hundreds of thousands
/// [`MAX_CACHE_BYTES`] does, yet holds many segments of slots.
const SMALL_TAIL: u64 = 256 * 1024;

/// A group that sheds past [`SMALL_TAIL`]. [`a_long_group_sheds_its_front`] covers the real cap.
fn small_tailed() -> Producer {
	let producer = Info { start: 0 }.produce();
	producer.handle.state.write().ok().unwrap().small_tail = Some(SMALL_TAIL);
	producer
}

/// Empty frames still cost their slot, so a group of them sheds its front too.
#[test]
#[cfg_attr(miri, ignore = "each write takes Miri ~30 ms, so thousands run past its SLOW mark")]
fn empty_frames_shed_by_their_slots() {
	let mut producer = small_tailed();
	let slot = size_of::<Entry>();
	let count = 2 * SMALL_TAIL as usize / slot;
	for _ in 0..count {
		producer.write_frame(Frame::new(Timestamp::ZERO, Bytes::new())).unwrap();
	}
	let state = producer.handle.state.read();
	assert!(state.held() > 0, "the front was shed");
	assert!(state.slots() <= SMALL_TAIL, "{} bytes of slots", state.slots());
	assert!(state.outcome.error().is_none());
}

/// A trim sheds only as many frames as it needs, crediting each the heap its eviction
/// really frees: it holds the tail within one eviction's worth of the cap, and never past
/// it, even as the log reserves its next segment.
#[test]
#[cfg_attr(miri, ignore = "each write takes Miri ~30 ms, so thousands run past its SLOW mark")]
fn frames_shed_only_what_a_growing_log_needs() {
	let payload = 512 - size_of::<Entry>();
	let count = 2 * SMALL_TAIL as usize / (payload + size_of::<Entry>());
	let mut producer = small_tailed();
	// The most one shed frame frees: a whole segment, with the frame's payload.
	let step = SEGMENT_HEAP + payload as u64 + 1;
	let payload = Bytes::from(vec![0; payload]);
	for _ in 0..count {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, payload.clone()))
			.unwrap();
		let state = producer.handle.state.read();
		if state.held() == 0 {
			continue;
		}
		let held = state.tail() + state.slots();
		assert!(held <= SMALL_TAIL, "{held} bytes held past the cap");
		assert!(
			held + step > SMALL_TAIL,
			"{held} bytes held: shed more than the cap needed"
		);
	}
	assert!(producer.handle.state.read().held() > 0, "the front was shed");
}

/// Batches of empty frames count their new slots too, so they shed the front as
/// single writes do.
#[test]
#[cfg_attr(miri, ignore = "each write takes Miri ~30 ms, so thousands run past its SLOW mark")]
fn empty_frame_batches_shed_by_their_slots() {
	let mut producer = small_tailed();
	let count = 2 * SMALL_TAIL as usize / size_of::<Entry>();
	for _ in 0..count / 64 {
		let mut batch = frame::Buffer::<64>::new();
		for _ in 0..64 {
			batch.push(Frame::new(Timestamp::ZERO, Bytes::new())).unwrap();
		}
		producer.write_frames(&mut batch).unwrap();
	}
	let state = producer.handle.state.read();
	assert!(state.held() > 0, "the front was shed");
	assert!(state.slots() <= SMALL_TAIL, "{} bytes of slots", state.slots());
	assert!(state.outcome.error().is_none());
}

/// A frame count past the old 8192-frame cap is held whole while it fits the tail.
#[test]
#[cfg_attr(miri, ignore = "each write takes Miri ~30 ms, so 10,000 run past its SLOW mark")]
fn a_group_has_no_frame_cap() {
	let mut producer = Info { start: 0 }.produce();
	for _ in 0..10_000 {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"x")))
			.unwrap();
	}
	let producer = producer.finish().unwrap();

	let state = producer.handle.state.read();
	assert_eq!(state.offset, 0);
	assert_eq!(state.frames().range(0, usize::MAX).count(), 10_000);
	assert!(state.outcome.error().is_none());
}

/// Pool debt sheds a group's front, keeping an open group's newest frame for the
/// reader about to take it.
#[test]
fn debt_sheds_the_front_but_not_the_newest_frame() {
	let mut producer = Info { start: 0 }.produce();
	// Small frames keep Miri's per-byte cost down; shedding is per frame, not per byte.
	for index in 0..4u8 {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![index; 1024])))
			.unwrap();
	}
	let freed = producer.handle.shed(u64::MAX, u64::MAX);
	assert!(freed >= 3 * 1024, "freed {freed}");
	assert_eq!(producer.handle.state.read().held(), 3);

	let producer = producer.finish().unwrap();
	producer.handle.shed(u64::MAX, u64::MAX);
	assert!(producer.handle.state.read().is_empty());
	assert_eq!(producer.handle.state.read().cache, 0);
}

/// A finished copy holds its frames whole only while none was shed: a shed front leaves a
/// gap a read meets as evicted, though what it still holds past the gap stays whole.
#[test]
fn a_shed_front_no_longer_holds_the_group_whole() {
	let mut producer = Info { start: 0 }.produce();
	for index in 0..4u8 {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![index; 1024])))
			.unwrap();
	}
	let producer = producer.finish().unwrap();
	assert!(producer.handle.finished_holding(Bounds::default()));

	producer.handle.shed(2 * 1024, u64::MAX);
	let held = producer.handle.state.read().held();
	assert!(held > 0, "nothing shed");
	assert!(!producer.handle.finished_holding(Bounds::default()));
	assert!(producer.handle.finished_holding(Bounds {
		start: held as u64,
		end: None
	}));
}

#[test]
#[cfg(feature = "async")]
fn clone_consumer_independent() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();

	let mut c1 = producer.consume();
	// Read one frame from c1
	let _ = c1.next_frame().now_or_never().unwrap().unwrap().unwrap();

	// Clone c1, inheriting its index (past first frame).
	let mut c2 = c1.clone();

	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
		.unwrap();
	producer.finish().unwrap();

	// c2 should get the second frame (inherited index)
	let f = c2.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(f.size, 1); // "b"

	let end = c2.next_frame().now_or_never().unwrap().unwrap();
	assert!(end.is_none());
}

#[cfg(feature = "async")]
fn prefetched_consumer(pool: &cache::Pool, max_age: std::time::Duration) -> (Finished, Consumer) {
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let track = track::Info::timed().with_max_age(max_age);
	let mut producer = Producer::new(Info { start: 0 }, track, cache);
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
		.unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	(producer, consumer)
}

#[test]
#[cfg(feature = "async")]
fn keep_alive_restarts_expiry_within_one_sampled_tick() {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(std::time::Duration::from_secs(1)));
	let (producer, consumer) = prefetched_consumer(&pool, std::time::Duration::MAX);
	consumer.keep_alive();
	let stamp = producer.handle.cache_accessed();
	assert_eq!(producer.handle.cache_accessed_tick(Some(pool.now())), Some(pool.now()));
	consumer.keep_alive();
	assert_eq!(
		producer.handle.cache_accessed(),
		stamp,
		"same-tick reads do not inflate eviction rank"
	);
	assert_eq!(
		producer.handle.cache_accessed_tick(None),
		None,
		"every frame resets the idle clock"
	);
}

#[test]
#[cfg(feature = "async")]
fn keep_alive_keeps_the_counted_access_mean_balanced() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1_000_000));
	let (producer, consumer) = prefetched_consumer(&pool, std::time::Duration::MAX);
	producer.handle.cache_demote();
	consumer.keep_alive();
	assert_eq!(pool.average(), Some(producer.handle.cache_accessed()));
	let before = producer.handle.cache_accessed();
	pool.step(std::time::Duration::from_millis(100));
	consumer.keep_alive();
	assert!(producer.handle.cache_accessed() > before);
	assert_eq!(pool.average(), Some(producer.handle.cache_accessed()));
	producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(producer);
	assert_eq!(
		pool.average(),
		None,
		"removal subtracts the same sample that was inserted"
	);
}

/// A frame sent from a batch records its access while the group's lock is taken.
#[test]
#[cfg(feature = "async")]
fn keep_alive_and_prefetched_reads_take_no_group_lock() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1_000_000));
	let (producer, mut consumer) = prefetched_consumer(&pool, std::time::Duration::MAX);
	let before = producer.handle.cache_accessed();
	pool.step(std::time::Duration::from_millis(100));

	// Taking the lock below would deadlock.
	let locked = producer.handle.state.read();
	consumer.keep_alive();
	let kept = producer.handle.cache_accessed();
	assert!(kept > before);
	pool.step(std::time::Duration::from_millis(100));
	consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert!(producer.handle.cache_accessed() > kept);
	drop(locked);
}

#[test]
#[cfg(feature = "async")]
fn prefetch_refresh_honors_pool_expiry() {
	let config = cache::Config::default().with_expiry(std::time::Duration::from_secs(1));
	let pool = cache::Pool::new(config);
	let (producer, mut consumer) = prefetched_consumer(&pool, std::time::Duration::MAX);
	let before = producer.handle.cache_accessed();

	pool.step(std::time::Duration::from_millis(600));
	consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();

	assert!(producer.handle.cache_accessed() > before, "the pool cadence is used");
}

#[test]
#[cfg(feature = "async")]
fn prefetch_refresh_honors_track_max_age() {
	let config = cache::Config::default().with_expiry(std::time::Duration::from_secs(30));
	let pool = cache::Pool::new(config);
	let (producer, mut consumer) = prefetched_consumer(&pool, std::time::Duration::from_secs(1));
	let before = producer.handle.cache_accessed();

	pool.step(std::time::Duration::from_millis(600));
	consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();

	assert!(
		producer.handle.cache_accessed() > before,
		"the track cadence remains in force"
	);
}

/// Reading more than one prefetch batch drains every frame in order across the
/// batch boundary (the refill starts exactly where the previous batch ended).
#[test]
#[cfg(feature = "async")]
fn read_frame_crosses_prefetch_batches() {
	let n = Prefetch::CAP * 3 + 5;
	let mut producer = Info { start: 0 }.produce();
	for i in 0..n {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i as u8; 4])))
			.unwrap();
	}
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	for i in 0..n {
		let frame = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload, Bytes::from(vec![i as u8; 4]));
	}
	assert!(consumer.read_frame().now_or_never().unwrap().unwrap().is_none());
}

/// A group places a time once it holds a frame past it or finishes, never by aborting: an
/// aborted copy may have lost the End its group was sent with.
#[test]
fn a_group_places_a_time_only_once_it_passes_it_or_finishes() {
	let frame = |producer: &mut Producer, millis| {
		producer
			.write_frame(Frame::new(
				Timestamp::from_millis(millis).unwrap(),
				Bytes::from_static(b"x"),
			))
			.unwrap();
	};
	let mut open = Info { start: 1000 }.produce();
	assert_eq!(open.handle().unplaced_from(), Some(0), "no frame");
	frame(&mut open, 1000);
	assert_eq!(open.handle().unplaced_from(), Some(1000));
	frame(&mut open, 1800);
	assert_eq!(open.handle().unplaced_from(), Some(1800), "places 1700, not 1800");

	let mut aborted = Info { start: 1000 }.produce();
	frame(&mut aborted, 1000);
	let handle = aborted.handle();
	aborted.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(aborted);
	assert_eq!(handle.unplaced_from(), Some(1000), "aborted");

	let mut finished = Info { start: 1000 }.produce();
	frame(&mut finished, 1000);
	let handle = finished.handle();
	drop(finished.finish().unwrap());
	assert_eq!(handle.unplaced_from(), None, "finished");
}

/// `finished` answers for the cursor: a reader that drained every frame gets the clean end,
/// and where the group ends, even after the abort that releases a finished group's frames
/// (the cache's expiry or byte target), and one that stopped short gets that abort. The
/// producer's total stays available on `frame_count`.
#[test]
#[cfg(feature = "async")]
fn finished_answers_for_the_cursor() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
		.unwrap();
	let producer = producer.finish_at(1).unwrap();

	let mut drained = producer.consume();
	let mut behind = producer.consume();
	let mut unread = producer.consume();
	for _ in 0..2 {
		drained.read_frame().now_or_never().unwrap().unwrap().unwrap();
	}
	behind.read_frame().now_or_never().unwrap().unwrap().unwrap();

	producer.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	drop(producer);

	assert!(drained.read_frame().now_or_never().unwrap().unwrap().is_none());
	assert!(drained.next_frame().now_or_never().unwrap().unwrap().is_none());
	assert_eq!(drained.end(), Some(1));
	assert_eq!(drained.finished().now_or_never().unwrap().unwrap(), 2);
	// Its bytes are gone before this one read them: a truncated stream, not a clean end.
	assert!(matches!(
		unread.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Old))
	));
	assert!(matches!(
		behind.finished().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Old))
	));
	assert_eq!(behind.frame_count(), 2);
}

/// Frames a cursor already prefetched are its own, so shedding them from the group
/// does not make `finished` report the cursor evicted.
#[test]
#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
#[cfg(feature = "async")]
fn finished_counts_prefetched_frames_as_read() {
	let mut producer = Info { start: 0 }.produce();
	let frames = mebibytes(36);
	for frame in &frames[..8] {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, frame.clone()))
			.unwrap();
	}
	let mut consumer = producer.consume();
	consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	for frame in &frames[8..] {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, frame.clone()))
			.unwrap();
	}
	let held = producer.handle.state.read().held();
	assert!((2..=8).contains(&held), "shed into the prefetch: {held}");
	assert!(consumer.finished().now_or_never().is_none(), "still pending");
	for frame in &frames[1..8] {
		let read = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(&read.payload, frame);
	}
}

/// `next_frame` drains frames a prior `read_frame` prefetched, preserving order.
#[test]
#[cfg(feature = "async")]
fn interleave_read_and_next_frame() {
	let mut producer = Info { start: 0 }.produce();
	for i in 0..5u8 {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i; 1])))
			.unwrap();
	}
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	// The first whole-frame read prefetches all five frames into the batch.
	let f0 = consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(f0.payload, Bytes::from(vec![0u8; 1]));

	// next_frame must continue from the batch, not skip ahead or repeat.
	for i in 1..5u8 {
		let mut f = consumer.next_frame().now_or_never().unwrap().unwrap().unwrap();
		let data = f.read_all().now_or_never().unwrap().unwrap();
		assert_eq!(data, Bytes::from(vec![i; 1]));
	}
	assert!(consumer.next_frame().now_or_never().unwrap().unwrap().is_none());
}

/// A `read_frame` whose index sits past the buffered frames (cleared by an abort)
/// must surface the error, not panic on an out-of-range `range(local..)`.
#[test]
#[cfg(feature = "async")]
fn read_frame_past_cleared_frames_does_not_panic() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"b")))
		.unwrap();

	let mut consumer = producer.consume();
	consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();
	consumer.read_frame().now_or_never().unwrap().unwrap().unwrap();

	// Abort clears the cached frames but leaves the consumer's index (2) past them, so the
	// refill's `local` (2) exceeds `frames.len()` (0).
	producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(producer);

	let result = consumer.read_frame().now_or_never().unwrap();
	assert!(
		matches!(result, Err(Error::Stream(StreamError::Cancel))),
		"expected Cancel, got {result:?}"
	);
}

/// A parked chunk reader is woken by each chunk write. kio only notifies when
/// a write guard was mutably accessed, so `frame_notify` must mark the guard
/// modified; a guard dropped untouched wakes nobody and the reader would
/// stall until the frame completed.
#[kio::test]
#[cfg(feature = "async")]
async fn chunk_write_wakes_parked_reader() {
	let producer = Info { start: 0 }.produce();
	let mut consumer = producer.consume();
	let mut frame = producer
		.create_frame(frame::Info {
			size: 6,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	let mut f = consumer.next_frame().await.unwrap().unwrap();
	let handle = kio::clock::sim::spawn(async move { f.read_chunk().await });
	// Let the reader park on the empty partial before the chunk lands.
	kio::clock::sleep(std::time::Duration::from_millis(50)).await;
	frame.write(Bytes::from_static(b"foo")).unwrap();
	let chunk = kio::clock::timeout(std::time::Duration::from_secs(2), handle)
		.await
		.expect("parked chunk reader was never woken by the chunk write")
		.unwrap()
		.unwrap();
	assert_eq!(chunk, Some(Bytes::from_static(b"foo")));
}

/// Each frame is stamped when its last byte lands, whichever way it is written, and
/// readers see that stamp however late they read.
#[kio::test]
#[cfg(feature = "async")]
async fn frames_carry_when_they_landed() {
	use std::time::Duration;

	let start = kio::clock::now();
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();

	kio::clock::sleep(Duration::from_millis(10)).await;
	let mut chunked = producer
		.create_frame(frame::Info {
			size: 2,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	chunked.write(Bytes::from_static(b"b")).unwrap();
	kio::clock::sleep(Duration::from_millis(10)).await;
	chunked.write(Bytes::from_static(b"c")).unwrap();
	producer = chunked.finish().unwrap();

	kio::clock::sleep(Duration::from_millis(10)).await;
	let mut batch = frame::Buffer::<2>::new();
	batch
		.push(Frame::new(Timestamp::ZERO, Bytes::from_static(b"d")))
		.unwrap();
	kio::clock::sleep(Duration::from_millis(10)).await;
	batch
		.push(Frame::new(Timestamp::ZERO, Bytes::from_static(b"e")))
		.unwrap();
	producer.write_frames(&mut batch).unwrap();
	let producer = producer.finish().unwrap();

	kio::clock::sleep(Duration::from_secs(1)).await;
	let mut consumer = producer.consume();
	let mut created = Vec::new();
	while let Some(frame) = consumer.read_frame().await.unwrap() {
		created.push(frame.created.duration_since(start).as_millis());
	}
	assert_eq!(created, [0, 20, 40, 40], "stamped on completion, a batch at its write");
}

/// A group is stamped when it is created here, and a reader pulling it late from its track
/// still sees that stamp.
#[kio::test]
#[cfg(feature = "async")]
async fn groups_carry_when_they_landed() {
	let start = kio::clock::now();
	let alone = Info { start: 0 }.produce();
	let track = crate::broadcast::Info::new()
		.produce()
		.create_track("test", None)
		.unwrap();
	let mut subscriber = track.subscribe(None);
	let live = track.create_empty(Info { start: 0 }).unwrap();

	kio::clock::sleep(std::time::Duration::from_secs(1)).await;
	assert_eq!(alone.consume().created(), start);
	let group = subscriber.recv_group().await.unwrap().expect("the live group");
	assert_eq!(group.created(), start);
	assert_eq!(group.clone().created(), start, "a clone keeps it");

	alone.finish().unwrap();
	live.finish().unwrap();
}

/// A frame whose timestamp is at a different scale is converted to the group's
/// scale by `create_frame`.
#[test]
fn create_frame_converts_mismatched_scale() {
	use crate::{Timescale, Timestamp};

	let producer = Producer::new(
		Info { start: 0 },
		track::Info::default().with_timescale(Timescale::MICRO),
		Default::default(),
	);
	let frame = frame::Info {
		size: 3,
		timestamp: Timestamp::from_millis(1).unwrap(), // 1ms -> 1000µs
	};
	let writer = producer.create_frame(frame).unwrap();
	assert_eq!(writer.timestamp.scale(), Some(Timescale::MICRO));
	assert_eq!(writer.timestamp.value(), 1000);
}

/// A group can start partway in, so a route can serve the tail of a group whose
/// head came from somewhere else.
#[test]
#[cfg(feature = "async")]
fn start_at_starts_the_group_later() {
	let mut producer = Info { start: 0 }.produce();
	producer.start_at(3).unwrap();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"d")))
		.unwrap();
	let producer = producer.finish().unwrap();

	// The frame landed at index 3, so the group's length counts the missing head.
	assert_eq!(producer.frame_count(), 4);

	let mut consumer = producer.consume();
	assert_eq!(consumer.frame_count(), 4);

	// A reader positioned at the start is missing the head, and `finished` answers
	// for that cursor.
	assert!(matches!(
		consumer.finished().now_or_never().unwrap(),
		Err(Error::Lagged)
	));
	assert!(matches!(
		consumer.read_frame().now_or_never().unwrap(),
		Err(Error::Lagged)
	));
}

/// Seeking to the group's first available frame is how a front's pump picks up
/// the tail; a lower index clamps up rather than failing.
#[test]
#[cfg(feature = "async")]
fn start_at_clamps_up_to_the_first_frame() {
	let mut producer = Info { start: 0 }.produce();
	producer.start_at(3).unwrap();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"d")))
		.unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume().with_range(1..);
	assert_eq!(consumer.index(), 3, "clamped up to the first frame that exists");
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
		Bytes::from_static(b"d")
	);
}

/// `end_at` ends the read cleanly at the cap, and raising it re-offers the frames
/// still cached behind it.
#[test]
#[cfg(feature = "async")]
fn end_at_caps_and_reopens() {
	let mut producer = Info { start: 0 }.produce();
	for i in 0..4u8 {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i])))
			.unwrap();
	}
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	consumer = consumer.with_range(..2);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		0
	);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		1
	);
	assert!(
		consumer.read_frame().now_or_never().unwrap().unwrap().is_none(),
		"capped reads end cleanly"
	);

	consumer = consumer.with_range(..);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		2
	);
}

#[test]
#[cfg(feature = "async")]
fn frame_ranges_preserve_progress_and_make_inclusion_explicit() {
	let mut producer = Info { start: 0 }.produce();
	for i in 0..4u8 {
		producer
			.write_frame(Frame::new(Timestamp::ZERO, Bytes::from(vec![i])))
			.unwrap();
	}
	let producer = producer.finish().unwrap();
	let mut consumer = producer.consume();
	consumer = consumer.with_range(1..=1);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		1
	);
	assert!(consumer.read_frame().now_or_never().unwrap().unwrap().is_none());
	consumer = consumer.with_range(..3);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		2
	);
	assert!(consumer.read_frame().now_or_never().unwrap().unwrap().is_none());
	consumer = consumer.with_range(0..=3);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload[0],
		3
	);
}

/// An exclusive cap at 0 is the empty range: no frame is delivered, and raising
/// it re-offers the held frames.
#[test]
#[cfg(feature = "async")]
fn end_at_zero_is_empty() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"x")))
		.unwrap();
	let producer = producer.finish().unwrap();

	let mut consumer = producer.consume();
	consumer = consumer.with_range(..0);
	assert!(
		consumer.read_frame().now_or_never().unwrap().unwrap().is_none(),
		"empty cap delivers nothing"
	);

	consumer = consumer.with_range(..1);
	assert_eq!(
		consumer.read_frame().now_or_never().unwrap().unwrap().unwrap().payload,
		Bytes::from_static(b"x")
	);
}

/// Where the group begins is part of its shape, so it can't move once frames exist.
#[test]
fn start_at_rejected_after_a_frame() {
	let mut producer = Info { start: 0 }.produce();
	// Re-declaring before the first frame is fine; the shape isn't committed yet.
	producer.start_at(2).unwrap();
	producer.start_at(3).unwrap();
	assert!(
		matches!(producer.start_at(2), Err(Error::Closed)),
		"the start never moves back"
	);

	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	assert!(matches!(producer.start_at(4), Err(Error::Closed)));
	assert_eq!(producer.frame_count(), 4, "the frame landed at index 3");
}

/// The start must leave room for at least one frame index.
#[test]
fn start_at_rejects_the_largest_index() {
	let mut producer = Info { start: 0 }.produce();
	assert!(matches!(
		producer.start_at(usize::MAX as u64),
		Err(Error::BoundsExceeded(_))
	));
}

/// The per-frame size cap (the group byte budget) is enforced before allocating.
#[test]
fn create_frame_rejects_oversized() {
	let producer = Info { start: 0 }.produce();
	let result = producer.create_frame(frame::Info {
		size: MAX_CACHE_BYTES + 1,
		timestamp: Timestamp::ZERO,
	});
	assert!(matches!(result, Err(Error::Stream(StreamError::FrameTooLarge))));
}

fn sized(size: u64) -> frame::Info {
	frame::Info {
		size,
		timestamp: Timestamp::ZERO,
	}
}

/// A declared size costs the peer nothing, so the pool is charged as the bytes
/// arrive. Charging the declaration would let a peer evict the cache without
/// sending anything.
#[test]
fn frame_is_charged_as_written() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let producer = Producer::new(Info { start: 0 }, track::Info::timed(), cache);
	let before = pool.used();

	let observing = producer.handle();
	let mut frame = producer.create_frame(sized(MAX_CACHE_BYTES)).unwrap();
	assert_eq!(pool.used(), before, "the declared size was charged");

	frame.write_deferred(Bytes::from(vec![0u8; 100])).unwrap();
	assert_eq!(pool.used(), before, "charged before the write was published");
	frame.notify();
	assert_eq!(pool.used(), before + 100);
	assert_eq!(observing.state.read().cache, 100);
	// A reader skipping the group still misses the whole declared frame.
	assert_eq!(observing.state.read().content().bytes, MAX_CACHE_BYTES);

	// Aborting releases what was charged.
	frame.abort_with(Error::Stream(StreamError::Cancel));
	assert_eq!(observing.state.read().cache, 0);
	assert!(pool.used() <= before);
}

/// An open frame still reads its group: which one it is, how many frames it holds,
/// and whether anyone reads it. Finishing the frame hands the same writer back.
#[test]
#[cfg(feature = "async")]
fn an_open_frame_reads_its_group() {
	let mut producer = Info { start: 3 }.produce();
	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	let mut consumer = producer.consume();

	let mut frame = producer.create_frame(sized(1)).unwrap();
	let group = frame.group();
	assert_eq!(group.start, 3);
	assert_eq!(group.frame_count(), 2, "the open frame counts");
	assert!(group.demand().wanted());
	assert!(group.poll_closed(&kio::Waiter::noop()).is_pending());

	frame.write(Bytes::from_static(b"b")).unwrap();
	let producer = frame.finish().unwrap();
	producer.finish().unwrap();
	let mut read = || consumer.read_frame().now_or_never().unwrap().unwrap();
	assert_eq!(read().unwrap().payload, Bytes::from_static(b"a"));
	assert_eq!(read().unwrap().payload, Bytes::from_static(b"b"));
	assert!(read().is_none());
}

#[test]
fn refused_frame_aborts_with_its_error() {
	let producer = Info { start: 0 }.produce();
	let handle = producer.handle();
	assert!(matches!(
		producer.create_frame(sized(MAX_CACHE_BYTES + 1)),
		Err(Error::Stream(StreamError::FrameTooLarge))
	));
	assert!(matches!(
		handle.poll_closed(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::FrameTooLarge)))
	));
}

/// `closed` settles on a finish, and an abort after it only frees the cache: the
/// outcome stays clean, a drained reader ends cleanly, and nothing records a cut.
#[test]
fn abort_after_finish_keeps_the_clean_outcome() {
	let mut producer = Info { start: 0 }.produce();
	let handle = producer.handle();
	let demand = producer.demand();
	let mut consumer = producer.consume();
	let waiter = kio::Waiter::noop();
	assert!(producer.poll_closed(&waiter).is_pending());
	assert!(demand.poll_closed(&waiter).is_pending());

	producer
		.write_frame(Frame::new(Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	let producer = producer.finish().unwrap();
	assert!(matches!(handle.poll_closed(&waiter), Poll::Ready(Ok(()))));
	assert!(matches!(demand.poll_closed(&waiter), Poll::Ready(Ok(()))));
	assert!(
		handle.poll_aborted(&waiter).is_pending(),
		"a finish alone frees nothing"
	);
	assert!(matches!(consumer.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));

	producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(producer);
	assert!(matches!(handle.poll_closed(&waiter), Poll::Ready(Ok(()))));
	assert!(matches!(demand.poll_closed(&waiter), Poll::Ready(Ok(()))));
	assert!(matches!(
		handle.poll_aborted(&waiter),
		Poll::Ready(Error::Stream(StreamError::Cancel))
	));
	assert!(!handle.fate().failed());
	assert!(matches!(consumer.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
}

/// An abort before the finish is the outcome, on every observer.
#[test]
fn abort_before_finish_is_the_outcome() {
	let producer = Info { start: 0 }.produce();
	let handle = producer.handle();
	let demand = producer.demand();
	producer.handle().abort(Error::Timeout).unwrap();
	drop(producer);
	let waiter = kio::Waiter::noop();
	assert!(matches!(handle.poll_closed(&waiter), Poll::Ready(Err(Error::Timeout))));
	assert!(matches!(demand.poll_closed(&waiter), Poll::Ready(Err(Error::Timeout))));
}

/// Completing a frame charges whatever it wrote since the last notify.
#[test]
fn frame_commit_charges_the_tail() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let producer = Producer::new(Info { start: 0 }, track::Info::timed(), cache);
	let before = pool.used();

	let observing = producer.handle();
	let mut frame = producer.create_frame(sized(300)).unwrap();
	frame.write(Bytes::from(vec![0u8; 100])).unwrap();
	frame.write_deferred(Bytes::from(vec![0u8; 200])).unwrap();
	let _producer = frame.finish().unwrap();
	assert_eq!(pool.used(), before + 300);
	assert_eq!(observing.state.read().cache, 300);
}

/// Frames within their origin's budget allocate their declared size up front; past
/// it, a frame's buffer holds only what has arrived. A frame hands its share back
/// once it ends.
#[test]
fn frame_budget_bounds_upfront_allocation() {
	let budget = frame::Budget::new(1024);
	let pool = cache::Pool::unbounded();
	let group = |key| {
		let cache = cache::Track::new(pool.clone(), budget.clone(), Default::default(), kio::Weak::new());
		Producer::new(Info { start: key }, track::Info::timed(), cache)
	};
	let a = group(0);
	let b = group(1);

	let mut first = a.create_frame(sized(1024)).unwrap();
	first.write(Bytes::from_static(b"x")).unwrap();
	assert_eq!(first.allocated(), 1024, "a frame within budget is allocated up front");

	let mut second = b.create_frame(sized(MAX_CACHE_BYTES)).unwrap();
	second.write(Bytes::from(vec![0u8; 100])).unwrap();
	assert_eq!(
		second.allocated(),
		100,
		"a frame past budget allocated its declared size"
	);
	second.abort_with(Error::Stream(StreamError::Cancel));

	first.write(Bytes::from(vec![0u8; 1023])).unwrap();
	let a = first.finish().unwrap();
	a.finish().unwrap();

	let a = group(2);
	let mut third = a.create_frame(sized(1024)).unwrap();
	third.write(Bytes::from_static(b"x")).unwrap();
	assert_eq!(third.allocated(), 1024, "the finished frame did not return its share");
}

/// A frame past one segment reserves and allocates a segment rather than its declared
/// size, so a peer declaring the largest frame commits no more than a small one.
#[test]
fn a_large_frame_allocates_one_segment_ahead() {
	let budget = frame::Budget::new(2 * frame::SEGMENT);
	let pool = cache::Pool::unbounded();
	let group = |key| {
		let cache = cache::Track::new(pool.clone(), budget.clone(), Default::default(), kio::Weak::new());
		Producer::new(Info { start: key }, track::Info::timed(), cache)
	};

	let frames: Vec<_> = (0..2)
		.map(|key| {
			let mut frame = group(key).create_frame(sized(MAX_CACHE_BYTES)).unwrap();
			frame.write(Bytes::from_static(b"x")).unwrap();
			frame
		})
		.collect();
	for frame in &frames {
		assert_eq!(frame.allocated(), frame::SEGMENT, "reserved other than one segment");
	}
}

/// A prefetched batch mixing small and segmented frames hands each one out intact,
/// whether it is read whole, streamed, or read as stored for the wire.
#[test]
#[cfg(feature = "async")]
fn a_batch_mixes_segmented_frames() {
	let mut group = Info { start: 0 }.produce();
	let payloads: Vec<Bytes> = (0..Prefetch::CAP)
		.map(|i| match i % 2 {
			0 => Bytes::from(vec![i as u8; 3]),
			_ => Bytes::from(frame::pattern(i, 2 * frame::SEGMENT + 7)),
		})
		.collect();
	for payload in &payloads {
		let mut frame = group
			.create_frame(frame::Info {
				size: payload.len() as u64,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		// Written in pieces, so the large ones chain.
		for piece in payload.chunks(300_000) {
			frame.write(payload.slice_ref(piece)).unwrap();
		}
		group = frame.finish().unwrap();
	}
	let group = group.finish().unwrap();

	let mut whole = group.consume();
	for (i, payload) in payloads.iter().enumerate() {
		let frame = whole.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(&frame.payload, payload, "whole frame {i}");
	}

	// The first read prefetches the batch, so the streamed rest come out of it.
	let mut mixed = group.consume();
	mixed.read_frame().now_or_never().unwrap().unwrap().unwrap();
	for (i, payload) in payloads.iter().enumerate().skip(1) {
		let mut frame = mixed.next_frame().now_or_never().unwrap().unwrap().unwrap();
		let first = frame.read_chunk().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(
			first.len(),
			payload.len().min(frame::SEGMENT),
			"streamed frame {i} lost its segments"
		);
		let rest = frame.read_all().now_or_never().unwrap().unwrap();
		assert_eq!([first, rest].concat(), payload[..], "streamed frame {i}");
	}

	let mut objects = group.consume();
	let waiter = kio::Waiter::noop();
	for (i, payload) in payloads.iter().enumerate() {
		let Poll::Ready(Ok(Some(object))) = objects.poll_read_object(&waiter) else {
			panic!("frame {i} is ready");
		};
		let chained = matches!(object.frame.payload, Payload::Chain(_));
		assert_eq!(chained, payload.len() > frame::SEGMENT, "stored frame {i}");
		assert_eq!(object.frame.payload.contiguous(0), payload, "stored frame {i}");
	}
}

/// A repetitive frame DEFLATE shrinks, distinct per index.
fn verbose(index: usize) -> Bytes {
	Bytes::from(format!("{index}:{}", "moq".repeat(300)))
}

/// A scale-less frame of `size` bytes in group 0.
fn untimed(size: usize) -> frame::Info {
	frame::Info {
		size: size as u64,
		timestamp: Timestamp::unscaled(0),
	}
}

fn pooled(pool: &cache::Pool, info: track::Info) -> Producer {
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	Producer::new(Info::from(0u64), info, cache)
}

fn compressed_group(pool: &cache::Pool) -> Producer {
	pooled(
		pool,
		track::Info::default().with_compression(crate::track::Compression::Deflate),
	)
}

fn read_plain(consumer: &mut Consumer) -> Result<Option<Bytes>> {
	match consumer.poll_read_frame(&kio::Waiter::noop()) {
		Poll::Ready(res) => res.map(|frame| frame.map(|frame| frame.payload)),
		Poll::Pending => panic!("the frame is ready"),
	}
}

#[test]
fn a_deflate_header_opens_before_its_payload_slice() {
	let group = compressed_group(&cache::Pool::unbounded());
	let mut headers = group.consume();
	let mut raw = group.consume().compressed();
	let mut plain = group.consume();
	let mut open = group.create_frame(untimed(3)).unwrap();
	let waiter = kio::Waiter::noop();

	assert!(matches!(headers.poll_next_header(&waiter), Poll::Ready(Ok(Some(header))) if header.info.size == 3));
	assert!(raw.poll_next_frame(&waiter).is_pending());
	assert!(plain.poll_next_frame(&waiter).is_pending());
	open.write(Bytes::from_static(b"abc")).unwrap();
	open.finish().unwrap().finish().unwrap();
	assert!(matches!(raw.poll_next_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert_eq!(read_plain(&mut plain).unwrap(), Some(Bytes::from_static(b"abc")));
	assert!(matches!(headers.poll_next_header(&waiter), Poll::Ready(Ok(None))));
}

/// A peek answers with what the next whole read returns, taking, inflating, and buffering
/// nothing, and ends with the group.
#[test]
fn a_peek_sizes_the_next_frame_without_reading_it() {
	let waiter = kio::Waiter::noop();
	for compressed in [false, true] {
		let pool = cache::Pool::unbounded();
		let mut group = match compressed {
			true => compressed_group(&pool),
			false => pooled(&pool, track::Info::default()),
		};
		let mut reader = group.consume();
		assert!(reader.poll_peek_frame(&waiter).is_pending(), "nothing written");
		let mut open = group.create_frame(untimed(4096)).unwrap();
		open.write(Bytes::from_static(&[7; 4000])).unwrap();
		assert!(reader.poll_peek_frame(&waiter).is_pending(), "still arriving");
		open.write(Bytes::from_static(&[7; 96])).unwrap();
		group = open.finish().unwrap();
		for size in 1..=3usize {
			group
				.write_frame(Frame::new(Timestamp::unscaled(0), vec![8; size * 1000]))
				.unwrap();
		}

		let stored = pool.used();
		for size in [4096, 1000, 2000, 3000u64] {
			for _ in 0..2 {
				let peeked = reader.poll_peek_frame(&waiter);
				assert!(
					matches!(&peeked, Poll::Ready(Ok(Some(info))) if info.size == size),
					"compressed {compressed}: {peeked:?}"
				);
			}
			if size == 4096 {
				assert_eq!(pool.used(), stored, "inflated by a peek");
			}
			assert_eq!(read_plain(&mut reader).unwrap().unwrap().len() as u64, size);
			assert!(reader.cursor.prefetch.is_drained(), "buffered past the frame peeked");
		}
		assert!(reader.poll_peek_frame(&waiter).is_pending());
		group.finish().unwrap();
		assert!(matches!(reader.poll_peek_frame(&waiter), Poll::Ready(Ok(None))));
		assert!(read_plain(&mut reader).unwrap().is_none());
	}
}

/// A peek at frames an earlier read already buffered answers from them.
#[test]
fn a_peek_sizes_buffered_frames() {
	let mut group = pooled(&cache::Pool::unbounded(), track::Info::default());
	for size in 1..=3usize {
		group
			.write_frame(Frame::new(Timestamp::unscaled(0), vec![8; size]))
			.unwrap();
	}
	let mut reader = group.consume();
	assert_eq!(read_plain(&mut reader).unwrap().unwrap().len(), 1);
	assert!(!reader.cursor.prefetch.is_drained());
	for size in 2..=3u64 {
		let peeked = reader.poll_peek_frame(&kio::Waiter::noop());
		assert!(matches!(peeked, Poll::Ready(Ok(Some(info))) if info.size == size));
		assert_eq!(read_plain(&mut reader).unwrap().unwrap().len() as u64, size);
	}
}

/// A compressed group sheds its stored slices like a plain one. Its plain copy inflates
/// them first once a plain reader started, so that reader carries on past the shed
/// front, and sheds its own front past the tail; a plain or raw reader that starts after
/// frame 0 was shed gets `Evicted`.
#[test]
#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
#[cfg(feature = "async")]
fn a_long_compressed_group_sheds_its_front() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	let mut plain = group.consume();
	let mut raw = group.consume().compressed();

	let frames = mebibytes(80);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frames[0].clone()))
		.unwrap();
	assert_eq!(read_plain(&mut plain).unwrap().unwrap(), frames[0]);
	// 34 frames behind, past the stored tail but within the inflated one: the slices it
	// needs inflate before they go.
	for frame in &frames[1..35] {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
			.unwrap();
	}
	for (index, frame) in frames.iter().enumerate().skip(35) {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
			.unwrap();
		let read = read_plain(&mut plain).unwrap().unwrap();
		assert_eq!(read, frames[index - 34], "frame {}", index - 34);
		assert!(pool.used() <= 3 * MAX_CACHE_BYTES, "{} bytes held", pool.used());
	}
	assert!(group.handle.state.read().held() > 1, "the slices were shed");

	let mut late = group.consume();
	assert!(matches!(
		read_plain(&mut late),
		Err(Error::Stream(StreamError::Evicted))
	));
	assert!(matches!(
		raw.read_frame().now_or_never().unwrap(),
		Err(Error::Stream(StreamError::Evicted))
	));
}

/// A compressed copy that shed its front slices before any plain read inflated them
/// continues no plain reader, even past them: inflating its frame needs them. A raw
/// reader takes the stored slice.
#[test]
#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
#[cfg(feature = "async")]
fn a_copy_shed_before_inflating_continues_no_plain_reader() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	for frame in &mebibytes(40) {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
			.unwrap();
	}
	let held = group.handle.state.read().held();
	assert!(held > 1, "the slices were shed");
	let copy = group.consume();
	let mut plain = group.consume();
	plain.skip_to(held as u64);
	assert!(!copy.continues(&plain, held));
	assert!(
		matches!(read_plain(&mut plain), Err(Error::Stream(StreamError::Evicted))),
		"inflating needs them"
	);
	assert!(copy.continues(&group.consume().compressed(), held));
}

/// Bytes inflated on this thread while `run` ran, and what it returned.
#[cfg(feature = "async")]
fn inflating<T>(run: impl FnOnce() -> T) -> (u64, T) {
	let before = flate::INFLATED.get();
	let res = run();
	(flate::INFLATED.get() - before, res)
}

/// A group receiving the slices of `frames` as a session does, each written by [`receive`].
#[cfg(feature = "async")]
fn slices(frames: &[Bytes]) -> Vec<frame::Object> {
	let mut source = compressed_group(&cache::Pool::unbounded());
	let mut raw = source.consume().compressed();
	let mut slices = Vec::new();
	for frame in frames {
		(source.write_frame(Frame::new(Timestamp::unscaled(0), frame.clone()))).unwrap();
		let Poll::Ready(Ok(Some(slice))) = raw.poll_read_object(&kio::Waiter::noop()) else {
			panic!("the slice is ready");
		};
		slices.push(slice);
	}
	slices
}

/// Receive one stored slice into `group`.
#[cfg(feature = "async")]
fn receive(group: Producer, slice: &frame::Object) -> Producer {
	let header = frame::Header {
		info: untimed(slice.payload.len()),
		fields: None,
		inflated: slice.inflated,
	};
	let mut frame = group.create_object(header).unwrap();
	frame.write(slice.payload.contiguous(0)).unwrap();
	frame.finish().unwrap()
}

/// Shedding a received compressed group inflates nothing it drops. A plain reader still inside
/// the dropped part, one past slices nobody inflated, and one arriving later are all evicted,
/// a raw reader reads on, and the stranded plain copy frees its frames and decoder.
#[test]
#[cfg(feature = "async")]
fn shedding_a_received_group_inflates_nothing() {
	let frames: Vec<_> = (0..12).map(verbose).collect();
	let slices = slices(&frames);
	let mut group = compressed_group(&cache::Pool::unbounded());
	let (mut slow, mut raw) = (group.consume(), group.consume().compressed());
	group = receive(group, &slices[0]);
	assert_eq!(read_plain(&mut slow).unwrap().unwrap(), frames[0]);
	for slice in &slices[1..] {
		group = receive(group, slice);
	}
	for index in 0..10 {
		assert!(read_plain(&mut raw).unwrap().is_some(), "slice {index}");
	}
	let mut ahead = group.consume();
	ahead.skip_to(11);
	let plain = group.handle.state.read().flate.as_ref().unwrap().plain.clone();
	assert!(plain.bill.size() > 0);

	let (inflated, freed) = inflating(|| {
		group
			.handle
			.shed(u64::MAX, slices[..10].iter().map(|s| s.payload.len() as u64).sum())
	});
	assert_eq!(inflated, 0, "inflated slices only to drop them");
	assert!(freed > 0);
	assert_eq!(group.handle.state.read().held(), 10);
	assert_eq!(plain.bill.size(), 0, "the stranded plain copy was kept");

	let (inflated, ()) = inflating(|| {
		for (who, mut reader) in [("slow", slow), ("ahead", ahead), ("late", group.consume())] {
			let read = read_plain(&mut reader);
			assert!(
				matches!(read, Err(Error::Stream(StreamError::Evicted))),
				"{who}: {read:?}"
			);
		}
		assert_eq!(read_plain(&mut raw).unwrap().unwrap(), slices[10].payload.contiguous(0));
	});
	assert_eq!(inflated, 0, "an evicted read inflated");
}

/// A plain reader at the end of a finished compressed group reads a clean end, whether it took
/// every frame before the cache freed them or skipped slices shed uninflated.
#[test]
#[cfg(feature = "async")]
fn a_plain_reader_at_the_end_of_a_shed_group_ends_cleanly() {
	let frames: Vec<_> = (0..3).map(verbose).collect();
	let slices = slices(&frames);
	for drained in [true, false] {
		let mut group = compressed_group(&cache::Pool::unbounded());
		let mut reader = group.consume();
		for slice in &slices {
			group = receive(group, slice);
		}
		if drained {
			for frame in &frames {
				assert_eq!(read_plain(&mut reader).unwrap().unwrap(), frame);
			}
		} else {
			reader.skip_to(3);
		}
		let handle = group.handle.clone();
		group.finish().unwrap();
		if drained {
			handle.abort(Error::Stream(StreamError::Evicted)).unwrap();
		} else {
			let mut raw = handle.consume().compressed();
			while read_plain(&mut raw).unwrap().is_some() {}
			assert!(handle.shed(u64::MAX, 1) > 0);
		}
		assert!(!reader.shed_next(), "drained {drained}: boards a flight for no frame");
		assert_eq!(read_plain(&mut reader).unwrap(), None, "drained {drained}");
	}
}

/// A received group growing past its tail inflates only what its plain readers take: one that
/// keeps up reads every frame, and one left behind is evicted.
#[test]
#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
#[cfg(feature = "async")]
fn a_long_received_group_inflates_only_what_is_read() {
	let frames = mebibytes(40);
	let slices = slices(&frames);
	for keeps_up in [true, false] {
		let mut group = compressed_group(&cache::Pool::unbounded());
		let (mut reader, mut behind) = (group.consume(), group.consume());
		group = receive(group, &slices[0]);
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), frames[0]);
		assert_eq!(read_plain(&mut behind).unwrap().unwrap(), frames[0]);
		let (inflated, ()) = inflating(|| {
			for (slice, frame) in slices.iter().zip(&frames).skip(1) {
				let writer = std::mem::replace(&mut group, compressed_group(&cache::Pool::unbounded()));
				group = receive(writer, slice);
				if keeps_up {
					assert_eq!(read_plain(&mut reader).unwrap().unwrap(), frame);
				}
			}
		});
		assert_eq!(inflated, if keeps_up { 39 << 20 } else { 0 });
		assert!(group.handle.state.read().held() > 1, "the tail was not shed");
		assert!(matches!(
			read_plain(&mut behind),
			Err(Error::Stream(StreamError::Evicted))
		));
	}
}

/// A plain read far past the inflated copy inflates its way there a bounded batch per poll,
/// waking itself between them, however it reads.
#[test]
#[cfg(feature = "async")]
fn a_late_read_inflates_a_bounded_batch_per_poll() {
	type Read = fn(&mut Consumer, &kio::Waiter) -> Poll<Result<usize>>;
	let reads: [(&str, usize, Read); 3] = [
		("read_frame", 90, |reader, waiter| {
			let frame = ready!(reader.poll_read_frame(waiter))?.unwrap();
			Poll::Ready(Ok(frame.payload.len()))
		}),
		("next_frame", 90, |reader, waiter| {
			let frame = ready!(reader.poll_next_frame(waiter))?.unwrap();
			Poll::Ready(Ok(frame.size as usize))
		}),
		// From frame 0, one batch asks for the whole group.
		("read_batch", 0, |reader, waiter| {
			let mut out = Vec::new();
			ready!(reader.poll_read_batch(waiter, &mut out, usize::MAX))?;
			Poll::Ready(Ok(out[0].payload.len()))
		}),
	];
	const FRAME: usize = 128 * 1024;
	const FRAMES: usize = 96;
	let batch = InflateBudget::LIMIT;
	for (name, start, read) in reads {
		let mut group = compressed_group(&cache::Pool::unbounded());
		for index in 0..FRAMES {
			let frame = Bytes::from(vec![index as u8; FRAME]);
			group.write_frame(Frame::new(Timestamp::unscaled(0), frame)).unwrap();
		}
		let group = group.finish().unwrap();
		let mut reader = group.consume();
		reader.skip_to(start as u64);
		let mut polls = 0;
		loop {
			let woken = Arc::new(Woken::default());
			let waiter = kio::Waiter::new(woken.clone().into());
			let (inflated, res) = inflating(|| read(&mut reader, &waiter));
			// A batch read adds up reads, each within the budget.
			let most = if name == "read_batch" { 2 * batch } else { batch };
			assert!(inflated <= most, "{name}: one poll inflated {inflated} bytes");
			polls += 1;
			match res {
				Poll::Ready(size) => {
					assert_eq!(size.unwrap(), FRAME, "{name}");
					break;
				}
				Poll::Pending => {
					assert!(inflated > 0, "{name}: yielded without progress");
					assert!(woken.0.load(Ordering::SeqCst), "{name}: yielded without a wake");
				}
			}
		}
		assert!(polls > start * FRAME / batch as usize, "{name}: {polls} polls");
	}
}

/// A slice that fails to inflate ends a read still short of its frame, rather than waking it
/// to try again.
#[test]
#[cfg(feature = "async")]
fn a_late_read_fails_on_a_malformed_slice_before_it() {
	let mut slices = slices(&(0..4).map(|_| Bytes::from(vec![0; 1 << 20])).collect::<Vec<_>>());
	slices[1].inflated = Some((1 << 20) - 1);
	let mut group = compressed_group(&cache::Pool::unbounded());
	for slice in &slices {
		group = receive(group, slice);
	}
	for stream in [false, true] {
		let mut reader = group.consume();
		reader.skip_to(3);
		let waiter = kio::Waiter::noop();
		let read = (0..4).find_map(|_| match stream {
			true => match reader.poll_next_frame(&waiter) {
				Poll::Ready(res) => Some(res.map(drop)),
				Poll::Pending => None,
			},
			false => match reader.poll_read_frame(&waiter) {
				Poll::Ready(res) => Some(res.map(drop)),
				Poll::Pending => None,
			},
		});
		assert!(matches!(read, Some(Err(Error::WrongSize))), "{read:?}");
	}
}

/// Slices a plain read took count as taken only once inflated, so memory pressure never sheds
/// what the fastest reader is still inflating.
#[test]
#[cfg(feature = "async")]
fn slices_being_inflated_are_not_taken_yet() {
	let frames: Vec<_> = (0..4).map(verbose).collect();
	let mut group = compressed_group(&cache::Pool::unbounded());
	for slice in &slices(&frames) {
		group = receive(group, slice);
	}
	let mut prefetch = Prefetch::default();
	let job = prefetch
		.fill(&group.handle.state.read(), 0, 2, false, &mut InflateBudget::default())
		.unwrap()
		.unwrap();
	let shed = || {
		let read = group.handle.state.read().pace.read();
		(group.handle.state.write().ok().unwrap()).shed_owed(read, u64::MAX, u64::MAX);
		group.handle.state.read().held()
	};
	assert_eq!(shed(), 0, "shed slices a read has yet to inflate");
	prefetch.inflate(&job, 0, &stats::Meter::default()).unwrap();
	assert_eq!(prefetch.pop().unwrap().payload, frames[0]);
	assert_eq!(shed(), 2, "the slices it inflated stayed");
}

/// The inflated copy charges each frame's slot, so empty frames count toward its tail.
#[test]
#[cfg(feature = "async")]
fn the_inflated_copy_charges_its_slots() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	let mut plain = group.consume();
	for _ in 0..1_000 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), Bytes::new()))
			.unwrap();
		assert!(read_plain(&mut plain).unwrap().unwrap().is_empty());
	}
	let flate = group.handle.state.read().flate.as_ref().unwrap().plain.clone();
	assert!(flate.lock().bytes >= 1_000 * size_of::<Entry>() as u64);
}

/// A group of four frames whose slices are all inflated, with the pace each frame ends at.
/// No reader took any, so nothing is owed to the pace yet.
#[cfg(feature = "async")]
fn inflated_group(pool: &cache::Pool) -> (Producer, Arc<Plain>, Vec<u64>) {
	let mut group = compressed_group(pool);
	for index in 0..4 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
			.unwrap();
	}
	take_slices(&group.handle, 3).run(&stats::Meter::default());
	let state = group.handle.state.read();
	let ends = (0..4).map(|index| state.frames().get(index).unwrap().end).collect();
	let copy = state.flate.as_ref().unwrap().plain.clone();
	drop(state);
	assert_eq!(copy.len.load(Ordering::Acquire), 4, "every slice inflated");
	(group, copy, ends)
}

/// A taken-frame shed drops the inflated frames of the slices a reader took along with the
/// slices, and stops at the first frame that reader has yet to take.
#[test]
#[cfg(feature = "async")]
fn a_taken_shed_drops_the_inflated_frames_a_reader_took() {
	let pool = cache::Pool::unbounded();
	let (group, plain, ends) = inflated_group(&pool);
	let billed = plain.bill.size();
	// Frames 0 and 1 are all that is held of the slices, as after a long group's tail shed.
	group.handle.state.write().ok().unwrap().shed_frames(2, true);
	group.handle.state.read().pace.took(ends[0]);

	group.handle.shed_taken();
	assert_eq!(plain.lock().base, 1, "only the frame its reader took went");
	assert!(plain.bill.size() < billed, "the inflated frame was billed");
	assert_eq!(plain.get(1).unwrap().contiguous(0), verbose(1), "an owed frame stayed");

	group.handle.state.read().pace.took(ends[3]);
	group.handle.shed_taken();
	let state = plain.lock();
	assert_eq!(
		(state.base, state.frames.len()),
		(4, 0),
		"every frame a reader took went"
	);
	assert_eq!(state.bytes, 0);
	drop(state);
	assert!(matches!(plain.get(0), Err(Error::Stream(StreamError::Evicted))));
	assert_eq!(group.handle.state.read().held(), 4, "the slices went too");
}

/// A copy whose content other copies share leaves the inflated frames alone: a sibling's
/// reader, on its own pace scale, may still be owed them, and cannot inflate them again.
#[test]
#[cfg(feature = "async")]
fn a_taken_shed_leaves_inflated_frames_shared_content_holds() {
	let pool = cache::Pool::unbounded();
	let (group, plain, ends) = inflated_group(&pool);
	group.handle.activate_content().unwrap().unwrap();
	group.handle.state.read().pace.took(ends[3]);

	group.handle.shed_taken();
	assert_eq!(plain.lock().base, 0, "a shared inflated copy was shed");
	assert_eq!(group.handle.state.read().held(), 4, "the slices still went");
}

/// Once a job that pinned frames from a reclaim is done, the edge lists again for them, even
/// when every slice they came from is shed and its reader's progress shows nothing new.
#[test]
#[cfg(feature = "async")]
fn a_finished_job_relists_the_frames_it_pinned() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(
		pool.clone(),
		Default::default(),
		cache::Edges::new(Some(1 << 30)),
		kio::Weak::new(),
	);
	let mut group = Producer::new(
		Info::from(0u64),
		track::Info::default().with_compression(crate::track::Compression::Deflate),
		cache.clone(),
	);
	for index in 0..4 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
			.unwrap();
	}
	// Inflated without telling the session, so only the job's drop can list the edge.
	take_slices(&group.handle, 3).inflate(&stats::Meter::default());
	let end = group.handle.state.read().frames().get(3).unwrap().end;
	// Taken before the copy is the live edge, so it lists nothing; a reclaim that visited
	// it meanwhile would have left it unlisted the same way.
	group.handle.state.read().pace.took(end);
	group.handle.state.write().ok().unwrap().charge.promote();
	assert!(!cache.listed());

	let job = take_slices(&group.handle, 2);
	assert!(!cache.listed(), "a job in flight listed the edge");
	drop(job);
	assert!(cache.listed(), "the pinned frames went unreported");
}

/// A taken-frame shed never passes the frames an inflate job in flight has yet to take: the
/// job reads them back once the group's guard is released, after its slices were counted
/// taken, and a later reader reaches the rest only once the job is done.
#[test]
#[cfg(feature = "async")]
fn a_taken_shed_leaves_the_frames_of_a_job_in_flight() {
	let pool = cache::Pool::unbounded();
	let (group, plain, ends) = inflated_group(&pool);
	let job = take_slices(&group.handle, 2);
	group.handle.state.read().pace.took(ends[3]);

	group.handle.shed_taken();
	assert_eq!(plain.lock().base, 2, "a frame the job needs went");
	job.run(&stats::Meter::default());
	assert_eq!(job.get(2).unwrap().contiguous(0), verbose(2));
	assert_eq!(job.get(3).unwrap().contiguous(0), verbose(3));

	drop(job);
	group.handle.shed_taken();
	assert_eq!(plain.lock().base, 4, "the finished job still pinned its frames");
}

/// A batch of large frames that deflate to almost nothing stays within one tail of
/// inflated bytes, and the copy sheds what the reader took past its tail.
#[test]
#[cfg_attr(miri, ignore = "fills the 32 MiB group tail, past Miri's 15-minute cap")]
#[cfg(feature = "async")]
fn a_batch_of_large_compressible_frames_stays_in_the_tail() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	let frame = Bytes::from(vec![7u8; 31 << 20]);
	for _ in 0..8 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
			.unwrap();
	}
	let group = group.finish().unwrap();
	let mut plain = group.consume();
	for _ in 0..8 {
		assert_eq!(read_plain(&mut plain).unwrap().unwrap(), frame);
	}
	drop(plain);
	let flate = group.handle.state.read().flate.as_ref().unwrap().plain.clone();
	assert!(
		flate.lock().bytes <= MAX_CACHE_BYTES,
		"{} inflated bytes held",
		flate.lock().bytes
	);
}

/// Every group starts cold even when a finished encoder is reused. Open groups
/// keep independent windows, and aborting one does not consume another's spare.
#[test]
#[cfg(feature = "async")]
fn reused_encoders_start_independent_group_streams() {
	let pool = cache::Pool::unbounded();
	let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let info = track::Info::default().with_compression(crate::track::Compression::Deflate);
	let mut concurrent = Producer::new(0u64.into(), info.clone(), account.clone());
	concurrent
		.write_frame(Frame::new(crate::Timestamp::unscaled(concurrent.start), verbose(0)))
		.unwrap();
	for key in 1..5u64 {
		let mut group = Producer::new(key.into(), info.clone(), account.clone());
		let mut reference = flate::Encoder::new();
		let frames = [verbose(0), Bytes::new(), verbose(key as usize)];
		let slices: Vec<_> = frames.iter().map(|frame| reference.frame(frame)).collect();
		for frame in &frames {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), frame.clone()))
				.unwrap();
		}
		let group = group.finish().unwrap();
		let mut raw = group.consume().compressed();
		let mut decoder = flate::Decoder::new();
		for (frame, expected) in frames.iter().zip(&slices) {
			let Poll::Ready(Ok(Some(object))) = raw.poll_read_object(&kio::Waiter::noop()) else {
				panic!("a stored slice is ready");
			};
			let slice = object.frame.payload.contiguous(0);
			assert_eq!(slice, *expected, "reuse must emit a cold stream");
			assert_eq!(decoder.frame(&slice.into(), frame.len()).unwrap().contiguous(0), *frame);
		}
	}
	concurrent
		.write_frame(Frame::new(crate::Timestamp::unscaled(concurrent.start), verbose(1)))
		.unwrap();
	let mut reader = concurrent.consume();
	assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
	assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(1));
	concurrent.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(concurrent);
	drop(reader);
	assert_eq!(pool.used(), flate::ENCODER_HEAP, "the spare survives a sibling's abort");
	drop(account);
	assert_eq!(
		pool.used(),
		flate::ENCODER_HEAP,
		"the pool, not the track, owns the spare"
	);
}

/// A compressed group stores DEFLATE slices, hands plain readers the frames as written
/// from one shared inflated copy, and hands egress the slices with their sizes.
#[test]
#[cfg(feature = "async")]
fn compressed_group_stores_slices_and_inflates_once() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
		.unwrap();
	// A chunked frame's payload is compressed whole after its last chunk.
	let mut frame = group.create_frame(untimed(verbose(1).len())).unwrap();
	for chunk in verbose(1).chunks(100) {
		frame.write(Bytes::copy_from_slice(chunk)).unwrap();
	}
	group = frame.finish().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(2)))
		.unwrap();
	let group = group.finish().unwrap();

	let plain: usize = (0..3).map(|index| verbose(index).len()).sum();
	let stored = pool.used();
	let uncompressed = cache::Pool::unbounded();
	let mut reference = Producer::new(
		Info::from(0u64),
		track::Info::default(),
		cache::Track::new(
			uncompressed.clone(),
			Default::default(),
			Default::default(),
			kio::Weak::new(),
		),
	);
	for index in 0..3 {
		reference
			.write_frame(Frame::new(crate::Timestamp::unscaled(reference.start), verbose(index)))
			.unwrap();
	}
	let _reference = reference.finish().unwrap();
	assert!(
		stored - flate::ENCODER_HEAP + (plain as u64) / 2 < uncompressed.used(),
		"slices are stored: {stored} against {}",
		uncompressed.used()
	);

	let mut first = group.consume();
	let mut second = group.consume();
	for index in 0..3 {
		assert_eq!(
			read_plain(&mut first).unwrap().unwrap(),
			verbose(index),
			"frame {index}"
		);
	}
	let inflated = pool.used();
	assert!(inflated >= stored + plain as u64, "the inflated copy is billed");
	for index in 0..3 {
		assert_eq!(
			read_plain(&mut second).unwrap().unwrap(),
			verbose(index),
			"frame {index}"
		);
	}
	assert_eq!(pool.used(), inflated, "a second reader shares the inflated copy");
	assert!(read_plain(&mut first).unwrap().is_none());

	let mut raw = group.consume().compressed();
	let mut decoder = flate::Decoder::new();
	for index in 0..3 {
		let Poll::Ready(Ok(Some(object))) = raw.poll_read_object(&kio::Waiter::noop()) else {
			panic!("frame {index} is ready");
		};
		let size = object.inflated.expect("a stored slice carries its size");
		assert_eq!(size, verbose(index).len() as u64);
		let frame = decoder
			.frame(&object.frame.payload, size as usize)
			.unwrap()
			.contiguous(0);
		assert_eq!(frame, verbose(index), "slice {index}");
	}

	drop((first, second, raw));
	drop(group);
	assert_eq!(
		pool.used(),
		flate::ENCODER_HEAP,
		"the inflated copy is released with the group, leaving only the pool's spare encoder"
	);
}

/// A compressed successor adopts a failed compressed copy's slices with their inflated
/// sizes, so its plain readers inflate the group from its first frame; a plain head is
/// not its form and stays out.
#[test]
#[cfg(feature = "async")]
fn a_compressed_group_adopts_a_compressed_head() {
	let pool = cache::Pool::unbounded();
	let fail = |group: &mut Producer| {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
			.unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
			.unwrap();
		let handoff = group.consume().handoff();
		group.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		handoff.head().expect("held for its resumers")
	};
	let successor = || {
		let mut group = compressed_group(&pool);
		group.start_at(2).unwrap();
		group
	};

	let plain = fail(&mut Producer::new(
		Info::from(0u64),
		track::Info::default(),
		cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new()),
	));
	let refused = successor();
	refused.handle.adopt_head(&plain);
	assert_eq!(refused.handle.state.read().offset, 2, "a plain head stays out");

	let head = fail(&mut compressed_group(&pool));
	let group = successor();
	group.handle.adopt_head(&head);
	let group = group.finish().unwrap();
	let mut reader = group.consume();
	for index in 0..2 {
		assert_eq!(
			read_plain(&mut reader).unwrap().unwrap(),
			verbose(index),
			"frame {index}"
		);
	}
	assert!(read_plain(&mut reader).unwrap().is_none());
}

/// The slices a plain read up to local frame `last` takes under the group's guard.
fn take_slices(group: &Handle, last: usize) -> Inflate {
	let state = group.state.read();
	state.inflate(state.flate.as_ref().unwrap(), last, last, None).unwrap()
}

/// Plain readers inflate with the group's guard released, into one shared copy: a reader
/// that took the same slices skips what another inflated, the bytes count toward the
/// group's eviction size and the inflating reader's stats once, and a reader that took
/// its slices before a release bills nothing after it.
#[test]
#[cfg(feature = "async")]
fn inflation_is_shared_and_stops_at_release() {
	let registry = stats::Registry::new(stats::Config::new());
	let meter = registry.publisher_meter(crate::Path::from_static("demo"), &stats::Tier::default());
	let inflated = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == stats::Role::Publisher)
			.map_or(0, |(_, _, traffic)| traffic.inflated)
	};
	let plain: u64 = (0..3).map(|index| verbose(index).len() as u64).sum();
	let pool = cache::Pool::unbounded();
	let write = || {
		let mut group = compressed_group(&pool);
		for index in 0..3 {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
				.unwrap();
		}
		group.finish().unwrap()
	};

	let group = write();
	let (stored, used) = (group.handle.cache_size(), pool.used());
	let (first, second) = (take_slices(&group.handle, 2), take_slices(&group.handle, 2));
	first.run(&meter);
	// The inflated copy bills each frame's slot beside its bytes.
	let copy = plain + 3 * size_of::<Entry>() as u64;
	assert_eq!(
		group.handle.cache_size(),
		stored + copy,
		"the copy counts toward eviction once built"
	);
	assert_eq!(pool.used(), used + copy);
	second.run(&meter);
	assert_eq!(
		group.handle.cache_size(),
		stored + copy,
		"the second reader inflates nothing"
	);
	assert_eq!(second.get(1).unwrap().contiguous(0), verbose(1));
	assert_eq!(inflated(), plain, "each inflated byte counts once");

	let group = write();
	let late = take_slices(&group.handle, 1);
	group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	drop(group);
	let used = pool.used();
	late.run(&meter);
	assert!(matches!(late.get(0), Err(Error::Stream(StreamError::Evicted))));
	assert_eq!(pool.used(), used, "a late inflater bills nothing past the release");
	assert_eq!(inflated(), plain);
	// A job belongs to its delivery even when another copy keeps the canonical
	// inflated cache alive. Releasing one must not make its pending read succeed.
	let cache = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let info = track::Info::default().with_compression(crate::track::Compression::Deflate);
	let mut released = Producer::new(Info::from(0u64), info.clone(), cache.clone());
	released.bound(Bounds { start: 0, end: Some(2) }).unwrap();
	for index in 0..2 {
		released
			.write_frame(Frame::new(crate::Timestamp::unscaled(released.start), verbose(index)))
			.unwrap();
	}
	let released = released.finish().unwrap();
	let content = released.handle.activate_content().unwrap().unwrap();
	let mut survivor = Producer::new(Info::from(0u64), info, cache);
	survivor.handle.share_content(content);
	for index in 0..3 {
		survivor
			.write_frame(Frame::new(crate::Timestamp::unscaled(survivor.start), verbose(index)))
			.unwrap();
	}
	let survivor = survivor.finish().unwrap();
	let late = take_slices(&released.handle, 1);
	released.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	drop(released);
	let used = pool.used();
	late.run(&stats::Meter::default());
	assert!(
		matches!(late.get(0), Err(Error::Stream(StreamError::Evicted))),
		"a released delivery cannot read through another copy's inflation"
	);
	assert_eq!(pool.used(), used, "a released job creates no inflation charge");
	let mut reader = survivor.consume();
	for index in 0..3 {
		assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(index));
	}
	assert!(
		matches!(late.get(0), Err(Error::Stream(StreamError::Evicted))),
		"the other copy's completion cannot revive this read"
	);
}

/// A handed-out group counts once, with the first frame its handle counts, whether it reads
/// whole frames or streams them; one handed out and never read counts nothing, and a clone
/// of a handed-out consumer never counts it again.
#[test]
#[cfg(feature = "async")]
fn a_group_counts_with_its_first_counted_frame() {
	let registry = stats::Registry::new(stats::Config::new());
	let metered = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == stats::Role::Publisher)
			.fold((0, 0), |(groups, frames), (_, _, traffic)| {
				(groups + traffic.groups, frames + traffic.frames)
			})
	};
	let meter = || registry.publisher_meter(crate::Path::from_static("demo"), &stats::Tier::default());
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
	let mut group = Producer::new(Info::from(0u64), track::Info::default(), cache);
	let mut whole = group.consume().with_meter(meter());
	let mut streamed = group.consume().with_meter(meter());
	let mut clone = streamed.clone();
	let _unread = group.consume().with_meter(meter());
	group
		.write_frame(Frame::new(Timestamp::unscaled(group.start), &b"x"[..]))
		.unwrap();
	for _ in 1..3 {
		group
			.write_frame(Frame::new(Timestamp::unscaled(0), &b"x"[..]))
			.unwrap();
	}
	let _group = group.finish().unwrap();

	for _ in 0..3 {
		assert!(read_plain(&mut whole).unwrap().is_some());
		let Poll::Ready(Ok(Some(_))) = streamed.poll_next_frame(&kio::Waiter::noop()) else {
			panic!("the frame is ready");
		};
		assert!(read_plain(&mut clone).unwrap().is_some());
	}
	assert_eq!(metered(), (2, 9));
}

/// A compressed group meters `bytes` as stored, whether a frame is written whole, in a
/// batch, or in chunks.
#[test]
#[cfg(feature = "async")]
fn compressed_writes_meter_the_stored_bytes() {
	let registry = stats::Registry::new(stats::Config::new());
	let metered = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == stats::Role::Publisher)
			.map_or(0, |(_, _, traffic)| traffic.bytes)
	};
	let pool = cache::Pool::unbounded();
	let meter = registry.publisher_meter(crate::Path::from_static("demo"), &stats::Tier::default());
	let mut group = compressed_group(&pool).with_meter(meter);

	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
		.unwrap();
	let mut batch = frame::Buffer::<2>::new();
	for index in 1..3 {
		batch.push(Frame::new(Timestamp::unscaled(0), verbose(index))).unwrap();
	}
	group.write_frames(&mut batch).unwrap();
	let mut frame = group.create_frame(untimed(verbose(3).len())).unwrap();
	for chunk in verbose(3).chunks(100) {
		frame.write(Bytes::copy_from_slice(chunk)).unwrap();
	}
	group = frame.finish().unwrap();
	let group = group.finish().unwrap();

	let stored: u64 = (group.handle.state.read().frames().range(0, usize::MAX))
		.map(|entry| entry.frame.payload.len() as u64)
		.sum();
	let plain: u64 = (0..4).map(|index| verbose(index).len() as u64).sum();
	assert!(stored < plain, "the frames compressed");
	assert_eq!(metered(), stored);
}

/// Shedding every inflated frame frees the deque that held them, keeping the decoder
/// for the frames still to come.
#[test]
#[cfg(feature = "async")]
fn shedding_every_inflated_frame_frees_its_slots() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	for index in 0..2 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(index)))
			.unwrap();
	}
	let mut reader = group.consume();
	assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
	let plain = group.handle.state.read().flate.as_ref().unwrap().plain.clone();
	assert!(plain.lock().frames.capacity() > 0);

	group.handle.shed_all();
	assert_eq!(plain.lock().frames.capacity(), 0);
	assert!(plain.lock().decoder.is_some(), "the open group still decodes");
}

/// Shedding an adopted head frees the slots it was billed by capacity, empty frames too.
#[test]
fn shedding_an_adopted_head_frees_its_slots() {
	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool, Default::default(), Default::default(), kio::Weak::new());
	let mut tail = Producer::new(Info::from(0u64), track::Info::default(), cache);
	tail.start_at(64).unwrap();
	let adopter = tail.handle();
	let entry = Entry::plain(Frame::new(Timestamp::unscaled(0), Bytes::new()).into(), 0);
	let head = whole(vec![entry; 64]);
	let before = adopter.state.read().charge.size();
	adopter.adopt_head(&head);
	assert_eq!(adopter.state.read().offset, 0, "the head was adopted");
	assert!(adopter.state.read().charge.size() > before);

	adopter.shed_all();
	assert_eq!(adopter.state.read().front.capacity(), 0);
	assert_eq!(adopter.state.read().charge.size(), before);
	drop(tail);
}

/// The codec state counts toward the pool while it lives: the encoder moves to its
/// track when the group finishes, and a decoder drops when the last frame inflates.
#[test]
#[cfg(feature = "async")]
fn codec_state_is_billed_while_held() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
		.unwrap();
	let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
	assert_eq!(group.handle.cache_size(), stored + flate::ENCODER_HEAP);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
		.unwrap();

	// The read inflates both frames ahead, but the open group may still get a third.
	let mut reader = group.consume();
	assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
	// The inflated copy bills each frame's slot beside its bytes.
	let inflated = (verbose(0).len() + verbose(1).len() + 2 * size_of::<Entry>()) as u64;
	let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
	let held = stored + flate::ENCODER_HEAP + flate::DECODER_HEAP + inflated;
	assert_eq!(group.handle.cache_size(), held, "an open group keeps both");

	let group = group.finish().unwrap();
	assert_eq!(
		group.handle.cache_size(),
		stored + inflated,
		"finishing releases both from the group"
	);
	assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(1));

	// A finished group's decoder goes with the last frame it inflates.
	let mut group = compressed_group(&pool);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
		.unwrap();
	let mut reader = group.consume();
	assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(0));
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
		.unwrap();
	let group = group.finish().unwrap();
	let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
	assert_eq!(read_plain(&mut reader).unwrap().unwrap(), verbose(1));
	assert_eq!(group.handle.cache_size(), stored + inflated);

	// So does one whose reader took the last slice before the group finished.
	let mut group = compressed_group(&pool);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
		.unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
		.unwrap();
	let job = take_slices(&group.handle, 1);
	let group = group.finish().unwrap();
	job.run(&stats::Meter::default());
	let stored = group.handle.state.read().charge.size() + Flate::RELEASE_HEAP;
	assert_eq!(group.handle.cache_size(), stored + inflated, "the decoder is dropped");
}

/// A plain read of a compressed group that started past frame 0 lags on every read,
/// never handing out the stored slices it cannot inflate.
#[test]
fn a_plain_read_past_frame_zero_lags() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	group.start_at(1).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(1)))
		.unwrap();
	let group = group.finish().unwrap();

	let mut consumer = group.consume().with_range(1..);
	let peeked = consumer.peek_frame().now_or_never().expect("resolved");
	assert!(matches!(peeked, Err(Error::Lagged)), "{peeked:?}");
	assert!(matches!(read_plain(&mut consumer), Err(Error::Lagged)));
	assert!(matches!(read_plain(&mut consumer), Err(Error::Lagged)));
}

/// A conflict with shared content fails the whole group, including when a batch's
/// prefix matched. A compressed copy cannot continue with its advanced encoder.
#[test]
fn a_refused_shared_write_fails_the_group() {
	for compression in [crate::track::Compression::None, crate::track::Compression::Deflate] {
		let cache = cache::Track::new(
			cache::Pool::unbounded(),
			Default::default(),
			Default::default(),
			kio::Weak::new(),
		);
		let info = track::Info::default().with_compression(compression);
		let mut first = Producer::new(Info::from(0u64), info.clone(), cache.clone());
		first
			.write_frame(Frame::new(crate::Timestamp::unscaled(first.start), verbose(0)))
			.unwrap();
		first
			.write_frame(Frame::new(crate::Timestamp::unscaled(first.start), verbose(1)))
			.unwrap();
		let content = first.handle.activate_content().unwrap().unwrap();
		let copy = || {
			let copy = Producer::new(Info::from(0u64), info.clone(), cache.clone());
			copy.handle.share_content(content.clone());
			copy
		};

		let mut whole = copy();
		assert!(matches!(
			whole.write_frame(Frame::new(crate::Timestamp::unscaled(whole.start), verbose(10))),
			Err(Error::ProtocolViolation)
		));
		assert!(whole.handle.is_aborted());

		let mut batch = copy();
		let mut frames = frame::Buffer::<2>::new();
		frames.push(Frame::new(Timestamp::unscaled(0), verbose(0))).unwrap();
		frames.push(Frame::new(Timestamp::unscaled(0), verbose(10))).unwrap();
		assert!(matches!(batch.write_frames(&mut frames), Err(Error::ProtocolViolation)));
		assert!(batch.handle.is_aborted());
	}
}

/// A streamed frame that conflicts with shared content fails the group with the conflict, as a
/// whole one does, not with the cancel its writer's drop would give.
#[test]
fn a_refused_streamed_frame_fails_the_group_with_the_conflict() {
	let pool = cache::Pool::unbounded();
	let first = compressed_group(&pool);
	let mut first = first;
	first
		.write_frame(Frame::new(Timestamp::unscaled(0), verbose(0)))
		.unwrap();
	let content = first.handle.activate_content().unwrap().unwrap();
	let copy = compressed_group(&pool);
	copy.handle.share_content(content);
	let mut reader = copy.consume();
	let mut frame = copy.create_frame(untimed(verbose(10).len())).unwrap();
	frame.write(verbose(10)).unwrap();
	assert!(matches!(frame.finish(), Err(Error::ProtocolViolation)));
	assert!(matches!(read_plain(&mut reader), Err(Error::ProtocolViolation)));
}

/// A received slice that inflates to other than its declared size fails the read.
#[test]
fn a_received_size_mismatch_fails_the_read() {
	let pool = cache::Pool::unbounded();
	let group = compressed_group(&pool);
	let slice = flate::Encoder::new().frame(&verbose(0));
	let header = frame::Header {
		info: untimed(slice.len()),
		fields: None,
		inflated: Some(verbose(0).len() as u64 + 1),
	};
	let mut frame = group.create_object(header).unwrap();
	frame.write(slice).unwrap();
	let group = frame.finish().unwrap();
	let group = group.finish().unwrap();

	assert!(matches!(read_plain(&mut group.consume()), Err(Error::WrongSize)));
}

/// A declared inflated size past the cache budget is refused before anything inflates,
/// and only a compressed track takes one.
#[test]
fn an_inflated_size_is_checked_on_open() {
	let header = |inflated| frame::Header {
		info: untimed(1),
		fields: None,
		inflated: Some(inflated),
	};
	let pool = cache::Pool::unbounded();
	let res = compressed_group(&pool).create_object(header(MAX_CACHE_BYTES + 1));
	assert!(matches!(res, Err(Error::Stream(StreamError::FrameTooLarge))));

	let res = Info::from(0u64).produce_untimed().create_object(header(1));
	assert!(matches!(res, Err(Error::ProtocolViolation)));
}

/// A slice is capped by the frame it declares, not by the plain cap: one as large as
/// DEFLATE makes a frame at the cap opens, and one a byte past DEFLATE's bound of its
/// declared size is refused before allocating.
#[test]
fn a_slice_is_capped_by_its_inflated_size() {
	let header = |size, inflated| frame::Header {
		info: untimed(size),
		fields: None,
		inflated: Some(inflated),
	};
	let pool = cache::Pool::unbounded();
	let cap = flate::bound(MAX_CACHE_BYTES);
	assert!(cap > MAX_CACHE_BYTES);
	let opened = compressed_group(&pool).create_object(header(cap as usize, MAX_CACHE_BYTES));
	assert!(opened.is_ok(), "a slice of a frame at the cap opens");

	let res = compressed_group(&pool).create_object(header(flate::bound(1000) as usize + 1, 1000));
	assert!(matches!(res, Err(Error::Stream(StreamError::FrameTooLarge))));
	let res = compressed_group(&pool).create_object(header(flate::bound(1000) as usize, 1000));
	assert!(res.is_ok(), "a slice at its bound opens");
}

/// A budget that gives up exactly when the test says so, waking the reads it judged as
/// a real budget does.
#[derive(Clone, Default)]
struct Switch(Arc<(AtomicBool, Mutex<kio::WaiterList>)>);

impl Switch {
	fn set(&self, expired: bool) {
		self.0.0.store(expired, Ordering::Relaxed);
		self.0.1.lock().unwrap().wake();
	}
}

impl Expiry for Switch {
	fn is_expired(
		&self,
		_: Option<&crate::model::resume::Recover>,
		waiter: &kio::Waiter,
	) -> Option<std::time::Duration> {
		waiter.register(&mut self.0.1.lock().unwrap());
		self.0.0.load(Ordering::Relaxed).then_some(std::time::Duration::ZERO)
	}

	fn aged(
		&self,
		_: std::time::Duration,
		recover: Option<&crate::model::resume::Recover>,
		waiter: &kio::Waiter,
	) -> bool {
		self.is_expired(recover, waiter).is_some()
	}

	fn for_replacement(&self, _: &crate::model::resume::Replacement) -> Arc<dyn Expiry> {
		Arc::new(self.clone())
	}

	fn asking(&self) -> crate::model::track::Asking {
		crate::model::track::Asking {
			priority: 0,
			order: crate::model::subscription::Order::Ascending,
			max_age: std::time::Duration::MAX,
		}
	}
}

/// A reader that took every frame of an unfinished group still fails with `Old` when
/// the budget gives up: the producer never finished it, so a clean end would pass the
/// prefix off as the whole group.
#[test]
fn a_drained_unfinished_group_expires_as_old() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();

	let expired = Switch::default();
	let mut group = producer.consume().with_expiry(Arc::new(expired.clone()));
	let waiter = kio::Waiter::noop();
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(group.poll_read_frame(&waiter).is_pending(), "parked at the tail");
	assert!(group.poll_read_frame(&waiter).is_pending(), "and parks again");

	expired.set(true);
	let mut next = group.clone();
	let mut finished = group.clone();
	assert!(matches!(
		group.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
	assert!(
		matches!(
			group.poll_read_frame(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Old)))
		),
		"and stays failed when probed again"
	);
	assert!(matches!(
		next.poll_next_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
	assert!(matches!(
		finished.poll_finished(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
}

/// Records a wake.
#[derive(Default)]
struct Woken(AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

impl Woken {
	fn take(&self) -> bool {
		self.0.swap(false, Ordering::Relaxed)
	}
}

/// A frame read that found nothing parks again at once until the group changes, but
/// parks anew for another task, which the next frame then wakes instead.
#[test]
fn an_idle_frame_read_parks_for_the_task_polling_it() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	let mut group = producer.consume();
	let first = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(first.clone().into());
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	for _ in 0..3 {
		assert!(group.poll_read_frame(&waiter).is_pending(), "nothing fired");
	}
	assert!(!first.take());

	let other = Arc::new(Woken::default());
	let moved = kio::Waiter::new(other.clone().into());
	assert!(group.poll_read_frame(&moved).is_pending());
	producer
		.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"b")))
		.unwrap();
	assert!(other.take(), "the next frame wakes the task that polled last");
	assert!(matches!(group.poll_read_frame(&moved), Poll::Ready(Ok(Some(_)))));
}

/// A read that parks once and is then woken by its next frame never sets up a gate.
#[test]
fn a_read_woken_by_its_frame_takes_no_gate() {
	let mut producer = Info { start: 0 }.produce();
	let mut group = producer.consume();
	let waiter = kio::Waiter::new(Arc::new(Woken::default()).into());
	for payload in [b"a", b"b", b"c"] {
		assert!(group.poll_read_frame(&waiter).is_pending());
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(payload)))
			.unwrap();
		assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	}
	assert!(group.idle.is_none(), "a reader its own wake polls paid for a gate");
}

/// A chunked read that takes the frame a whole-frame read parked on moves the cursor, so
/// that read looks again rather than waiting out a frame it no longer reads.
#[test]
fn a_chunked_read_moves_a_parked_frame_read_on() {
	let producer = Info { start: 0 }.produce();
	let mut group = producer.consume().with_range(0..1);
	let mut frame = producer
		.create_frame(frame::Info {
			size: 6,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	frame.write(Bytes::from_static(b"foo")).unwrap();
	let waiter = kio::Waiter::noop();
	for _ in 0..3 {
		assert!(
			group.poll_read_frame(&waiter).is_pending(),
			"the frame is still arriving"
		);
	}
	assert!(matches!(group.poll_next_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(
		matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))),
		"past the cap"
	);
}

/// A reader capped by its range finishes there cleanly whatever becomes of the frames past
/// it, so a publisher that served the range keeps its stream when the rest fails upstream.
#[test]
fn a_capped_reader_finishes_at_its_range_end() {
	let mut producer = Info { start: 0 }.produce();
	for payload in [b"a", b"b"] {
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(payload)))
			.unwrap();
	}
	let waiter = kio::Waiter::noop();
	let mut capped = producer.consume().with_range(..1);
	let mut whole = producer.consume();
	assert!(capped.poll_finished(&waiter).is_pending(), "its frame is still unread");
	for reader in [&mut capped, &mut whole] {
		assert!(matches!(reader.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	}

	producer.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	drop(producer);
	assert!(matches!(capped.poll_finished(&waiter), Poll::Ready(Ok(1))));
	assert!(matches!(
		whole.poll_finished(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
}

/// A copy its transport bound at frame 4 that finishes after frame 2 ends there: the group
/// holds two frames, so a reader past them reads a clean end rather than a cut.
#[test]
fn a_bounded_copy_finished_short_of_its_bound_ends_cleanly() {
	let mut producer = Info { start: 0 }.produce();
	producer.bound(Bounds { start: 0, end: Some(4) }).unwrap();
	let mut reader = producer.consume();
	for payload in [b"a", b"b"] {
		producer
			.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(payload)))
			.unwrap();
	}
	producer.finish().unwrap();
	reader.skip_to(4);
	let waiter = kio::Waiter::noop();
	let res = reader.poll_read_frame(&waiter);
	assert!(matches!(res, Poll::Ready(Ok(None))), "{res:?}");
	let res = reader.poll_finished(&waiter);
	assert!(matches!(res, Poll::Ready(Ok(4))), "{res:?}");
}

/// A bounded copy finishing short of its bound reached the group's own end, which makes its
/// siblings whole too; one finishing at its bound finished only the range it was cut to.
#[test]
fn a_copy_finished_short_of_its_bound_is_whole() {
	for (frames, whole) in [(2, true), (4, false)] {
		let mut producer = Info { start: 0 }.produce();
		producer.bound(Bounds { start: 0, end: Some(4) }).unwrap();
		let handle = producer.handle();
		for _ in 0..frames {
			producer
				.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"x")))
				.unwrap();
		}
		producer.finish().unwrap();
		assert_eq!(handle.state.read().charge.is_whole(), whole, "{frames} frames");
	}
}

/// A publisher that read every frame of a finished group still learns when the budget
/// gives up on it, so it can abandon the stream it is still writing.
#[test]
fn a_fully_read_group_still_reports_its_expiry() {
	let mut producer = Info { start: 0 }.produce();
	producer
		.write_frame(Frame::new(crate::Timestamp::ZERO, Bytes::from_static(b"a")))
		.unwrap();
	let producer = producer.finish().unwrap();

	let expired = Switch::default();
	let mut group = producer.consume().with_expiry(Arc::new(expired.clone()));
	let waiter = kio::Waiter::noop();
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(
		matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))),
		"read whole"
	);
	assert!(!group.poll_expired(&waiter));

	expired.set(true);
	assert!(group.poll_expired(&waiter), "the writer abandons its stream");
	expired.set(false);
	assert!(group.poll_expired(&waiter), "and the verdict stands");
}
/// A captured job owns its release guard independently of the cached delivery.
#[test]
fn inflater_release_guard_charge_follows_its_last_job() {
	let pool = cache::Pool::unbounded();
	let mut group = compressed_group(&pool);
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), verbose(0)))
		.unwrap();
	let group = group.finish().unwrap();
	let job = take_slices(&group.handle, 0);
	let retained = job.release.clone();
	group.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
	drop(group);
	assert_eq!(
		pool.used(),
		Flate::RELEASE_HEAP + flate::ENCODER_HEAP,
		"the job owns its guard, and the pool owns the spare"
	);
	assert!(matches!(job.get(0), Err(Error::Stream(StreamError::Evicted))));
	drop(job);
	assert_eq!(
		pool.used(),
		Flate::RELEASE_HEAP + flate::ENCODER_HEAP,
		"clones share one intrinsic charge"
	);
	drop(retained);
	assert_eq!(
		pool.used(),
		flate::ENCODER_HEAP,
		"the final guard releases its charge, and the spare stays pooled for the next group"
	);
}

/// Reading the last object of a sparse replacement advances its cursor before
/// rejecting it. Even a reader already holding a full prefetch must see the error.
#[test]
#[cfg(feature = "async")]
fn a_sparse_replacement_cannot_end_a_batch_cleanly() {
	let routes = crate::model::resume::Producer::new();
	let broadcast = Arc::new(crate::broadcast::Info::default());
	let copy = || track::Producer::new(broadcast.clone(), "video", track::Info::timed());
	let front = track::RouteRequest::new(broadcast.clone(), "video", routes.consume()).accept(track::Info::timed());
	let old = copy();
	routes.serve(old.consume());
	let mut sub = front.consume().subscribe(None).now_or_never().unwrap().unwrap();
	let mut open = old.create_empty(Info { start: 0 }).unwrap();
	let frame = Frame::new(Timestamp::ZERO, b"a".as_slice());
	for _ in 0..Prefetch::CAP {
		open.write_frame(frame.clone()).unwrap();
	}
	let mut reader = sub.recv_group().now_or_never().unwrap().unwrap().unwrap();
	let new = copy();
	let mut replacement = new.create_empty(Info { start: 0 }).unwrap();
	replacement
		.set_wire(Wire {
			sparse: false,
			first_object: true,
			first_id: 0,
			extensions: false,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	for _ in 0..Prefetch::CAP {
		replacement.write_frame(frame.clone()).unwrap();
	}
	let mut last = replacement
		.create_object(frame::Header {
			info: frame::Info {
				size: 1,
				timestamp: Timestamp::ZERO,
			},
			fields: Some(Arc::new(crate::model::object::Fields {
				id: Prefetch::CAP as u64 + 1,
				properties: Default::default(),
			})),
			inflated: None,
		})
		.unwrap();
	last.write(b"b".as_slice()).unwrap();
	last.finish().unwrap().finish().unwrap();
	routes.serve(new.consume());

	let waiter = kio::Waiter::noop();
	let mut public = reader.clone();
	let mut out = Vec::new();
	assert!(matches!(
		public.poll_read_batch(&waiter, &mut out, 16),
		Poll::Ready(Ok(()))
	));
	assert_eq!(out.len(), Prefetch::CAP);
	assert!(matches!(
		public.poll_read_batch(&waiter, &mut out, 16),
		Poll::Ready(Err(Error::Stream(StreamError::NotSupported)))
	));
	assert!(out.is_empty());
	assert!(matches!(
		public.clone().poll_finished(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::NotSupported)))
	));

	let mut objects = arrayvec::ArrayVec::<_, 16>::new();
	assert!(matches!(
		reader.poll_read_objects(&waiter, &mut objects),
		Poll::Ready(Ok(Prefetch::CAP))
	));
	assert!(matches!(
		reader.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::NotSupported)))
	));
}

#[test]
fn batch_limits_and_empty_writes_leave_the_cursor_alone() {
	let mut group = Info { start: 0 }.produce();
	let mut reader = group.consume();
	let wake = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	let frame = Frame::new(Timestamp::ZERO, b"x".as_slice());
	let mut out = vec![frame.clone()];
	assert!(matches!(
		reader.poll_read_batch(&waiter, &mut out, 0),
		Poll::Ready(Ok(()))
	));
	assert!(out.is_empty());
	assert!(reader.poll_read_batch(&waiter, &mut out, 1).is_pending());
	group.write_batch(&[]).unwrap();
	assert!(!wake.take());
	assert!(!group.handle.is_started());
	#[cfg(feature = "async")]
	assert!(reader.poll_wire(&waiter).is_pending());

	group.write_batch(&[frame.clone(), frame.clone()]).unwrap();
	assert!(wake.take());
	for (max, count, index) in [(1, 1, 1), (0, 0, 1), (10, 1, 2)] {
		assert!(matches!(
			reader.poll_read_batch(&waiter, &mut out, max),
			Poll::Ready(Ok(()))
		));
		assert_eq!((out.len(), reader.index()), (count, index));
	}
	group.finish().unwrap();
	assert!(matches!(
		reader.poll_read_batch(&waiter, &mut out, 1),
		Poll::Ready(Ok(()))
	));
	assert!(out.is_empty());

	let mut meta = Producer::new_meta(Info { start: 0 }, track::Info::timed(), Default::default());
	for frames in [&[][..], std::slice::from_ref(&frame)] {
		assert!(matches!(
			meta.write_batch(frames),
			Err(Error::Stream(StreamError::NotSupported))
		));
	}
	let mut closed = Info { start: 0 }.produce();
	closed.handle.abort(Error::Dropped).unwrap();
	assert!(matches!(closed.write_batch(&[]), Err(Error::Dropped)));
}

#[kio::test]
#[cfg(feature = "async")]
async fn batch_cancellation_clears_only_after_polling() {
	let group = Info { start: 0 }.produce();
	let mut reader = group.consume();
	let mut out = vec![Frame::new(Timestamp::ZERO, b"old".as_slice())];
	drop(reader.read_batch(&mut out, 1));
	assert_eq!(out[0].payload, b"old".as_slice());
	assert!(reader.read_batch(&mut out, 1).now_or_never().is_none());
	assert!(out.is_empty());
	group.abort();
	out.push(Frame::new(Timestamp::ZERO, Bytes::new()));
	assert!(matches!(
		reader.read_batch(&mut out, 1).await,
		Err(Error::Stream(StreamError::Cancel))
	));
	assert!(out.is_empty());
}

#[kio::test]
#[cfg(feature = "async")]
async fn batch_writes_validate_the_whole_slice_and_restamp_each_frame() {
	let frames: Vec<_> = (0..40u8)
		.map(|i| Frame::new(Timestamp::from_micros(u64::from(i) * 1000).unwrap(), vec![i]))
		.collect();
	for compression in [track::Compression::None, track::Compression::Deflate] {
		let mut group = Producer::new(
			Info { start: 0 },
			track::Info::timed().with_compression(compression),
			Default::default(),
		);
		let mut reader = group.consume();
		let mut invalid = frames.clone();
		invalid[35].timestamp = Timestamp::ZERO;
		assert!(matches!(
			group.write_batch(&invalid),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
		assert_eq!(reader.frame_count(), 0);
		assert!(!group.handle.is_started());
		kio::clock::sleep(std::time::Duration::from_millis(10)).await;
		let created = kio::clock::now();
		group.write_batch(&frames).unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(10)).await;
		let mut out = Vec::new();
		reader.read_batch(&mut out, 100).await.unwrap();
		assert_eq!(out.len(), frames.len());
		for (i, (actual, input)) in out.iter().zip(&frames).enumerate() {
			assert_eq!(actual.payload, input.payload);
			assert_eq!(actual.timestamp, Timestamp::from_millis(i as u64).unwrap());
			assert_eq!(actual.created, created);
			assert_ne!(input.created, created);
		}
		group.finish().unwrap();
	}
}

/// Eviction is discovered after draining prefetched frames. A subsequent abort
/// changes what re-polling would report, but the original reader still owes Evicted.
#[test]
fn batch_errors_follow_the_reader_once_across_methods() {
	let waiter = kio::Waiter::noop();
	let deferred = || {
		let mut group = Info { start: 0 }.produce();
		group
			.write_batch(&vec![Frame::new(Timestamp::ZERO, b"x".as_slice()); Prefetch::CAP + 2])
			.unwrap();
		let mut reader = group.consume();
		let mut out = Vec::new();
		assert!(matches!(
			reader.poll_read_batch(&waiter, &mut out, 1),
			Poll::Ready(Ok(()))
		));
		group.handle.shed(u64::MAX, u64::MAX);
		assert!(matches!(
			reader.poll_read_batch(&waiter, &mut out, 20),
			Poll::Ready(Ok(()))
		));
		assert_eq!(out.len(), Prefetch::CAP - 1);
		group.abort();
		assert!(matches!(
			reader.poll_read_batch(&waiter, &mut out, 0),
			Poll::Ready(Ok(()))
		));
		assert!(out.is_empty());
		reader
	};
	let mut reader = deferred();
	assert!(matches!(
		reader.clone().poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
	assert!(matches!(
		reader.poll_read_batch(&waiter, &mut Vec::new(), 1),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(matches!(
		reader.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
	assert!(matches!(
		deferred().poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(matches!(
		deferred().poll_next_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	assert!(matches!(
		deferred().poll_finished(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	#[cfg(feature = "async")]
	assert!(matches!(
		deferred().poll_read_objects(&waiter, &mut arrayvec::ArrayVec::<_, 1>::new()),
		Poll::Ready(Err(Error::Stream(StreamError::Evicted)))
	));
	let mut skipped = deferred();
	skipped.skip_to(skipped.index() + 1);
	assert!(matches!(
		skipped.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
	assert!(matches!(
		deferred().with_range(..0).poll_read_frame(&waiter),
		Poll::Ready(Ok(None))
	));
}

#[test]
#[cfg(feature = "async")]
#[cfg_attr(miri, ignore = "compresses a 32 MiB frame")]
fn batch_keeps_a_final_incompressible_frame_at_the_cap() {
	let payload = Bytes::from(mebibytes(32).concat());
	for mut group in [
		Info { start: 0 }.produce_untimed(),
		compressed_group(&cache::Pool::unbounded()),
	] {
		let compressed = group.compressed();
		let mut frames = vec![Frame::new(Timestamp::unscaled(0), Bytes::new()); 128];
		frames.push(Frame::new(Timestamp::unscaled(0), payload.clone()));
		group.write_batch(&frames).unwrap();
		let mut reader = group.consume().compressed().with_range(128..);
		let last = reader.read_frame().now_or_never().unwrap().unwrap().unwrap();
		if compressed {
			assert!(last.payload.len() as u64 > MAX_CACHE_BYTES);
		} else {
			assert!(last.payload == payload);
		}
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn batch_ingress_records_live_timing() {
	let registry = stats::Registry::new(stats::Config::new());
	let scope = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(crate::Path::from_static("root")))
		.ingress(crate::Path::from_static("demo"));
	let track = track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed(),
	)
	.with_stats(scope);
	let frame = |ms| Frame::new(Timestamp::from_millis(ms).unwrap(), b"x".as_slice());
	let mut first = track.create_empty(Info { start: 0 }).unwrap();
	first.write_batch(&[frame(0), frame(500)]).unwrap();
	first.finish().unwrap();
	kio::clock::sleep(std::time::Duration::from_secs(2)).await;
	// A rejected overlap counts as a regression, but only completed frames contribute drift.
	let mut overlap = track.create_empty(Info { start: 400 }).unwrap();
	assert!(overlap.write_batch(&[frame(400), frame(600)]).is_err());
	let mut second = track.create_empty(Info { start: 600 }).unwrap();
	second.write_batch(&[frame(600), frame(700)]).unwrap();
	second.finish().unwrap();
	let (_, _, traffic) = registry
		.snapshot()
		.traffic()
		.into_iter()
		.find(|(_, role, _)| *role == stats::Role::Subscriber)
		.unwrap();
	assert_eq!(traffic.drift.total(), 4);
	assert_eq!(traffic.stalls, 1);
	assert_eq!(traffic.timestamp_regressions, 1);
}
