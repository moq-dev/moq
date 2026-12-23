use super::{Assembler, Leased, Retransmits, Stream, StreamId, StreamsState};
use crate::{Side, VarInt, frame};
use bytes::{Buf, Bytes};
use proptest::prelude::*;

proptest! {
	/// Reads across gaps and overlapping retransmissions deliver and charge each byte once.
	#[test]
	fn lease_contiguous_prefix(frames in prop::collection::vec((0usize..64, 1usize..32, any::<bool>()), 1..64)) {
		let data = Bytes::from_iter(0u8..96);
		let mut seen = [false; 96];
		let mut assembler = Assembler::new();
		let mut lease = Leased::default();
		let mut read = 0;
		for (start, len, poll) in frames.into_iter().chain([(0, data.len(), true)]) {
			assembler.insert(start as u64, data.slice(start..start + len), len);
			seen[start..start + len].fill(true);
			if poll {
				let end = seen.iter().take_while(|&&byte| byte).count();
				prop_assert_eq!(lease.fill(&mut assembler), (end - read) as u64);
				prop_assert_eq!(lease.held, end as u64);
				prop_assert_eq!(lease.chunks().flatten().copied().collect::<Vec<_>>(), &data[..end]);
				read = end;
			}
		}
	}
}

/// One receive stream whose bytes count up from zero.
struct Harness {
	state: StreamsState,
	pending: Retransmits,
	arrived: usize,
	read: usize,
}

impl Harness {
	const ID: StreamId = StreamId(0b10);

	fn new() -> Self {
		let window = VarInt::from_u32(1 << 20);
		Self {
			state: StreamsState::new(Side::Server, 1u32.into(), 0u32.into(), 0, window, window),
			pending: Retransmits::default(),
			arrived: 0,
			read: 0,
		}
	}

	fn stream(&mut self) -> Stream<'_> {
		Stream {
			id: Self::ID,
			state: &mut self.state,
			pending: &mut self.pending,
		}
	}

	fn arrive(&mut self, len: usize) {
		let data = (self.arrived..self.arrived + len).map(|at| at as u8).collect::<Bytes>();
		let frame = frame::Stream {
			id: Self::ID,
			offset: self.arrived as u64,
			fin: false,
			data,
		};
		self.state.received(frame, len, &mut Retransmits::default()).unwrap();
		self.arrived += len;
	}

	/// Check `bytes` are the next of the stream.
	fn check(&mut self, bytes: &[u8]) {
		assert!(
			bytes
				.iter()
				.copied()
				.eq((self.read..self.read + bytes.len()).map(|at| at as u8))
		);
		self.read += bytes.len();
	}
}

/// The size of the buffer behind the bytes a stream keeps, told by whether a slice read out of
/// it still shares it.
#[derive(Default)]
struct Buffer {
	size: usize,
	slice: Option<Bytes>,
}

impl Buffer {
	/// Note the stream's leading chunk is `front` bytes, returning whether they were copied into
	/// a buffer of their own since last asked.
	fn observe(&mut self, front: usize) -> bool {
		let moved = self.slice.as_ref().is_none_or(Bytes::is_unique);
		if moved {
			self.size = front;
			self.slice = None;
		}
		moved
	}
}

/// How a test reads and hands back a lease.
#[derive(Debug, Clone, Copy)]
struct Read {
	len: usize,
	/// Advance past all but the last byte rather than taking them all.
	advance: bool,
	release: bool,
}

/// Read at most `read.len` bytes of the first chunk, and hand the lease back. Returns the bytes
/// left in that chunk, and how many of them were copied to a buffer of their own.
fn read(harness: &mut Harness, buffer: &mut Buffer, read: Read) -> (usize, usize) {
	let mut lease = harness.stream().lease(0).unwrap();
	let front = lease.chunk().len();
	buffer.observe(front);
	let len = read.len.min(front);
	if len > 0 {
		let skip = if read.advance { len - 1 } else { 0 };
		harness.check(&lease.chunk()[..skip]);
		lease.advance(skip);
		let slice = lease.copy_to_bytes(len - skip);
		harness.check(&slice);
		buffer.slice = Some(slice);
	}
	match read.release {
		true => harness.stream().release(lease),
		false => harness.stream().restore(lease),
	}
	let left = front - len;
	if left == 0 {
		buffer.slice = None;
		return (0, 0);
	}
	let copied = if buffer.slice.is_some() && buffer.observe(left) {
		left
	} else {
		0
	};
	assert!(
		buffer.size <= 2 * left,
		"{left} unread bytes keep a buffer of {}",
		buffer.size
	);
	(left, copied)
}

/// However a chunk is read and handed back, what is left of it keeps a buffer at most twice its
/// size, and reading the chunk through copies each byte less than once over.
#[test]
fn lease_remainder_is_bounded() {
	const LEN: usize = 4096;
	for step in [1, 7, 1000, LEN / 2, LEN / 2 + 1, LEN - 1] {
		for (advance, release) in [(false, false), (false, true), (true, false), (true, true)] {
			let mut harness = Harness::new();
			harness.arrive(LEN);
			let mut buffer = Buffer::default();
			let mut copied = 0;
			while harness.read < LEN {
				let by = Read {
					len: step,
					advance,
					release,
				};
				copied += read(&mut harness, &mut buffer, by).1;
			}
			assert!(copied < LEN, "reading {step} at a time copied {copied} of {LEN}");
		}
	}
}

/// A chunk at least half unread stays where it is, so a short read of a large one copies nothing.
#[test]
fn lease_remainder_stays_in_place() {
	let mut harness = Harness::new();
	harness.arrive(1000);
	let mut buffer = Buffer::default();
	for (len, copied) in [(1, 0), (499, 0), (1, 499), (249, 0), (1, 249)] {
		let by = Read {
			len,
			advance: false,
			release: true,
		};
		assert_eq!(read(&mut harness, &mut buffer, by).1, copied);
	}
}

proptest! {
	/// The bound holds with more data arriving between reads, whether or not it absorbs what was
	/// left, and every byte is still read once and in order.
	#[test]
	fn lease_remainder_is_bounded_as_data_arrives(
		steps in prop::collection::vec((0usize..600, 0usize..600, any::<bool>(), any::<bool>()), 1..64),
	) {
		let mut harness = Harness::new();
		// The first byte opens the stream.
		harness.arrive(1);
		let mut buffer = Buffer::default();
		for (arrive, len, advance, release) in steps {
			if arrive > 0 {
				harness.arrive(arrive);
			}
			read(&mut harness, &mut buffer, Read { len, advance, release });
		}
		while harness.read < harness.arrived {
			read(&mut harness, &mut buffer, Read { len: 100, advance: true, release: true });
		}
	}
}
