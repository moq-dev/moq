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
	assert!(matches!(refused, Err(Error::Timestamp(_))), "{refused:?}");
	assert_eq!(group.frame_count(), 0);
	assert_eq!(group.handle().timestamp(), None);

	// Starts strictly increase, so an equal start is refused like a rewind.
	let tie = group.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), &b"x"[..]));
	assert!(matches!(tie, Err(Error::Timestamp(_))), "{tie:?}");
	group.put_at(1001, "x");
}

/// The one-shot write ends the group it appended rather than leaving it open.
#[test]
fn a_rewound_single_frame_group_is_aborted() {
	let mut producer = track_producer("test", Info::timed());
	append_at(&mut producer, 1000);
	let refused = producer.write_frame(Frame::new(Timestamp::from_millis(500).unwrap(), &b"x"[..]));
	assert!(matches!(refused, Err(Error::Timestamp(_))), "{refused:?}");
	// Aborted, so the track reclaims it at once.
	assert!(!producer.state.read().data.lookup.contains_key(&500));
}

/// Groups land out of key order, so a start is bounded from above as well as below.
#[test]
fn a_rewind_is_refused_whichever_group_lands_first() {
	let producer = track_producer("test", Info::timed());
	start_at_millis(&producer, 5, 1000).unwrap().finish().unwrap();
	assert!(matches!(start_at_millis(&producer, 3, 2000), Err(Error::Timestamp(_))));
	start_at_millis(&producer, 3, 500).unwrap().finish().unwrap();
	for millis in [400, 500, 1000] {
		assert!(matches!(
			start_at_millis(&producer, 4, millis),
			Err(Error::Timestamp(_))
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
	assert!(matches!(batched.write_frames(&mut frames), Err(Error::Timestamp(_))));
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
	assert!(matches!(refused, Some(Error::Timestamp(_))), "{refused:?}");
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
	assert!(matches!(refused, Err(Error::Timestamp(_))), "{refused:?}");
	delayed.put_at(1500, "x");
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
			Err(Error::Timestamp(_))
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
	assert!(matches!(start_at_millis(&producer, 1, 600), Err(Error::Timestamp(_))));
	start_at_millis(&producer, 1, 1500).unwrap().finish().unwrap();
}

/// On a time-keyed track a group's key proves its start, so one fetched again below the eviction
/// watermark still bounds the group below it, whether a publisher or a history handler brings it.
#[test]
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

/// A refused append names the lowest start the track still takes, so one retry at it lands.
#[test]
fn a_refused_append_names_the_lowest_start_left() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let frame = |millis| Frame::new(at(millis), &b"x"[..]);
	let refused = |producer: &Producer, millis| match producer.append_group(frame(millis)) {
		Err(Error::Timestamp(TimestampError::Start { start, newest, lowest })) => {
			assert_eq!(start, at(millis));
			(newest, lowest)
		}
		other => panic!("{millis}: {:?}", other.err()),
	};

	// A repeat, a rewind, and a start inside the newest group's frames.
	let producer = track_producer("test", Info::timed());
	producer.append_group(frame(5)).unwrap().finish().unwrap();
	let mut newest = producer.append_group(frame(10)).unwrap();
	assert_eq!(refused(&producer, 10), (Some(at(10)), at(11)));
	newest.write_frame(frame(20)).unwrap();
	for millis in [3, 10, 15, 20] {
		assert_eq!(refused(&producer, millis), (Some(at(10)), at(21)), "{millis}");
	}
	newest.finish_at(30).unwrap();
	assert_eq!(refused(&producer, 29), (Some(at(10)), at(30)));
	producer.append_group(frame(30)).unwrap().finish().unwrap();

	// A start skipped ahead is as final as a group, so the advice passes over it.
	producer.requests().skip_groups(31..50);
	assert_eq!(refused(&producer, 30), (Some(at(30)), at(50)));
	assert_eq!(
		producer.append_group(frame(30)).err().unwrap().to_string(),
		"a group can't start at 30ms, with the newest group at 30ms: stamp it at or after 50ms"
	);
	producer.append_group(frame(50)).unwrap().finish().unwrap();
}

/// The start a refusal prints lands when written back in nanoseconds, even when the track's tick is
/// no whole number of them.
#[test]
fn a_refusals_printed_start_lands_at_any_timescale() {
	let printed = |err: Error| {
		let message = err.to_string();
		let advice = message.rsplit(' ').next().unwrap().to_string();
		let digits = advice.trim_end_matches(|c: char| !c.is_ascii_digit());
		let unit = match &advice[digits.len()..] {
			"s" => 1_000_000_000,
			"ms" => 1_000_000,
			"µs" => 1_000,
			"ns" => 1,
			unit => panic!("{unit} in {message}"),
		};
		Timestamp::from_nanos(digits.parse::<u64>().unwrap() * unit).unwrap()
	};
	for scale in [1, 30, 1_000, 44_100, 48_000, 90_000, 1_000_000, 1_000_000_000] {
		let scale = Timescale::new(scale).unwrap();
		let producer = track_producer("test", Info::default().with_timescale(scale));
		let frame = |timestamp| Frame::new(timestamp, &b"x"[..]);
		producer
			.append_group(frame(Timestamp::new(1, scale).unwrap()))
			.unwrap()
			.finish()
			.unwrap();
		for tick in 1..50 {
			let repeat = producer.append_group(frame(Timestamp::new(tick, scale).unwrap()));
			let start = printed(repeat.err().unwrap());
			let group = producer
				.append_group(frame(start))
				.unwrap_or_else(|err| panic!("{scale:?}: {err}"));
			assert_eq!(group.start, tick + 1, "{scale:?}");
			group.finish().unwrap();
		}
	}
}

/// Every other mistake names what it broke, in the track's timescale.
#[test]
fn a_refused_timestamp_names_its_mistake() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let frame = |timestamp| Frame::new(timestamp, &b"x"[..]);
	let why = |err: Error| match err {
		Error::Timestamp(why) => why,
		err => panic!("{err:?}"),
	};
	let timed = track_producer("timed", Info::timed());
	let untimed = track_producer("untimed", Info::default());

	let err = timed.append_group(frame(Timestamp::unscaled(0))).err().unwrap();
	assert_eq!(why(err), TimestampError::Unscaled);
	let err = untimed.append_group(frame(at(0))).err().unwrap();
	assert_eq!(why(err), TimestampError::Untimed);
	let fine = track_producer("fine", Info::default().with_timescale(Timescale::NANO));
	let err = fine
		.append_group(frame(Timestamp::from_secs(1 << 60).unwrap()))
		.err()
		.unwrap();
	assert_eq!(why(err), TimestampError::Overflow);

	let mut group = timed.append_group(frame(at(10))).unwrap();
	group.write_frame(frame(at(15))).unwrap();
	assert_eq!(
		why(group.write_frame(frame(at(12))).unwrap_err()),
		TimestampError::Frame {
			timestamp: at(12),
			latest: at(15)
		}
	);
	timed.append_group(frame(at(20))).unwrap().finish().unwrap();
	assert_eq!(
		why(group.write_frame(frame(at(20))).unwrap_err()),
		TimestampError::Next {
			timestamp: at(20),
			next: at(20)
		}
	);
	assert_eq!(
		why(group.finish_at(14).err().unwrap()),
		TimestampError::End {
			end: at(14),
			latest: at(15)
		}
	);
	let mut group = untimed.append_group(frame(Timestamp::unscaled(3))).unwrap();
	assert_eq!(
		why(group.write_frame(frame(Timestamp::unscaled(4))).unwrap_err()),
		TimestampError::Key {
			timestamp: Timestamp::unscaled(4),
			key: Timestamp::unscaled(3)
		}
	);
}

/// A writer reads its own mistake, but the readers of the group it ended see the code a relay
/// would hand them: whichever side wrote it, they read the same error.
#[kio::test]
async fn a_group_ended_by_a_refused_timestamp_reads_as_its_wire_code() {
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let streamed = |group: group::Producer| {
		let timestamp = at(5);
		group.create_frame(frame::Info { size: 1, timestamp }).err()
	};
	let ended = |group: group::Producer| group.finish_at(5).err();
	for end in [&streamed as &dyn Fn(_) -> Option<Error>, &ended] {
		let producer = track_producer("test", Info::timed());
		let group = producer.append_group(Frame::new(at(10), &b"x"[..])).unwrap();
		let mut reader = group.consume();
		assert!(reader.read_frame().await.unwrap().is_some());
		assert!(matches!(end(group), Some(Error::Timestamp(_))));
		let read = reader.read_frame().await;
		assert!(
			matches!(read, Err(Error::Stream(StreamError::TimestampMismatch))),
			"{:?}",
			read.err()
		);
	}
}
