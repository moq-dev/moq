//! What a reader of a track sees, in the cases that the crate exists for.

use live_cases::{Cause, Cursor, End, Failure, Id, Next, Prev, Read, Refused, Tail, Times, TrackEnd};

const MIB: u32 = 1024 * 1024;

fn id(key: u64) -> Id {
	Id::new(key, Prev::Unknown).unwrap()
}

/// A track that isn't compressed, of 8 groups, whose slabs never run out.
fn plain() -> Tail {
	Tail::new(false, 8, 32 * MIB, 4096, 64).unwrap()
}

fn append(tail: &mut Tail, key: u64, bytes: &[u8]) {
	tail.append(key, key, bytes, None, None).unwrap();
}

/// The key of the next group, which has to be one.
fn group(next: Next) -> u64 {
	match next {
		Next::Group(id) => id.key(),
		_ => panic!("no group"),
	}
}

const COMPLETE: End = End::Complete { end_ts: None };

#[test]
fn a_late_group_comes_once() {
	let mut tail = plain();
	let mut early = Tail::reader(0, None);
	let mut late = Tail::reader(0, None);
	tail.open(id(11), 0, 1).unwrap();
	assert_eq!(group(tail.next_group(&mut early, 1)), 11);
	tail.open(Id::new(10, Prev::First).unwrap(), 0, 2).unwrap();
	append(&mut tail, 10, b"ten");
	assert_eq!(tail.live_key(), Some(11), "a late group isn't the live edge");
	// Whether a reader had the later one yet or not, it gets both, and each once.
	for reader in [&mut early, &mut late] {
		let mut keys = Vec::new();
		while let Next::Group(id) = tail.next_group(reader, 2) {
			keys.push(id.key());
		}
		assert_eq!(keys.iter().filter(|&&key| key == 10).count(), 1);
		assert!(matches!(tail.next_group(reader, 2), Next::Pending));
	}
	let mut cursor = Cursor::new(10, 0);
	assert_eq!(tail.next_frame(&mut cursor, 2, None).1, Some(&b"ten"[..]));
	assert!(matches!(tail.open(id(10), 0, 3), Err(Refused::Duplicate)));
	assert!(matches!(tail.open(id(11), 0, 3), Err(Refused::Duplicate)));
}

#[test]
fn a_group_older_than_the_window_is_late() {
	let mut tail = Tail::new(false, 2, MIB, 4096, 8).unwrap();
	for key in [5, 7, 9] {
		tail.open(id(key), 0, key).unwrap();
	}
	// Two fit, so 5 went.
	assert_eq!((tail.frames(5), tail.frames(7)), (None, Some((0, 0))));
	assert!(matches!(tail.open(id(5), 0, 10), Err(Refused::Late)));
	assert!(matches!(tail.open(id(4), 0, 10), Err(Refused::Late)));
	// 6 would be the oldest of a full window, and 8 isn't.
	assert!(matches!(tail.open(id(6), 0, 10), Err(Refused::Late)));
	tail.open(id(8), 0, 10).unwrap();
	assert_eq!((tail.frames(7), tail.live_key()), (None, Some(9)));
	// Whoever read none of this is told what it missed.
	let mut slow = Tail::reader(0, None);
	assert!(matches!(tail.next_group(&mut slow, 10), Next::Dropped { start: 0, end: 8 }));
	assert_eq!(group(tail.next_group(&mut slow, 10)), 9);
	assert_eq!(group(tail.next_group(&mut slow, 10)), 8);
	assert!(matches!(tail.next_group(&mut slow, 10), Next::Pending));
}

#[test]
fn no_group_comes_before_itself() {
	assert!(Id::new(4, Prev::Group(4)).is_none());
	assert!(Id::new(4, Prev::Group(5)).is_none());
	assert!(Id::new(0, Prev::Group(0)).is_none());
	assert!(Id::new(u64::MAX, Prev::Unknown).is_none());
	assert!(matches!(Id::new(4, Prev::Group(3)).unwrap().prev(), Prev::Group(3)));
}

/// One group that never ends, of three windows' worth of frames, as a log is.
#[test]
fn a_long_group_slides() {
	// Miri would take minutes for the real size.
	let (window, frame) = if cfg!(miri) { (32 * 1024, 1024) } else { (32 * MIB, MIB) };
	let mut tail = Tail::new(false, 4, window, frame, 40).unwrap();
	tail.open(id(0), 0, 0).unwrap();
	let mut fast = Cursor::new(0, 0);
	let mut slow = Cursor::new(0, 5);
	let mut oldest = 0;
	for index in 0..96_u64 {
		append(&mut tail, 0, &vec![index as u8; frame as usize]);
		let (read, bytes) = tail.next_frame(&mut fast, 0, None);
		assert!(matches!(read, Read::Frame { index: at, .. } if at == index), "whoever reads along misses nothing");
		assert!(bytes.unwrap().iter().all(|&it| it == index as u8));
		let (first, next) = tail.frames(0).unwrap();
		assert_eq!(next, index + 1);
		assert!(first == oldest || first == oldest + 1, "a frame of the same size takes the place of one");
		// Each weighs 128 bytes more than it has.
		assert!((next - first) * u64::from(frame + 128) <= u64::from(window));
		assert!(tail.in_use() <= 32, "what slid out is given back");
		oldest = first;
	}
	assert!(oldest > 60);
	let (read, bytes) = tail.next_frame(&mut slow, 0, None);
	assert_eq!((read, bytes), (Read::Evicted { first: Some(oldest) }, None));
	assert_eq!(slow.frame(), 5, "it stays where it was, to ask elsewhere from there");
	let mut again = Cursor::new(0, oldest);
	assert!(matches!(tail.next_frame(&mut again, 0, None).0, Read::Frame { index, .. } if index == oldest));
	assert!(!tail.is_whole(0));
	tail.end(0, COMPLETE).unwrap();
	assert!(!tail.is_whole(0), "a cache never gets a group without its start");
	tail.close();
	assert_eq!(tail.in_use(), 0);
}

/// A frame larger than the window still goes through, alone.
#[test]
fn a_frame_larger_than_the_window_stays_until_the_next() {
	let mut tail = Tail::new(false, 4, 100, 4096, 8).unwrap();
	tail.open(id(0), 0, 0).unwrap();
	append(&mut tail, 0, &[1; 3000]);
	assert_eq!(tail.frames(0), Some((0, 1)));
	append(&mut tail, 0, &[2; 3000]);
	assert_eq!(tail.frames(0), Some((1, 2)));
}

/// A reader that had the first frames from another source goes on here, whether the track is compressed or not.
#[test]
fn a_reader_goes_on_from_another_source() {
	for size in [None, Some(500)] {
		let mut tail = Tail::new(size.is_some(), 4, 1000, 4096, 8).unwrap();
		tail.open(id(3), 2, 0).unwrap();
		for index in 2..5 {
			tail.append(3, index, &[index as u8; 10], size, None).unwrap();
		}
		for start in 2..5 {
			let mut cursor = Cursor::new(3, start);
			for index in start..5 {
				let (read, bytes) = tail.next_frame(&mut cursor, 0, None);
				assert_eq!(read, Read::Frame { index, ts: index, inflated_size: size });
				assert_eq!(bytes, Some(&[index as u8; 10][..]));
			}
			assert_eq!(tail.next_frame(&mut cursor, 0, None).0, Read::Pending);
		}
		for start in 0..2 {
			let read = tail.next_frame(&mut Cursor::new(3, start), 0, None).0;
			assert_eq!(read, Read::Evicted { first: Some(2) });
		}
		tail.end(3, COMPLETE).unwrap();
		assert!(!tail.is_whole(3), "its first two are only elsewhere");
	}
}

/// Compressed bytes go through as they came. Only their size without compression is checked.
#[test]
fn compressed_frames_pass_through() {
	// The start of a raw DEFLATE stream with a sync flush, and what isn't one.
	let frames: [&[u8]; 3] = [&[0x4a, 0x4c, 0x4a, 0x06, 0, 0, 0, 0xff, 0xff], &[0xff; 200], &[]];
	let mut tail = Tail::new(true, 4, MIB, 64, 8).unwrap();
	tail.open(id(0), 0, 0).unwrap();
	for (index, bytes) in frames.iter().enumerate() {
		tail.append(0, 7, bytes, Some(3 + index as u32), Some(b"ext")).unwrap();
	}
	tail.append(0, 7, b"x", Some(32 * MIB), None).unwrap();
	let refused = |it| matches!(it, Err(Failure::Refused(Refused::Frame)));
	assert!(refused(tail.append(0, 7, b"x", None, None)), "a compressed frame says its size");
	assert!(refused(tail.append(0, 7, b"x", Some(32 * MIB + 1), None)), "a small frame can't grow without limit");
	assert_eq!(tail.frames(0), Some((0, 4)));
	for (index, bytes) in frames.iter().enumerate() {
		let index = index as u64;
		let mut found = Vec::new();
		for piece in 0.. {
			let Some(piece) = tail.piece(0, index, piece) else { break };
			found.extend_from_slice(piece);
		}
		assert_eq!(&found, bytes);
		assert_eq!(tail.ext(0, index), Some(&b"ext"[..]));
	}
	let mut plain = plain();
	plain.open(id(0), 0, 0).unwrap();
	assert!(refused(plain.append(0, 7, b"x", Some(1), None)), "a frame that isn't compressed has one size");
	assert_eq!(plain.in_use(), 0, "a frame that isn't taken gives its bytes back");
}

#[test]
fn a_reader_drops_what_a_later_group_made_old() {
	let mut tail = plain();
	for (key, now) in [(1, 0), (2, 10), (3, 100)] {
		tail.open(id(key), 0, now).unwrap();
		append(&mut tail, key, b"x");
	}
	// The second came at 10, so from then on the first has 50 more.
	let mut patient = Tail::reader(0, Some(50));
	assert_eq!(group(tail.next_group(&mut patient, 60)), 1);
	let mut hasty = Tail::reader(0, Some(50));
	assert!(matches!(tail.next_group(&mut hasty, 61), Next::Dropped { start: 1, end: 2 }));
	assert_eq!(group(tail.next_group(&mut hasty, 61)), 2);
	let mut cursor = Cursor::new(1, 0);
	assert!(matches!(tail.next_frame(&mut cursor, 60, Some(50)).0, Read::Frame { .. }));
	assert_eq!(tail.next_frame(&mut cursor, 61, Some(50)).0, Read::Stale);
	assert_eq!(tail.next_frame(&mut cursor, 61, None).0, Read::Pending, "another reader's limit is its own");
	// Nothing is later than the newest, so it never gets old.
	let mut none = Tail::reader(0, Some(0));
	let far = u64::MAX;
	assert!(matches!(tail.next_group(&mut none, far), Next::Dropped { start: 1, end: 2 }));
	assert!(matches!(tail.next_group(&mut none, far), Next::Dropped { start: 2, end: 3 }));
	assert_eq!(group(tail.next_group(&mut none, far)), 3);
	assert!(matches!(tail.next_frame(&mut Cursor::new(3, 0), far, Some(0)).0, Read::Frame { .. }));
	tail.trim(far, 0);
	assert_eq!((tail.live_key(), tail.frames(1), tail.frames(2)), (Some(3), None, None));
}

/// A group that was taken back is told to all, but there is none, so what came before it stays the live edge.
#[test]
fn a_skipped_group_is_never_the_newest() {
	let mut tail = Tail::new(false, 2, MIB, 4096, 8).unwrap();
	let mut times = Times::new(2, 4);
	tail.open(id(10), 0, 0).unwrap();
	times.open(id(10), 0, 0).unwrap();
	append(&mut tail, 10, b"x");
	tail.skip(id(11), 1).unwrap();
	times.skip(id(11), 1).unwrap();
	let far = u64::MAX;
	assert_eq!((tail.live_key(), tail.stale_at(10, 0), times.stale_at(10, 0)), (Some(10), None, None));
	assert!(matches!(tail.next_frame(&mut Cursor::new(10, 0), far, Some(0)).0, Read::Frame { .. }));
	tail.trim(far, 0);
	let mut reader = Tail::reader(0, Some(0));
	assert_eq!(group(tail.next_group(&mut reader, far)), 10);
	assert!(matches!(tail.next_group(&mut reader, far), Next::Skipped(id) if id.key() == 11));
	// There is room for two, and another skip can't push the live edge out.
	assert!(matches!(tail.skip(id(12), 2), Err(Refused::Full)));
	assert_eq!(tail.live_key(), Some(10));
	// A real one can, and then a skip has room again.
	tail.open(id(12), 0, 3).unwrap();
	assert_eq!((tail.live_key(), tail.frames(10)), (Some(12), None));
	tail.skip(id(13), 4).unwrap();
	assert_eq!(tail.live_key(), Some(12));
	// If the newest is taken back, the one before it is the newest again.
	let mut tail = plain();
	tail.open(id(1), 0, 0).unwrap();
	tail.open(id(2), 0, 5).unwrap();
	assert_eq!((tail.live_key(), tail.stale_at(1, 3)), (Some(2), Some(9)));
	tail.skip(id(2), 6).unwrap();
	assert_eq!((tail.live_key(), tail.stale_at(1, 3)), (Some(1), None));
}

/// Whoever had a group, or some of it, still has to hear that there never was one.
#[test]
fn a_reader_hears_of_a_skip_after_the_group() {
	let mut tail = plain();
	let mut times = Times::new(8, 4);
	tail.open(id(10), 0, 0).unwrap();
	times.open(id(10), 0, 0).unwrap();
	append(&mut tail, 10, b"x");
	tail.end(10, End::Incomplete(Cause::Truncated)).unwrap();
	times.end(10, End::Incomplete(Cause::Truncated)).unwrap();
	let mut early = Tail::reader(0, None);
	let mut timing = Times::reader(0, None);
	assert_eq!(group(tail.next_group(&mut early, 0)), 10);
	assert_eq!(group(times.next_group(&mut timing, 0)), 10);
	assert!(matches!(tail.next_group(&mut early, 0), Next::Pending));
	// It says what came before it now.
	let known = Id::new(10, Prev::Group(7)).unwrap();
	tail.skip(known, 1).unwrap();
	times.skip(known, 1).unwrap();
	let mut late = Tail::reader(0, None);
	for reader in [&mut early, &mut late] {
		let is_skipped = |next| matches!(next, Next::Skipped(id) if id.key() == 10 && matches!(id.prev(), Prev::Group(7)));
		assert!(is_skipped(tail.next_group(reader, 1)));
		assert!(matches!(tail.next_group(reader, 1), Next::Pending), "only once");
	}
	assert!(matches!(times.next_group(&mut timing, 1), Next::Skipped(id) if id.key() == 10));
	assert!(matches!(times.next_group(&mut timing, 1), Next::Pending));
	assert!(matches!(tail.skip(known, 2), Err(Refused::Closed)));
}

/// Nobody waits for a group that there will never be room for.
#[test]
fn a_group_below_a_full_ring_is_gone() {
	let mut tail = Tail::new(false, 2, MIB, 4096, 8).unwrap();
	let mut times = Times::new(2, 4);
	tail.open(id(7), 0, 0).unwrap();
	times.open(id(7), 0, 0).unwrap();
	let mut cursor = Cursor::new(6, 0);
	assert_eq!(tail.next_frame(&mut cursor, 0, None).0, Read::Pending, "it may still come");
	tail.open(id(9), 0, 0).unwrap();
	times.open(id(9), 0, 0).unwrap();
	assert!(matches!(tail.open(id(6), 0, 0), Err(Refused::Late)));
	assert_eq!(tail.next_frame(&mut cursor, 0, None).0, Read::Evicted { first: None });
	assert!(matches!(times.next_frame(&mut cursor, 0, None), live_cases::Time::Evicted { first: None }));
	let mut between = Cursor::new(8, 0);
	assert_eq!(tail.next_frame(&mut between, 0, None).0, Read::Pending, "7 would make room for it");
}

/// Whoever sleeps until `stale_at` finds the group stale then, and not a moment before.
#[test]
fn a_group_is_stale_from_when_it_says() {
	let mut tail = plain();
	let mut times = Times::new(8, 4);
	for (key, now) in [(1, 0), (2, 10), (3, 7)] {
		tail.open(id(key), 0, now).unwrap();
		times.open(id(key), 0, now).unwrap();
	}
	for (key, max_delay, expected) in [(1, 0, Some(8)), (1, 50, Some(58)), (2, 50, Some(58)), (3, 50, None), (4, 50, None)] {
		assert_eq!((tail.stale_at(key, max_delay), times.stale_at(key, max_delay)), (expected, expected));
		let Some(at) = expected else { continue };
		for (now, is_stale) in [(at - 1, false), (at, true)] {
			let read = tail.next_frame(&mut Cursor::new(key, 0), now, Some(max_delay)).0;
			assert_eq!(read, if is_stale { Read::Stale } else { Read::Pending });
			let time = times.next_frame(&mut Cursor::new(key, 0), now, Some(max_delay));
			assert_eq!(matches!(time, live_cases::Time::Stale), is_stale);
		}
	}
	assert_eq!(tail.stale_at(1, u64::MAX), None, "that is never");
}

/// A payload in many small pieces counts for them, and can't have too many.
#[test]
fn each_piece_counts() {
	// The slabs of the first track have 8 bytes, so its frames of 32 have pieces of 8 at most.
	for (size, kept) in [(8, 3), (4096, 4)] {
		let mut tail = Tail::new(false, 1, 4 * (32 + 128), size, 64).unwrap();
		tail.open(id(0), 0, 0).unwrap();
		for _ in 0..5 {
			append(&mut tail, 0, &[7; 32]);
		}
		assert_eq!(tail.frames(0), Some((5 - kept, 5)));
	}
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes")]
fn a_frame_has_only_so_many_pieces() {
	const MOST: usize = 1 + 65_536;
	let mut tail = Tail::new(false, 1, 1, 8, 70_000).unwrap();
	tail.open(id(0), 0, 0).unwrap();
	let bytes = vec![7; 8 * (MOST + 1)];
	assert!(matches!(tail.append(0, 0, &bytes, None, None), Err(Failure::NoRoom)));
	assert_eq!((tail.in_use(), tail.frames(0)), (0, Some((0, 0))), "it gives back what it had");
	append(&mut tail, 0, &bytes[8..]);
	assert!(tail.piece(0, 0, MOST - 1).is_some() && tail.piece(0, 0, MOST).is_none());
}

#[test]
fn each_group_ends_as_its_publisher_says() {
	let mut tail = plain();
	for key in 0..5 {
		tail.open(id(key), 0, key).unwrap();
		append(&mut tail, key, b"x");
	}
	let ends = [
		End::Complete { end_ts: Some(9) },
		End::Incomplete(Cause::Declared),
		End::Incomplete(Cause::Closed),
		End::Incomplete(Cause::Truncated),
	];
	for (key, end) in ends.into_iter().enumerate() {
		let key = key as u64;
		tail.end(key, end).unwrap();
		assert!(matches!(tail.end(key, end), Err(Refused::Closed)));
		assert!(matches!(tail.append(key, 0, b"y", None, None), Err(Failure::Refused(Refused::Closed))));
		let mut cursor = Cursor::new(key, 0);
		assert!(matches!(tail.next_frame(&mut cursor, 9, None).0, Read::Frame { .. }), "it stays readable");
		assert_eq!(tail.next_frame(&mut cursor, 9, None).0, Read::End(end));
	}
	// One that is complete can't be taken back. The others can, and so can one that never came.
	assert!(matches!(tail.skip(id(0), 9), Err(Refused::Closed)));
	for key in [1, 2, 3, 4, 6] {
		tail.skip(Id::new(key, Prev::Group(0)).unwrap(), 9).unwrap();
		assert_eq!(tail.next_frame(&mut Cursor::new(key, 0), 9, None).0, Read::Skipped);
		assert!(matches!(tail.open(id(key), 0, 9), Err(Refused::Duplicate)));
	}
	let mut reader = Tail::reader(0, None);
	assert_eq!(group(tail.next_group(&mut reader, 9)), 0);
	for key in [1, 2, 3, 4] {
		assert!(matches!(tail.next_group(&mut reader, 9), Next::Skipped(id) if id.key() == key));
	}
	assert!(
		matches!(tail.next_group(&mut reader, 9), Next::Skipped(id) if id.key() == 6 && matches!(id.prev(), Prev::Group(0)))
	);
	let end = TrackEnd { last_key: Some(6), end_ts: Some(77) };
	tail.finish(end).unwrap();
	assert!(matches!(tail.next_group(&mut reader, 9), Next::End(it) if it == end));
	assert!(matches!(tail.open(id(8), 0, 9), Err(Refused::Ended)));
	assert!(matches!(tail.finish(end), Err(Refused::Ended)));
	tail.close();
	assert!(matches!(tail.next_group(&mut reader, 9), Next::Closed));
	assert_eq!(tail.next_frame(&mut Cursor::new(0, 0), 9, None).0, Read::Evicted { first: None });
	assert_eq!(tail.in_use(), 0);
}

/// Whoever wants only the times has a ring of its own, which outlives the frames'.
#[test]
fn times_go_their_own_way() {
	let mut tail = plain();
	let mut times = Times::new(4, 3);
	let (reading, timing) = (tail.sit(), times.sit());
	let (seen, timed) = (tail.epoch(), times.epoch());
	assert!(tail.park(&reading, seen, 1) && times.park(&timing, timed, 2));
	times.open(id(0), 0, 0).unwrap();
	assert_eq!((tail.woken(), times.woken(), times.woken()), (None, Some(2), None));
	for index in 0..5 {
		times.append(0, index * 10).unwrap();
	}
	tail.close();
	let mut cursor = Cursor::new(0, 0);
	assert!(matches!(times.next_frame(&mut cursor, 0, None), live_cases::Time::Evicted { first: Some(2) }));
	let mut cursor = Cursor::new(0, 2);
	for index in 2..5 {
		let time = times.next_frame(&mut cursor, 0, None);
		assert!(matches!(time, live_cases::Time::Frame { index: at, delta } if at == index && delta == index * 10));
	}
	assert!(matches!(times.next_frame(&mut cursor, 0, None), live_cases::Time::Pending));
}

/// `last_offset` matches the exact linear `Places::place` recurrence across ties, backward timestamps,
/// sliding-window frame eviction (including evicting peak frames), and `u64::MAX` saturation.
#[test]
fn last_offset_matches_linear_oracle_across_ties_evictions_and_saturation() {
	let linear_oracle = |key: u64, held_ts: &[u64]| -> Option<u64> {
		let mut last: Option<u64> = None;
		for &ts in held_ts {
			let delta = ts.saturating_sub(key);
			last = Some(match last {
				Some(prev) => delta.max(prev.saturating_add(1)),
				None => delta,
			});
		}
		last
	};

	// Small window so frames slide out every few appends (~4 frames fit in 4*(64+128)=768 bytes).
	let mut tail = Tail::new(false, 4, 4 * (64 + 128), 4096, 64).unwrap();
	let key = 100;
	tail.open(id(key), 0, 0).unwrap();
	assert_eq!(tail.last_offset(key), None);

	let pattern: Vec<u64> = vec![
		// Initial ties at key
		100, 100, 100, 100,
		// Jump forward, then ties, then backward timestamps
		500, 500, 120, 100, 50,
		// Slide past the 500 peak so the peak is evicted from the window!
		110, 110, 110, 110, 110, 110,
		// Another spike followed by ties and lower values
		2000, 150, 150, 150, 150, 150, 150,
		// Rising faster than +1 per frame
		200, 210, 250, 251, 251, 251,
		// Saturation at u64::MAX
		u64::MAX, u64::MAX, 100, 100,
	];
	let mut all_ts = Vec::new();
	for (idx, ts) in pattern.into_iter().enumerate() {
		tail.append(key, ts, &[idx as u8; 64], None, None).unwrap();
		all_ts.push(ts);
		let (first, next) = tail.frames(key).unwrap();
		assert_eq!(next as usize, all_ts.len());
		let held = &all_ts[first as usize..next as usize];
		assert_eq!(
			tail.last_offset(key),
			linear_oracle(key, held),
			"mismatch at step {idx} (first={first}, next={next}, held={held:?})"
		);
	}

	// Also verify saturation reaches u64::MAX when key == 0 and ts == u64::MAX.
	tail.open(id(0), 0, 1).unwrap();
	tail.append(0, u64::MAX - 1, b"a", None, None).unwrap();
	assert_eq!(tail.last_offset(0), Some(u64::MAX - 1));
	tail.append(0, u64::MAX - 1, b"b", None, None).unwrap();
	assert_eq!(tail.last_offset(0), Some(u64::MAX));
	tail.append(0, 0, b"c", None, None).unwrap();
	assert_eq!(tail.last_offset(0), Some(u64::MAX));
	tail.close();
}

/// `stale_after` uses strict `> max_delay` (+1ns) and the earliest `arrived_at` across all non-skipped groups
/// strictly above `key`, even when groups arrive out of order or `key` has slid below a full ring.
#[test]
fn stale_after_uses_earliest_later_arrival_and_strict_delay() {
	// Ring holds 2 groups; groups 10 and 20 arrive out of order.
	let mut tail = Tail::new(false, 2, MIB, 4096, 8).unwrap();
	tail.open(id(10), 0, 100).unwrap();
	tail.open(id(20), 0, 50).unwrap();

	// Below-ring key 5 sees both 10 (at 100) and 20 (at 50); earliest arrival strictly above 5 is 50 -> 50 + 30 + 1 = 81.
	assert_eq!(tail.stale_after(5, 30), Some(81));
	// In-ring key 10 sees 20 (at 50) -> 50 + 30 + 1 = 81.
	assert_eq!(tail.stale_after(10, 30), Some(81));
	// Highest live key 20 has no later non-skipped group -> None.
	assert_eq!(tail.stale_after(20, 30), None);

	// A skipped group above 20 does not make 20 stale.
	let mut tail2 = plain();
	tail2.open(id(10), 0, 10).unwrap();
	tail2.skip(id(15), 20).unwrap();
	assert_eq!(tail2.stale_after(10, 5), None);
	// Out-of-order group 30 at t=100, then group 20 at t=40: group 10's deadline tightens to 40 + 5 + 1 = 46.
	tail2.open(id(30), 0, 100).unwrap();
	assert_eq!(tail2.stale_after(10, 5), Some(106));
	tail2.open(id(20), 0, 40).unwrap();
	assert_eq!(tail2.stale_after(10, 5), Some(46));
	// Exact boundary check against next_frame: at 45 it is NOT stale; at 46 it IS stale.
	assert_eq!(tail2.next_frame(&mut Cursor::new(10, 0), 45, Some(5)).0, Read::Pending);
	assert_eq!(tail2.next_frame(&mut Cursor::new(10, 0), 46, Some(5)).0, Read::Stale);
	tail.close();
	tail2.close();
}
