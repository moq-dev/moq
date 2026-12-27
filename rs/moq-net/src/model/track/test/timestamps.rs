//! The timestamps neighbouring groups allow a group to start at.

use super::*;

/// A rewound first frame is refused and leaves the group as it was, so the publisher can
/// still write a start at or after the group before it.
#[test]
fn an_appended_rewind_is_refused() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 1000);

	let mut group = producer.append_next().unwrap();
	let refused = group.write_frame(Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]));
	assert!(
		matches!(refused, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	assert_eq!(group.frame_count(), 0);
	assert_eq!(group.handle().timestamp(), None);

	// Starts strictly increase, so an equal start is refused like a rewind.
	let tie = group.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]));
	assert!(
		matches!(tie, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{tie:?}"
	);
	group
		.write_frame(Frame::new(Timestamp::from_millis(1001).unwrap(), &b"x"[..]))
		.unwrap();
}

/// The one-shot write ends the group it appended rather than leaving it open.
#[test]
fn a_rewound_single_frame_group_is_aborted() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 1000);
	let refused = producer.write_frame(Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]));
	assert!(
		matches!(refused, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	// Aborted, so the track reclaims it at once.
	assert!(!producer.state.read().data.lookup.contains_key(&500));
}

/// Groups land out of key order, so a start is bounded from above as well as below.
#[test]
fn a_rewind_is_refused_whichever_group_lands_first() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 5, 1000).unwrap().finish().unwrap();
	assert!(matches!(
		start_at_millis(&producer, 3, 2000),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	start_at_millis(&producer, 3, 500).unwrap().finish().unwrap();
	for millis in [400, 500, 1000] {
		assert!(matches!(
			start_at_millis(&producer, 4, millis),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
	}
	start_at_millis(&producer, 4, 800).unwrap().finish().unwrap();
}

/// The batched and streamed writes check frame 0 the same way, before writing anything.
#[test]
fn every_write_path_refuses_a_rewind() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 1000);
	let rewound = Timestamp::from_millis(500).unwrap();

	let mut batched = producer.append_next().unwrap();
	let mut frames = frame::Buffer::<4>::new();
	frames
		.push(frame::Frame::new(rewound, bytes::Bytes::from_static(b"x")))
		.unwrap();
	assert!(matches!(
		batched.write_frames(&mut frames),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	assert_eq!(frames.len(), 1, "the batch is left to retry");
	assert_eq!(batched.frame_count(), 0);

	let streamed = producer.append_next().unwrap();
	let handle = streamed.handle();
	let refused = streamed
		.create_frame(frame::Info {
			size: 1,
			timestamp: rewound,
		})
		.err();
	assert!(
		matches!(refused, Some(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	assert_eq!(handle.frame_count(), 0);
	assert!(handle.is_aborted(), "a refused frame aborts its group");
}

/// A start inside a neighbor's span, appended or created, is refused before the call records
/// anything: no group lands, the newest key stays put, and an append skips nothing below it,
/// so the starts between the spans stay open to create.
#[test]
fn a_refused_start_leaves_the_track_as_it_was() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let frame = |millis| Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]);
	producer.append_group(frame(10)).unwrap().finish().unwrap();
	// Created ahead of the appends, running to 40 ms: its span is [30, 41).
	let mut ahead = requests.create_group(frame(30)).unwrap();
	ahead.write_frame(frame(40)).unwrap();
	let snapshot = || {
		let state = producer.state.read();
		let c = &state.data;
		(
			c.max_key,
			c.production.appended,
			c.lookup.keys().copied().collect::<Vec<_>>(),
		)
	};
	let before = snapshot();

	for refused in [producer.append_group(frame(35)), requests.create_group(frame(35))] {
		assert!(refused.is_err());
	}
	assert_eq!(snapshot(), before);
	requests.create_group(frame(20)).unwrap().finish().unwrap();
	producer.append_group(frame(41)).unwrap().finish().unwrap();
}

/// A frame of a lower group at or past a higher group's start, and an end past it, are
/// refused on every write path: spans never overlap, whichever group lands first.
#[test]
fn a_lower_group_stays_below_a_higher_start() {
	let producer = track_producer("test", Info::timed());
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let mut lower = producer.append_group(Frame::new(at(10), &b"x"[..])).unwrap();
	producer
		.append_group(Frame::new(at(20), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();

	let refused = lower.write_frame(Frame::new(at(20), &b"x"[..]));
	assert!(refused.is_err());
	let mut frames = frame::Buffer::<4>::new();
	for millis in [15, 25] {
		frames
			.push(frame::Frame::new(at(millis), bytes::Bytes::from_static(b"x")))
			.unwrap();
	}
	assert!(lower.write_frames(&mut frames).is_err());
	assert_eq!(frames.len(), 2, "the batch is left to retry");
	lower.write_frame(Frame::new(at(19), &b"x"[..])).unwrap();
	let handle = lower.handle();
	assert!(handle.check_end(21).is_err());
	assert!(
		lower
			.create_frame(frame::Info {
				size: 1,
				timestamp: at(20)
			})
			.is_err()
	);
	assert!(handle.is_aborted(), "a refused streamed frame aborts its group");

	// The end of a finished group bounds the next start, and the end at a start is adjacent.
	let mut next = producer.append_group(Frame::new(at(30), &b"x"[..])).unwrap();
	next.write_frame(Frame::new(at(35), &b"x"[..])).unwrap();
	next.finish_at(50).unwrap();
	for millis in [36, 49] {
		assert!(producer.append_group(Frame::new(at(millis), &b"x"[..])).is_err());
	}
	producer
		.append_group(Frame::new(at(50), &b"x"[..]))
		.unwrap()
		.finish()
		.unwrap();
}

/// Eviction is not a key prefix: a group stamped after its predecessor was evicted
/// is still held above it, though an older group survives below.
#[test]
fn an_evicted_predecessor_still_bounds_a_delayed_stamp() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 0, 0).unwrap().finish().unwrap();
	start_at_millis(&producer, 1, 1000).unwrap().finish().unwrap();
	let mut delayed = producer.create_empty(group::Info { start: 2 }).unwrap();
	evict(&producer, 1);

	let refused = delayed.write_frame(Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]));
	assert!(
		matches!(refused, Err(Error::Stream(StreamError::TimestampMismatch))),
		"{refused:?}"
	);
	delayed
		.write_frame(Frame::new(Timestamp::from_millis(1500).unwrap(), &b"x"[..]))
		.unwrap();
}

/// A group at or below the eviction watermark is checked against what survives, and
/// otherwise accepted unverified: it bounds no later group, so a refetch of evicted
/// history is never refused on its account, and it drives no media-time expiry.
#[test]
fn a_late_group_below_the_watermark_is_unverified() {
	let producer = track_producer("test", Info::timed());
	for (key, millis) in [(0, 1000), (1, 2000), (2, 3000), (3, 4000)] {
		start_at_millis(&producer, key, millis).unwrap().finish().unwrap();
	}
	evict(&producer, 1);
	evict(&producer, 2);

	// Below the surviving group 0, or above the watermark at group 2.
	for millis in [500, 3500] {
		assert!(matches!(
			start_at_millis(&producer, 1, millis),
			Err(Error::Stream(StreamError::TimestampMismatch))
		));
	}
	let late = start_at_millis(&producer, 1, 2900).unwrap();
	assert_eq!(
		late.handle().timestamp(),
		None,
		"a late group drives no media-time expiry"
	);

	// Group 2 really started before late group 1 claimed to.
	start_at_millis(&producer, 2, 2500).unwrap().finish().unwrap();
}

/// Subscribers may have seen an aborted group's start, so a replacement at its key
/// leaves that start as the watermark, and no later group can start before it.
#[test]
fn a_replaced_aborted_group_still_bounds_later_ones() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 0, 1000)
		.unwrap()
		.handle()
		.abort(Error::Stream(StreamError::Cancel))
		.unwrap();
	let replacement = start_at_millis(&producer, 0, 500).unwrap();
	assert_eq!(
		replacement.handle().timestamp(),
		None,
		"a late replacement is unverified"
	);
	assert!(matches!(
		start_at_millis(&producer, 1, 600),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
	start_at_millis(&producer, 1, 1500).unwrap().finish().unwrap();
}

/// On a time-keyed track a group's key proves its start, so one fetched again below the eviction
/// watermark still bounds the group below it, whether a publisher or a history handler brings it.
#[test]
#[cfg(feature = "async")]
fn a_refetched_group_at_its_key_bounds_the_one_below() {
	const AGED: [u64; 3] = [0, 10_000, 20_000];
	let stale = |producer: &Producer| {
		let state = producer.state.read();
		let edge = state.drift_edge(&Servable::ALL);
		AGED.map(|key| state.is_stale(key, &edge, Duration::from_secs(100)))
	};
	for sequenced in [false, true] {
		for backfill in [false, true] {
			for replace in [false, true] {
				let case = format!("sequenced={sequenced}, backfill={backfill}, replace={replace}");
				let producer = track_producer("test", Info::timed());
				if sequenced {
					producer.starts_at_keys();
				}
				for key in AGED.into_iter().chain([1_000_000, 1_020_000]) {
					write_group(&producer, key);
				}
				assert_eq!(stale(&producer), [true, true, false], "{case}: before");
				for key in AGED {
					// Gone without the departure that would bound the group below in its place.
					if replace {
						let group = producer.state.read().cached_handle(key).unwrap();
						let _ = group.abort(Error::Stream(StreamError::Cancel));
					}
					producer.modify().unwrap().uncache(key);
				}
				for key in AGED {
					if backfill {
						fetch_group(&producer, key).finish().unwrap();
					} else {
						write_group(&producer, key);
					}
				}
				// Sequence numbers prove nothing, so there the reach runs on to 1000000.
				let want = [!sequenced, !sequenced, false];
				assert_eq!(stale(&producer), want, "{case}: refetched");
			}
		}
	}
}

/// A fetched copy its reader abandons proved its start all the same.
#[test]
#[cfg(feature = "async")]
fn an_abandoned_refetch_still_bounds_the_group_below() {
	let producer = track_producer("test", Info::timed());
	write_group(&producer, 0);
	write_group(&producer, 1_000_000);
	drop(fetch_group(&producer, 10_000));
	let state = producer.state.read();
	assert!(state.cached_handle(10_000).is_none_or(|group| group.is_aborted()));
	let edge = state.drift_edge(&Servable::ALL);
	assert!(state.is_stale(0, &edge, Duration::from_secs(990)));
	assert!(!state.is_stale(0, &edge, Duration::from_secs(991)));
}
