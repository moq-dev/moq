use super::*;
use crate::tests::allocation::{ALLOCATIONS, HEAP};

#[test]
fn fragment_with_length() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = &[7; 100];
	write(&mut buf, MSG);
	// 0 byte offset => 101 bytes left => 100 bytes of data don't fill it, and with the 2 bytes its
	// length takes 99 bytes fit
	assert_eq!(buf.poll_transmit(101), (0..99, true));
	assert_eq!(buf.poll_transmit(16), (99..MSG.len() as u64, true));
	assert_eq!(buf.poll_transmit(58), (MSG.len() as u64..MSG.len() as u64, true));
}

/// The length takes only the bytes its varint needs, so data a few bytes short of filling the
/// packet goes whole rather than leaving a sliver for another frame
#[test]
fn length_takes_its_exact_size() {
	for (len, room) in [(15, 16), (63, 64), (64, 66), (1_000, 1_002), (16_383, 16_385)] {
		let mut buf = SendBuffer::new();
		write(&mut buf, vec![0; len]);
		assert_eq!(buf.poll_transmit(room), (0..len as u64, true), "{len} bytes in {room}");
	}
}

#[test]
fn fragment_without_length() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = b"Hello, world with some extra data!";
	write(&mut buf, MSG);
	// 0 byte offset => 19 bytes left => can be filled by 34 bytes payload
	assert_eq!(buf.poll_transmit(19), (0..19, false));
	assert_eq!(buf.poll_transmit(MSG.len() - 19 + 1), (19..MSG.len() as u64, false));
	assert_eq!(buf.poll_transmit(58), (MSG.len() as u64..MSG.len() as u64, true));
}

#[test]
fn reserves_encoded_offset() {
	let mut buf = SendBuffer::new();

	// Pretend we have more than 1 GB of data in the buffer
	let chunk: Bytes = Bytes::from_static(&[0; 1024 * 1024]);
	for _ in 0..1025 {
		write(&mut buf, chunk.clone());
	}

	const SIZE1: u64 = 64;
	const SIZE2: u64 = 16 * 1024;
	const SIZE3: u64 = 1024 * 1024 * 1024;

	// Offset 0 requires no space
	assert_eq!(buf.poll_transmit(16), (0..16, false));
	buf.retransmit(0..16);
	assert_eq!(buf.poll_transmit(16), (0..16, false));
	let mut transmitted = 16u64;

	// Offset 16 requires 1 byte
	assert_eq!(
		buf.poll_transmit((SIZE1 - transmitted + 1) as usize),
		(transmitted..SIZE1, false)
	);
	buf.retransmit(transmitted..SIZE1);
	assert_eq!(
		buf.poll_transmit((SIZE1 - transmitted + 1) as usize),
		(transmitted..SIZE1, false)
	);
	transmitted = SIZE1;

	// Offset 64 requires 2 bytes
	assert_eq!(
		buf.poll_transmit((SIZE2 - transmitted + 2) as usize),
		(transmitted..SIZE2, false)
	);
	buf.retransmit(transmitted..SIZE2);
	assert_eq!(
		buf.poll_transmit((SIZE2 - transmitted + 2) as usize),
		(transmitted..SIZE2, false)
	);
	transmitted = SIZE2;

	// Offset 16384 requires requires 4 bytes
	assert_eq!(
		buf.poll_transmit((SIZE3 - transmitted + 4) as usize),
		(transmitted..SIZE3, false)
	);
	buf.retransmit(transmitted..SIZE3);
	assert_eq!(
		buf.poll_transmit((SIZE3 - transmitted + 4) as usize),
		(transmitted..SIZE3, false)
	);
	transmitted = SIZE3;

	// Offset 1GB requires 8 bytes
	assert_eq!(
		buf.poll_transmit(chunk.len() + 8),
		(transmitted..transmitted + chunk.len() as u64, false)
	);
	buf.retransmit(transmitted..transmitted + chunk.len() as u64);
	assert_eq!(
		buf.poll_transmit(chunk.len() + 8),
		(transmitted..transmitted + chunk.len() as u64, false)
	);
}

#[test]
fn multiple_segments() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = b"Hello, world!";
	const MSG_LEN: u64 = MSG.len() as u64;

	const SEG1: &[u8] = b"He";
	buf.share(SEG1.into());
	const SEG2: &[u8] = b"llo,";
	buf.share(SEG2.into());
	const SEG3: &[u8] = b" w";
	buf.share(SEG3.into());
	const SEG4: &[u8] = b"o";
	buf.share(SEG4.into());
	const SEG5: &[u8] = b"rld!";
	buf.share(SEG5.into());

	assert_eq!(aggregate_unacked(&buf), MSG);

	assert_eq!(buf.poll_transmit(16), (0..MSG_LEN, true));
	assert_eq!(get(&buf, 0..8), [SEG1, SEG2, SEG3]);
	assert_eq!(get(&buf, 3..7), [&SEG2[1..], &SEG3[..1]]);
	assert_eq!(get(&buf, 8..MSG_LEN), [SEG4, SEG5]);
	assert_eq!(get(&buf, 10..12), [&SEG5[1..3]]);

	// A FIN alone carries no data
	assert_eq!(buf.poll_transmit(42), (MSG_LEN..MSG_LEN, true));
	assert!(get(&buf, MSG_LEN..MSG_LEN).concat().is_empty());

	// Now drain the segments, which moves where the retained data starts
	buf.ack(0..1);
	assert_eq!(aggregate_unacked(&buf), &MSG[1..]);
	assert_eq!(get(&buf, 1..3), [&SEG1[1..], &SEG2[..1]]);
	buf.ack(0..3);
	assert_eq!(aggregate_unacked(&buf), &MSG[3..]);
	assert_eq!(get(&buf, 3..7), [&SEG2[1..], &SEG3[..1]]);
	buf.ack(3..5);
	assert_eq!(aggregate_unacked(&buf), &MSG[5..]);
	buf.ack(7..9);
	assert_eq!(aggregate_unacked(&buf), &MSG[5..]);
	// Acknowledged data past a hole is still retained, and still found by offset
	assert_eq!(get(&buf, 5..10), [&SEG2[3..], SEG3, SEG4, &SEG5[..1]]);
	buf.ack(4..7);
	assert_eq!(aggregate_unacked(&buf), &MSG[9..]);
	buf.ack(0..MSG_LEN);
	assert_eq!(aggregate_unacked(&buf), &[] as &[u8]);
	assert!(get(&buf, MSG_LEN..MSG_LEN).concat().is_empty());
}

#[test]
fn retransmit() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = b"Hello, world with extra data, and then some!!";
	write(&mut buf, MSG);
	// Transmit two frames
	assert_eq!(buf.poll_transmit(16), (0..16, false));
	assert_eq!(buf.poll_transmit(16), (16..31, false));
	// Lose the first, but not the second
	buf.retransmit(0..16);
	// Ensure we only retransmit the lost frame, then continue sending fresh data
	assert_eq!(buf.poll_transmit(16), (0..16, false));
	assert_eq!(buf.poll_transmit(16), (31..MSG.len() as u64, true));
	// Lose the second frame
	buf.retransmit(16..31);
	assert_eq!(buf.poll_transmit(16), (16..31, false));
}

/// A duplicate can deliver data before its original is declared lost, so a loss resends
/// only what no copy delivered
#[test]
fn retransmit_skips_acked() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = b"Hello, world with extra data!";
	write(&mut buf, MSG);
	assert_eq!(buf.poll_transmit(64), (0..29, true));
	buf.ack(0..4);
	buf.ack(10..20);
	buf.retransmit(0..29);
	assert_eq!(buf.poll_transmit(64), (4..10, true));
	assert_eq!(buf.poll_transmit(64), (20..29, true));
	assert_eq!(buf.poll_transmit(64), (29..29, true));
}

#[test]
fn duplicate() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = b"Hello, world with extra data!";
	write(&mut buf, MSG);
	assert_eq!(buf.poll_transmit(64), (0..29, true));
	buf.ack(0..4);
	// Starts past the acknowledged prefix and leaves nothing queued to retransmit
	assert_eq!(buf.duplicate(0..29, 16), Some((4..19, false)));
	assert_eq!(buf.poll_transmit(64), (29..29, true));
	// Nothing past a truncation or the acknowledged prefix is sent again
	buf.truncate(20);
	assert_eq!(buf.duplicate(16..29, 64), Some((16..20, true)));
	assert_eq!(buf.duplicate(0..4, 64), None);
}

#[test]
fn ack() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = b"Hello, world!";
	write(&mut buf, MSG);
	assert_eq!(buf.poll_transmit(16), (0..MSG.len() as u64, true));
	buf.ack(0..8);
	assert_eq!(aggregate_unacked(&buf), &MSG[8..]);
}

#[test]
fn reordered_ack() {
	let mut buf = SendBuffer::new();
	const MSG: &[u8] = b"Hello, world with extra data!";
	write(&mut buf, MSG);
	assert_eq!(buf.poll_transmit(16), (0..16, false));
	assert_eq!(buf.poll_transmit(16), (16..29, true));
	buf.ack(16..23);
	assert_eq!(aggregate_unacked(&buf), MSG);
	buf.ack(0..16);
	assert_eq!(aggregate_unacked(&buf), &MSG[23..]);
	assert!(buf.acks.is_empty());
}

#[test]
fn truncate_keeps_prefix() {
	let mut buf = SendBuffer::new();
	write(&mut buf, Bytes::from_static(b"Hello, "));
	write(&mut buf, Bytes::from_static(b"world!"));
	assert_eq!(buf.poll_transmit(16), (0..13, true));
	buf.ack(0..2);
	buf.retransmit(2..8);
	buf.retransmit(8..13);

	buf.truncate(9);
	assert_eq!(aggregate_unacked(&buf), b"llo, wo");
	assert_eq!(buf.offset(), 9);
	assert_eq!(get(&buf, 4..9), [&b"o, wo"[..]]);
	// The lost range is retransmitted only up to the truncation
	assert_eq!(buf.poll_transmit(16), (2..9, true));
	assert!(!buf.has_unsent_data());

	// Late acks and losses past the truncation are ignored
	buf.ack(9..13);
	buf.retransmit(9..13);
	assert!(!buf.has_unsent_data());
	buf.ack(2..9);
	assert!(buf.is_fully_acked());
	assert_eq!(buf.buffered(), 0);
}

#[test]
fn truncate_acked_prefix() {
	let mut buf = SendBuffer::new();
	write(&mut buf, Bytes::from_static(b"Hello, world!"));
	assert_eq!(buf.poll_transmit(16), (0..13, true));
	buf.ack(0..8);
	buf.truncate(4);
	assert!(buf.is_fully_acked());
	assert!(!buf.has_unsent_data());
	assert_eq!(buf.buffered(), 0);
}

fn aggregate_unacked(buf: &SendBuffer) -> Vec<u8> {
	let mut result = Vec::new();
	for part in buf.get(buf.acked()..buf.offset()) {
		result.extend_from_slice(part);
	}
	result
}

/// Write all of `data`, as one buffer
fn write(buf: &mut SendBuffer, data: impl Into<Bytes>) {
	let mut data = data.into();
	let len = data.len();
	assert_eq!(buf.write(&mut data, usize::MAX), len);
}

fn get(buf: &SendBuffer, offsets: Range<u64>) -> Vec<&[u8]> {
	buf.get(offsets).collect()
}

#[test]
fn in_order_ack_allocations() {
	let mut buf = SendBuffer::new();
	// Only the segment deque needs storage. Reserve it outside the measured lifecycle.
	buf.unacked_segments.reserve(4);
	let before = ALLOCATIONS.get();
	for i in 0..4 {
		buf.share(Bytes::from_static(b"abcd"));
		assert_eq!(buf.poll_transmit(16).0, i * 4..i * 4 + 4);
	}
	for i in 0..4 {
		buf.ack(i * 4..i * 4 + 4);
		assert_eq!(buf.acked(), (i + 1) * 4);
	}
	assert_eq!(ALLOCATIONS.get() - before, 0);
}

#[test]
fn partial_retransmits_reuse_the_tree() {
	let mut buf = SendBuffer::new();
	write(&mut buf, Bytes::from_static(&[0; 96]));
	assert_eq!(buf.poll_transmit(128).0, 0..96);
	buf.retransmit(0..64);
	buf.retransmit(80..96);
	let before = ALLOCATIONS.get();
	assert_eq!(buf.poll_transmit(16).0, 0..16);
	assert_eq!(buf.poll_transmit(16).0, 16..31);
	assert_eq!(ALLOCATIONS.get() - before, 0);
}

/// Flow control that splits a write leaves every slice holding the whole buffer
#[test]
fn split_write_counts_until_its_last_slice_is_released() {
	let mut buf = SendBuffer::new();
	let mut data = Bytes::from(vec![7; 1000]);
	assert_eq!(buf.write(&mut data, 500), 500);
	assert_eq!(buf.write(&mut data, 300), 300);
	assert_eq!(buf.write(&mut data, 1000), 200);
	assert_eq!(buf.buffered(), 1000);
	buf.ack(0..500);
	assert_eq!(buf.buffered(), 1000);
	buf.ack(500..950);
	assert_eq!(buf.buffered(), 1000);
	buf.ack(950..1000);
	assert_eq!(buf.buffered(), 0);

	// The next buffer counts alone
	write(&mut buf, vec![7; 1000]);
	assert_eq!(buf.buffered(), 1000);
}

/// The rest of a buffer whose start was released is copied, so it counts only its own length
#[test]
fn split_write_resumed_after_a_release_is_copied() {
	let start = HEAP.get();
	let mut buf = SendBuffer::new();
	let mut data = Bytes::from(vec![7; 100_000]);
	assert_eq!(buf.write(&mut data, 600), 600);
	assert_eq!(buf.write(&mut data, 98_400), 98_400);
	assert_eq!(buf.write(&mut data, 500), 500);
	buf.ack(0..99_000);
	assert_eq!(buf.buffered(), 500);
	assert_eq!(buf.write(&mut data, 1000), 500);
	drop(data);
	assert_eq!(buf.buffered(), 1000);
	assert!(HEAP.get() - start < 2000);
	assert_eq!(aggregate_unacked(&buf), [7; 1000]);
	buf.ack(99_000..100_000);
	assert_eq!(buf.buffered(), 0);
}

/// A stream that ends partway through a buffer lets go of the rest of it
#[test]
fn split_write_that_ends_is_copied() {
	for end in [SendBuffer::finish, |buf: &mut SendBuffer| buf.truncate(buf.offset())] {
		let start = HEAP.get();
		let mut buf = SendBuffer::new();
		let mut data = Bytes::from(vec![7; 100_000]);
		buf.write(&mut data, 100);
		buf.write(&mut data, 100);
		drop(data);
		end(&mut buf);
		assert_eq!(buf.buffered(), 200);
		assert!(HEAP.get() - start < 1000);
		assert_eq!(aggregate_unacked(&buf), [7; 200]);
	}
}

/// Tracking split buffers is released as they are
#[test]
fn split_tracking_shrinks() {
	let mut buf = SendBuffer::new();
	for _ in 0..256 {
		let mut data = Bytes::from(vec![7; 100]);
		assert_eq!(buf.write(&mut data, 50), 50);
		assert_eq!(buf.write(&mut data, 50), 50);
	}
	assert_eq!(buf.splits.len(), 256);
	buf.ack(0..255 * 100);
	assert!(buf.splits.capacity() <= 4);
	assert_eq!(buf.buffered(), 100);
}

/// A small slice is copied, so it holds nothing of the buffer around it
#[test]
fn split_write_ends_with_its_last_large_slice() {
	let mut buf = SendBuffer::new();
	let mut data = Bytes::from(vec![7; 1000]);
	assert_eq!(buf.write(&mut data, 10), 10);
	assert_eq!(buf.write(&mut data, 500), 500);
	assert_eq!(buf.write(&mut data, 480), 480);
	assert_eq!(buf.write(&mut data, 1000), 10);
	buf.ack(0..700);
	assert_eq!(buf.buffered(), 1000);
	buf.ack(700..990);
	assert_eq!(buf.buffered(), 10);
	buf.ack(990..1000);
	assert_eq!(buf.buffered(), 0);

	let mut data = Bytes::from(vec![7; 1000]);
	assert_eq!(buf.write(&mut data, 990), 990);
	buf.ack(1000..1990);
	assert_eq!(buf.write(&mut data, 1000), 10);
	assert_eq!(buf.buffered(), 10);
}

/// A source that is copied from anyway leaves its slices independent
#[test]
fn split_copies_are_released_one_by_one() {
	let mut buf = SendBuffer::new();
	let mut data = &[7; 1000][..];
	assert_eq!(buf.write(&mut data, 600), 600);
	assert_eq!(buf.write(&mut data, 1000), 400);
	buf.ack(0..600);
	assert_eq!(buf.buffered(), 400);
}

/// Small writes share allocations, released a packet's worth at a time
#[test]
fn small_writes_coalesce() {
	let start = HEAP.get();
	let mut buf = SendBuffer::new();
	for _ in 0..64 * COPIED {
		write(&mut buf, &b"x"[..]);
	}
	assert_eq!(buf.unacked_segments.len(), 64);
	assert_eq!(buf.buffered() as usize, 64 * COPIED);
	assert!(HEAP.get() - start < 80 * COPIED as isize);
	buf.ack(0..COPIED as u64 + 1);
	assert_eq!(buf.buffered() as usize, 63 * COPIED);
	buf.ack(0..buf.offset());
	assert_eq!(HEAP.get(), start);
}

/// A truncation keeps only the bytes it still owes, in memory of their own
#[test]
fn truncate_releases_the_buffers_it_cuts() {
	let start = HEAP.get();
	let mut buf = SendBuffer::new();
	write(&mut buf, vec![7; 100_000]);
	for _ in 0..1024 {
		write(&mut buf, vec![7; SMALL + 1]);
	}
	buf.ack(0..10);
	buf.truncate(50);
	assert_eq!(aggregate_unacked(&buf), [7; 40]);
	assert_eq!(buf.buffered(), 40);
	assert_eq!(HEAP.get() - start, 40 + size_of::<Segment>() as isize);
	buf.ack(10..50);
	assert_eq!(buf.buffered(), 0);
}

#[test]
fn split_ranges_count_until_they_merge() {
	let mut buf = SendBuffer::new();
	write(&mut buf, vec![7; 1000]);
	while buf.poll_transmit(100).0.end < 1000 {}
	for at in (1..500).step_by(2) {
		buf.ack(at..at + 1);
	}
	assert!(buf.buffered() > 1000 + 250 * 16);
	buf.ack(0..500);
	assert_eq!(buf.buffered(), 1000);
	for at in (501..1000).step_by(2) {
		buf.retransmit(at..at + 1);
	}
	assert!(buf.buffered() > 1000 + 250 * 16);
	while buf.has_retransmits() {
		buf.poll_transmit(100);
	}
	assert_eq!(buf.buffered(), 1000);
}

#[derive(Clone, Copy, Debug)]
enum Op {
	/// Finish writing the last buffer and allocate the next, of this size
	Allocate(usize),
	/// Write up to this much of the last buffer
	Write(usize),
	Transmit,
	Ack(u64, u64),
	Lose(u64, u64),
}

fn op() -> impl proptest::strategy::Strategy<Value = Op> {
	use proptest::prelude::*;
	let range = || (0..64u64, prop_oneof![1..64u64, 1..4096u64]);
	prop_oneof![
		2 => prop_oneof![1..64usize, 64..4096usize].prop_map(Op::Allocate),
		4 => prop_oneof![1..4usize, 1..4096usize].prop_map(Op::Write),
		4 => Just(Op::Transmit),
		4 => range().prop_map(|(at, len)| Op::Ack(at, len)),
		1 => range().prop_map(|(at, len)| Op::Lose(at, len)),
	]
}

/// The most heap a buffer holds per byte it counts, which its queues dominate
///
/// The densest data is a slice one byte too long to copy, then a one-byte copy: two segments, and
/// one split buffer when flow control cut them from the same one. Each queue has up to four slots
/// per entry, since it shrinks once under a quarter full.
const HEAP_PER_BYTE: usize = {
	let len = SMALL + 1 + 1;
	let slots = 4 * (2 * size_of::<Segment>() + size_of::<Range<u64>>());
	// What `Bytes` allocates to share a buffer: its address, capacity, and reference count
	let shared = 3 * size_of::<usize>();
	// The least a `Vec<u8>` grows to
	let copied = 8;
	(len + slots + shared + copied).div_ceil(len)
};

/// Apply `ops`, then truncate and acknowledge the rest, checking the count against the allocator
fn check_heap(ops: &[Op], whole: bool, end: u64) -> Result<(), proptest::test_runner::TestCaseError> {
	// The smallest queue and first copied slice, which one byte can hold
	const FIXED: usize = 4 * size_of::<Segment>() + 4 * size_of::<Range<u64>>() + 64;
	let start = HEAP.get();
	let mut buf = SendBuffer::new();
	let mut data = Bytes::new();
	// The writer's own hold on a buffer it has not written whole
	let mut held = 0;
	for op in ops {
		match *op {
			Op::Allocate(size) => {
				buf.write(&mut data, usize::MAX);
				data = vec![7; size].into();
				held = size + 64;
			}
			Op::Write(len) => {
				buf.write(&mut data, len);
			}
			Op::Transmit => {
				buf.poll_transmit(100);
			}
			Op::Ack(at, len) => {
				let at = buf.acked() + at;
				buf.ack(at.min(buf.sent())..(at + len).min(buf.sent()));
			}
			Op::Lose(at, len) => {
				let at = buf.acked() + at;
				buf.retransmit(at.min(buf.sent())..(at + len).min(buf.sent()));
			}
		}
		if data.is_empty() {
			data = Bytes::new();
			held = 0;
		}
		let heap = (HEAP.get() - start) as usize;
		let count = buf.buffered() as usize;
		proptest::prop_assert!(
			heap <= HEAP_PER_BYTE * count + FIXED + held,
			"{heap} held, {count} counted"
		);
	}
	if whole {
		buf.write(&mut data, usize::MAX);
	}
	drop(data);
	buf.truncate(buf.acked() + end);
	let heap = (HEAP.get() - start) as usize;
	let count = buf.buffered() as usize;
	proptest::prop_assert!(heap <= HEAP_PER_BYTE * count + FIXED, "{heap} held, {count} counted");
	buf.ack(0..buf.offset());
	proptest::prop_assert_eq!(buf.buffered(), 0);
	drop(buf);
	proptest::prop_assert_eq!(HEAP.get(), start);
	Ok(())
}

/// The densest writes, acknowledged until both queues are just over a quarter full
#[test]
fn the_count_covers_sparse_queues() {
	let mut ops = [Op::Allocate(SMALL + 2), Op::Write(SMALL + 1)].repeat(129);
	ops.push(Op::Write(1));
	ops.extend(vec![Op::Transmit; 28]);
	ops.push(Op::Ack(0, 64 * (SMALL as u64 + 2)));
	check_heap(&ops, true, 5000).unwrap();
}

proptest::proptest! {
	/// Whatever is split, acknowledged, lost, or cut short
	#[test]
	fn the_count_covers_the_heap(ops in proptest::collection::vec(op(), 1..400), whole: bool, end in 0..5000u64) {
		check_heap(&ops, whole, end)?;
	}
}
