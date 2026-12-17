use super::*;

#[test]
fn activating_shared_content_transfers_payload_without_recording_it_twice() {
	let pool = cache::Pool::unbounded();
	let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let mut delivery = account.charge();
	delivery.add(8);
	let before = pool.used();
	account.take_written();
	let content = FrameBuf::from_payload(Bytes::from_static(b"abcdefgh").into());
	content.bill_content(delivery.transfer(8));
	assert_eq!(content.content_size(), 8 + FrameBuf::CONTENT_HEAP as u64);
	assert_eq!(pool.used(), before + FrameBuf::CONTENT_HEAP as u64);
	assert_eq!(
		account.take_written(),
		FrameBuf::CONTENT_HEAP as u64,
		"old payload is not a new write"
	);
	delivery.add(8);
	account.take_written();
	content.bill_content(delivery.transfer(8));
	assert_eq!(
		account.take_written(),
		0,
		"an already-canonical owner records no second write"
	);
	assert_eq!(pool.used(), before + FrameBuf::CONTENT_HEAP as u64);
	delivery.clear();
	assert_eq!(pool.used(), content.content_size());
	drop(content);
	assert_eq!(pool.used(), 0);
}

#[test]
fn canonical_content_keeps_each_delivery_progress_independent() {
	let a = FrameBuf::growing(8);
	let b = a.fork();
	let b_reader = b.clone();
	a.append(b"abcd").unwrap();
	let early = a.slice(0, 4);
	b.append(b"ab").unwrap();
	b.append(b"cdef").unwrap();
	assert_eq!((a.written(Ordering::Acquire), b.written(Ordering::Acquire)), (4, 6));
	assert_eq!(
		b_reader.written(Ordering::Acquire),
		6,
		"clones follow their own delivery"
	);
	a.append(b"efgh").unwrap();
	assert_eq!(
		b.written(Ordering::Acquire),
		6,
		"another producer's completion credits no bytes"
	);
	assert_eq!(b.shared_written(Ordering::Acquire), 8);
	assert_eq!(b.allocated(), 8, "the overlapping payload is stored once");
	b.append(b"gh").unwrap();
	assert_eq!(early, b"abcd".as_slice());
	let (left, right) = (a.freeze().contiguous(0), b.freeze().contiguous(0));
	assert_eq!(left, b"abcdefgh".as_slice());
	assert_eq!(left.as_ptr(), right.as_ptr());
	eprintln!(
		"canonical frame metadata: content={}B, view={}B",
		FrameBuf::CONTENT_HEAP,
		FrameBuf::VIEW_HEAP
	);
}

/// A disagreement late in the overlap cannot publish an otherwise new suffix.
#[test]
fn a_conflicting_delivery_leaves_shared_content_and_progress_unchanged() {
	let size = SEGMENT + 8;
	let payload = pattern(0, size);
	let a = FrameBuf::growing(size);
	a.append(&payload[..SEGMENT + 4]).unwrap();
	let b = a.fork();
	b.append(&payload[..SEGMENT - 2]).unwrap();
	let allocated = a.allocated();
	let mut conflict = payload[SEGMENT - 2..].to_vec();
	conflict[3] ^= 1;
	assert!(matches!(b.append(&conflict), Err(Error::ProtocolViolation)));
	assert_eq!(b.written(Ordering::Acquire), SEGMENT - 2);
	assert_eq!(a.shared_written(Ordering::Acquire), SEGMENT + 4);
	assert_eq!(a.allocated(), allocated);
	a.append(&payload[SEGMENT + 4..]).unwrap();
	assert_eq!(a.freeze().contiguous(0), payload, "the valid delivery remains usable");
	assert!(matches!(b.append(&vec![0; size]), Err(Error::WrongSize)));
	assert_eq!(b.written(Ordering::Acquire), SEGMENT - 2);
}

#[test]
fn a_complete_chain_replays_without_copying_or_readmitting_it() {
	let payload = Payload::Chain(Chain {
		segments: Arc::from([Bytes::from(vec![1; SEGMENT]), Bytes::from_static(b"tail")]),
		start: 0,
	});
	let canonical = FrameBuf::from_payload(payload.clone());
	let copy = canonical.fork();
	assert_eq!(copy.written(Ordering::Acquire), 0);
	assert!(copy.admit(&Budget::new(0)).is_none());
	let mut at = 0;
	while at < payload.len() {
		let chunk = payload.chunk_at(at);
		copy.append(&chunk).unwrap();
		at += chunk.len();
	}
	let (Payload::Chain(original), Payload::Chain(replayed)) = (&payload, copy.freeze()) else {
		panic!("the chain stays segmented");
	};
	assert!(Arc::ptr_eq(&original.segments, &replayed.segments));
	assert_eq!(copy.allocated(), payload.len());
}

#[test]
fn simultaneous_deliveries_publish_one_segmented_payload() {
	const SIZE: usize = 2 * SEGMENT + 37;
	const ROUNDS: usize = 12;
	let payload = pattern(0, SIZE);
	for grow in [false, true] {
		let a = FrameBuf::with_growth(SIZE, grow);
		let b = a.fork();
		let barrier = std::sync::Barrier::new(2);
		std::thread::scope(|scope| {
			for (buf, chunk) in [(&a, SIZE.div_ceil(7)), (&b, SIZE.div_ceil(11))] {
				let (payload, barrier) = (&payload, &barrier);
				scope.spawn(move || {
					let mut at = 0;
					for round in 0..ROUNDS {
						barrier.wait();
						let end = ((round + 1) * chunk).min(SIZE);
						buf.append(&payload[at..end]).unwrap();
						assert_eq!(buf.written(Ordering::Acquire), end);
						at = end;
						barrier.wait();
					}
				});
			}
		});
		let (Payload::Chain(left), Payload::Chain(right)) = (a.freeze(), b.freeze()) else {
			panic!("chunked content stays segmented");
		};
		assert!(
			Arc::ptr_eq(&left.segments, &right.segments),
			"even the segment list is shared"
		);
		assert_eq!(a.allocated(), SIZE);
		assert_eq!(Payload::Chain(left).contiguous(0), payload);
	}
}

#[test]
fn admission_ends_with_active_producers_not_cached_views() {
	let budget = Budget::new(SEGMENT);
	let (a, a_active) = FrameBuf::admitted(SEGMENT + 1, &budget);
	let b = a.fork();
	let b_active = b.admit(&budget).unwrap();
	assert!(
		budget.reserve(1).is_none(),
		"the second producer shares the first's reservation"
	);
	a.append(&vec![7; SEGMENT + 1]).unwrap();
	let replay = a.fork();
	assert!(
		replay.admit(&budget).is_none(),
		"complete content reserves nothing on replay"
	);
	a.release(a_active.unwrap());
	assert!(
		budget.reserve(1).is_none(),
		"another active delivery owns the same reservation"
	);
	b.release(b_active);
	let returned = budget.reserve(SEGMENT).expect("cached views keep no admission alive");
	assert_eq!(b.written(Ordering::Acquire), 0);
	assert_eq!(replay.written(Ordering::Acquire), 0);
	drop(returned);
}

/// The creator writes and ends alone without the publication, and a delivery that
/// attaches later still shares its reservation.
#[test]
fn a_creator_alone_publishes_and_releases_without_attaching() {
	let budget = Budget::new(8);
	let (a, active) = FrameBuf::admitted(8, &budget);
	assert!(budget.reserve(1).is_none(), "the creator reserved its frame");
	a.append(b"abcd").unwrap();
	assert_eq!(a.shared_written(Ordering::Acquire), 4);
	a.release(active.unwrap());
	assert!(!a.content.attached.load(Ordering::Relaxed));
	drop(budget.reserve(8).expect("the creator's reservation returned"));

	let (a, active) = FrameBuf::admitted(8, &budget);
	a.append(b"abcd").unwrap();
	let b = a.fork();
	let copy = b.admit(&budget).unwrap();
	assert!(budget.reserve(1).is_none(), "the attached copy shares the reservation");
	b.release(copy);
	assert!(
		budget.reserve(1).is_none(),
		"the attached creator still holds its reservation"
	);
	a.append(b"efgh").unwrap();
	assert!(matches!(b.append(b"abcdefgx"), Err(Error::ProtocolViolation)));
	a.release(active.unwrap());
	drop(budget.reserve(8).expect("the last producer returned it"));
}

/// A delivery attaching while the creator streams without the lock never overlaps a
/// write in flight: both see one payload, and a mismatch is still caught.
#[test]
fn a_delivery_attaching_mid_write_publishes_one_payload() {
	const SIZE: usize = SEGMENT + 4093;
	// Keep both deliveries crossing the segment boundary without interpreting
	// thousands of small appends on every scheduler seed.
	let (creator_chunk, fork_chunk, attach_after) = if cfg!(miri) { (4093, 8191, 2) } else { (97, 1021, 64) };
	// Repeating one period spares Miri a fill it would step through byte by byte,
	// half this test's time there.
	let mut payload = (0..251).collect::<Vec<u8>>().repeat(SIZE.div_ceil(251));
	payload.truncate(SIZE);
	for grow in [false, true] {
		let budget = Budget::new(if grow { 0 } else { SEGMENT });
		let (a, active) = FrameBuf::admitted(SIZE, &budget);
		let attached = std::sync::Barrier::new(2);
		std::thread::scope(|scope| {
			scope.spawn(|| {
				for chunk in payload.chunks(creator_chunk) {
					a.append(chunk).unwrap();
					if a.written(Ordering::Relaxed) == creator_chunk * attach_after {
						attached.wait();
					}
				}
			});
			attached.wait();
			let b = a.fork();
			for chunk in payload.chunks(fork_chunk) {
				b.append(chunk).unwrap();
			}
			assert_eq!(b.written(Ordering::Acquire), SIZE);
		});
		a.release(active.unwrap());
		assert_eq!(a.freeze().contiguous(0), payload);
		assert_eq!(a.allocated(), SIZE);
	}
}

#[test]
fn unadmitted_deliveries_share_the_same_growing_frame() {
	let budget = Budget::new(0);
	let a = FrameBuf::new(SEGMENT);
	let b = a.fork();
	let _left = a.admit(&budget).unwrap();
	let _right = b.admit(&budget).unwrap();
	assert!(!a.reserved());
	a.append(b"a").unwrap();
	assert_eq!(a.allocated(), 1, "failed admission grows only with received bytes");
	b.append(b"ab").unwrap();
	assert_eq!(a.allocated(), 2);
	assert_eq!((a.written(Ordering::Acquire), b.written(Ordering::Acquire)), (1, 2));
}

#[test]
fn canonical_and_delivery_charges_follow_their_last_owners() {
	let pool = cache::Pool::unbounded();
	let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let charge = account.charge();
	let baseline = pool.used();
	let a = FrameBuf::growing(8);
	let active = a.admit(&Budget::new(0)).unwrap();
	a.append(b"abcd").unwrap();
	assert_eq!(pool.used(), baseline, "the content has not attached its account yet");
	// The storage the first bytes allocated, besides the bytes themselves.
	let storage = a.content.storage_heap() as u64;
	a.bill_content(charge.extra());
	a.bill_view(charge.extra());
	assert_eq!(
		pool.used(),
		baseline + FrameBuf::CONTENT_HEAP as u64 + storage + 4,
		"the creating delivery's progress is billed with its content"
	);
	let b = a.fork();
	b.bill_content(charge.extra());
	b.bill_view(charge.extra());
	let reader = b.clone();
	reader.bill_view(charge.extra());
	let metadata = (FrameBuf::CONTENT_HEAP + FrameBuf::VIEW_HEAP) as u64 + storage;
	assert_eq!(
		pool.used(),
		baseline + metadata + 4,
		"late attachment and clones charge once"
	);
	b.append(b"abcdef").unwrap();
	assert_eq!(
		pool.used(),
		baseline + metadata + 6,
		"overlap contributes only two new bytes"
	);
	a.append(b"efgh").unwrap();
	// Completing a chained frame seals its segment into a list.
	let metadata = metadata + a.content.storage_heap() as u64 - storage;
	assert_eq!(pool.used(), baseline + metadata + 8);
	a.release(active);
	drop(a);
	assert_eq!(pool.used(), baseline + metadata + 8, "the fork still holds the content");
	drop(b);
	assert_eq!(
		pool.used(),
		baseline + metadata + 8,
		"the streaming clone owns its view and content"
	);
	drop(reader);
	assert_eq!(pool.used(), baseline, "all intrinsic charges release with content");
}

#[test]
fn admission_allocates_nothing_and_completed_payload_needs_none() {
	let pool = cache::Pool::unbounded();
	let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
	let charge = account.charge();
	let baseline = pool.used();
	let a = FrameBuf::new(8);
	a.bill_content(charge.extra());
	a.bill_view(charge.extra());
	let metadata = FrameBuf::CONTENT_HEAP as u64;
	assert_eq!(pool.used(), baseline + metadata);
	let budget = Budget::new(0);
	let first = a.admit(&budget).unwrap();
	let copy = a.fork();
	let second = copy.admit(&budget).unwrap();
	assert_eq!(
		pool.used(),
		baseline + metadata,
		"an admission lives in its content, allocating nothing"
	);
	a.release(first);
	copy.release(second);
	let resumed = a.admit(&budget).unwrap();
	assert_eq!(
		pool.used(),
		baseline + metadata,
		"a renewed admission allocates nothing either"
	);
	a.append(b"abcdefgh").unwrap();
	assert_eq!(a.content_size(), (FrameBuf::CONTENT_HEAP + 8) as u64);
	assert_eq!(a.view_size(), 0, "the creating delivery's view is part of its content");
	assert_eq!(copy.view_size(), 0, "a fork starts without a delivery charge");
	a.release(resumed);
	drop(a);
	drop(copy);
	assert_eq!(pool.used(), baseline);

	let payload = Bytes::from_static(b"complete");
	let complete = FrameBuf::from_payload(payload.clone().into());
	complete.bill_content(charge.extra());
	complete.bill_view(charge.extra());
	assert!(complete.admit(&budget).is_none());
	assert_eq!(complete.content_size(), (FrameBuf::CONTENT_HEAP + payload.len()) as u64);
	assert_eq!(pool.used(), baseline + metadata + payload.len() as u64);
	assert_eq!(complete.freeze().contiguous(0).as_ptr(), payload.as_ptr());
	drop(complete);
	assert_eq!(pool.used(), baseline);
}

/// Each reallocation leaves the slices already handed out intact, and the last
/// segment is exactly the frame, so the payload freezes without another copy.
#[test]
fn growing_buffer_keeps_handed_out_slices() {
	let buf = FrameBuf::growing(10);
	buf.append(b"abc").unwrap();
	assert_eq!(buf.allocated(), 3);
	let early = buf.slice(0, 3);

	buf.append(b"defg").unwrap();
	assert_eq!(buf.allocated(), 7);
	buf.append(b"hij").unwrap();
	assert_eq!(buf.allocated(), 10, "doubling stops at the declared size");

	assert_eq!(early, &b"abc"[..]);
	assert_eq!(buf.slice(3, 7), &b"defg"[..]);
	assert_eq!(buf.freeze().contiguous(0), &b"abcdefghij"[..]);
}

/// A reader on another thread slicing while the writer reallocates only ever sees
/// the bytes that were written.
#[test]
fn growing_buffer_reads_across_threads() {
	const SIZE: usize = 256 * 1024;
	let buf = FrameBuf::growing(SIZE);
	let reader = std::thread::spawn({
		let buf = buf.clone();
		move || {
			let mut read = 0;
			while read < SIZE {
				let written = buf.written(Ordering::Acquire);
				let chunk = buf.slice(read, written);
				for (i, byte) in chunk.iter().enumerate() {
					assert_eq!(*byte, ((read + i) % 251) as u8);
				}
				read = written;
				std::thread::yield_now();
			}
		}
	});

	let payload = pattern(0, SIZE);
	for chunk in payload.chunks(1000) {
		buf.append(chunk).unwrap();
	}
	reader.join().unwrap();
	assert_eq!(buf.freeze().contiguous(0), payload);
}

/// The segment a buffer is writing into, wherever its storage keeps it.
#[cfg(feature = "unsafe")]
fn open_segment(buf: &FrameBuf) -> Weak<Segment> {
	let segment = match buf.content.storage.get() {
		Some(FrameStorage::Fixed { segment, .. }) => segment.clone(),
		Some(FrameStorage::Growing(open)) => open.lock().unwrap().segment.clone(),
		Some(FrameStorage::Chain(segments)) => segments.lock().unwrap().open.as_ref().unwrap().segment.clone(),
		_ => panic!("no segment is being written"),
	};
	Arc::downgrade(&segment)
}

/// Readers reading up to the same published length share one owner of its segment, so
/// a read allocates per publication rather than per reader. Growth drops that owner,
/// so the old segment lives only as long as the slices already cut from it.
#[cfg(feature = "unsafe")]
#[test]
fn readers_share_one_owner_per_publication() {
	for (size, grow) in [(16, false), (16, true), (SEGMENT + 16, false), (SEGMENT + 16, true)] {
		let case = format!("size={size} grow={grow}");
		let buf = FrameBuf::with_growth(size, grow);
		buf.append(b"abcd").unwrap();
		let segment = open_segment(&buf);
		let first: Vec<Bytes> = (0..8).map(|_| buf.slice(0, 4)).collect();
		assert!(first.iter().all(|slice| slice == &b"abcd"[..]), "{case}");
		// A reader behind the published length shares the owner too.
		assert_eq!(buf.slice(1, 3), &b"bc"[..], "{case}");
		// The storage's reference and the readers' one owner.
		assert_eq!(segment.strong_count(), 2, "{case}");

		buf.append(b"efgh").unwrap();
		let second: Vec<Bytes> = (0..8).map(|_| buf.slice(4, 8)).collect();
		assert!(second.iter().all(|slice| slice == &b"efgh"[..]), "{case}");
		if grow {
			assert!(!open_segment(&buf).ptr_eq(&segment), "{case}: outgrew its segment");
			// Only the owner the first readers hold.
			assert_eq!(segment.strong_count(), 1, "{case}");
			drop(first);
			assert_eq!(segment.strong_count(), 0, "{case}");
		} else {
			// The storage's, the first readers' owner, and the second readers' owner.
			assert_eq!(segment.strong_count(), 3, "{case}");
		}
	}
}

/// A frame larger than a segment allocates only the segment being written, whatever it
/// declared, and seals each at the same fixed boundary. Reads never cross one, and a
/// whole read copies the chain into one buffer.
#[test]
fn chain_allocates_a_segment_at_a_time() {
	const SIZE: usize = 2 * SEGMENT + 100;
	// Straddles every segment boundary.
	const CHUNK: usize = 300_000;
	let payload = pattern(0, SIZE);

	for grow in [false, true] {
		let buf = FrameBuf::with_growth(SIZE, grow);
		let mut read = 0;
		for chunk in payload.chunks(CHUNK) {
			buf.append(chunk).unwrap();
			let written = buf.written(Ordering::Acquire);
			let ahead = written.next_multiple_of(SEGMENT).min(SIZE);
			assert!(
				buf.allocated() <= ahead,
				"grow={grow}: {} past {written}",
				buf.allocated()
			);

			while read < written {
				let slice = buf.slice(read, written);
				assert_eq!(slice, payload[read..read + slice.len()]);
				assert!(
					read / SEGMENT == (read + slice.len() - 1) / SEGMENT,
					"a read crossed a segment"
				);
				read += slice.len();
			}
		}

		let Payload::Chain(chain) = buf.freeze() else {
			panic!("grow={grow}: a frame past one segment is a chain");
		};
		let lens: Vec<usize> = chain.segments.iter().map(Bytes::len).collect();
		assert_eq!(lens, [SEGMENT, SEGMENT, 100]);
		assert_eq!(buf.freeze().contiguous(0), payload);
		assert_eq!(buf.freeze().contiguous(SEGMENT + 1), payload[SEGMENT + 1..]);
	}
}

/// A chain read as a [`Buf`] hands out each segment without a copy and advances only
/// its own view.
#[test]
fn chain_reads_as_a_buf() {
	let first = Bytes::from(vec![1u8; SEGMENT]);
	let stored = Payload::Chain(Chain {
		segments: Arc::from([first.clone(), Bytes::from_static(b"tail")]),
		start: 0,
	});

	let mut view = stored.clone();
	assert_eq!(view.chunk().len(), SEGMENT);
	let head = view.copy_to_bytes(SEGMENT - 1);
	assert_eq!(head.as_ptr(), first.as_ptr(), "a read within a segment copied");
	assert_eq!(view.copy_to_bytes(3), &[1, b't', b'a'][..], "a read across segments");
	assert_eq!(view.chunk(), b"il");
	assert_eq!(view.remaining(), 2);
	assert_eq!(stored.len(), SEGMENT + 4, "the stored payload never moved");
}

/// A reservation holds its bytes until it drops, and a request larger than what
/// remains takes nothing.
#[test]
fn budget_returns_reservations() {
	let budget = Budget::new(100);
	let a = budget.reserve(60).unwrap();
	assert!(budget.reserve(41).is_none());
	let b = budget.reserve(40).unwrap();
	assert!(budget.reserve(1).is_none());

	drop(a);
	drop(b);
	assert!(budget.reserve(100).is_some());
}

/// The native feature matrix compares this trace with and without `unsafe`.
/// Charges vary by layout, so compare admission and release, not byte counts.
#[test]
fn storage_trace() {
	use std::task::{Wake, Waker};

	#[derive(Default)]
	struct Woken(AtomicBool);

	impl Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::Relaxed);
		}
	}

	let a = FrameBuf::growing(8);
	let b = a.fork();
	a.append(b"abc").unwrap();
	let prefix = a.slice(1, 3);
	let mut capacities = vec![a.allocated()];
	let conflict = b.append(b"abXd").unwrap_err();
	assert!(matches!(conflict, Error::ProtocolViolation));
	assert_eq!(b.written(Ordering::Acquire), 0);
	b.append(b"abcde").unwrap();
	capacities.push(b.allocated());
	a.append(b"defgh").unwrap();
	capacities.push(a.allocated());
	assert_eq!(capacities, [3, 6, 8]);
	let sealed = a.freeze().contiguous(0);
	b.append(b"fgh").unwrap();
	assert_eq!(sealed, b.freeze().contiguous(0));
	assert_eq!(sealed, &b"abcdefgh"[..]);
	assert_eq!(prefix, &b"bc"[..]);

	let pool = cache::Pool::unbounded();
	let cache = cache::Track::new(pool.clone(), Budget::new(0), Default::default(), kio::Weak::new());
	let group = group::Producer::new(group::Info { start: 0 }, crate::track::Info::timed(), cache);
	let mut early = group.consume();
	let mut late = group.consume();
	let before = pool.used();
	let mut frame = group
		.create_frame(Info {
			size: 5,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	assert_eq!(pool.used(), before);
	let woken = Arc::new(Woken::default());
	let waiter = kio::Waiter::new(Waker::from(woken.clone()));
	let Poll::Ready(Ok(Some(mut reader))) = early.poll_next_frame(&waiter) else {
		panic!("missing partial frame");
	};
	let mut chunks = Vec::new();
	let mut charged = before;
	for data in [b"ab".as_slice(), b"cde"] {
		assert!(reader.poll_read_chunk(&waiter).is_pending());
		woken.0.store(false, Ordering::Relaxed);
		frame.write(data).unwrap();
		assert!(woken.0.load(Ordering::Relaxed));
		assert!(pool.used() > charged);
		charged = pool.used();
		let Poll::Ready(Ok(Some(chunk))) = reader.poll_read_chunk(&waiter) else {
			panic!("reader did not receive published bytes");
		};
		chunks.push(chunk);
	}
	let overflow = frame.write(b"!".as_slice()).unwrap_err();
	assert!(matches!(overflow, Error::WrongSize));
	let finished = frame.finish().unwrap().finish().unwrap();
	assert!(matches!(reader.poll_read_chunk(&waiter), Poll::Ready(Ok(None))));
	assert_eq!(chunks.concat(), b"abcde");
	// This standalone group has no track to evict it by key.
	let _ = finished.handle().close_aborted(group::Abort::Evicted);
	drop(finished);
	assert!(pool.used() <= before);
	let Poll::Ready(Err(evicted)) = late.poll_read_frame(&waiter) else {
		panic!("late reader must see eviction");
	};
	assert!(matches!(evicted, Error::Stream(crate::StreamError::Evicted)));

	let path = crate::Path::new("é")
		.unwrap()
		.join(&crate::Path::new("映").unwrap())
		.unwrap();
	assert_eq!(path.as_str(), "é/映");
	if let Some(dir) = std::env::var_os("STORAGE_TRACE_DIR") {
		let trace =
			format!("{capacities:?} {prefix:?} {conflict:?} {sealed:?} {chunks:?} {overflow:?} {evicted:?} {path}\n");
		std::fs::write(std::path::PathBuf::from(dir).join("model"), trace).unwrap();
	}
}
