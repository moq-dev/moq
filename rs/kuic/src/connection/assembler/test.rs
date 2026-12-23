use std::iter;

use super::*;
use assert_matches::assert_matches;
use proptest::prelude::*;

#[test]
fn assemble_ordered() {
	let mut x = Assembler::new();
	assert_matches!(x.read(32), None);
	x.insert(0, Bytes::from_static(b"123"), 3);
	assert_matches!(x.read(1), Some(y) if &y[..] == b"1");
	assert_matches!(x.read(3), Some(y) if &y[..] == b"23");
	x.insert(3, Bytes::from_static(b"456"), 3);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"456");
	x.insert(6, Bytes::from_static(b"789"), 3);
	x.insert(9, Bytes::from_static(b"10"), 2);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"789");
	assert_matches!(x.read(32), Some(y) if &y[..] == b"10");
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_duplicate() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"123"), 3);
	x.insert(0, Bytes::from_static(b"123"), 3);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"123");
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_contained() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"12345"), 5);
	x.insert(1, Bytes::from_static(b"234"), 3);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"12345");
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_contains() {
	let mut x = Assembler::new();
	x.insert(1, Bytes::from_static(b"234"), 3);
	x.insert(0, Bytes::from_static(b"12345"), 5);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"12345");
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_overlapping() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"123"), 3);
	x.insert(1, Bytes::from_static(b"234"), 3);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"123");
	assert_matches!(x.read(32), Some(y) if &y[..] == b"4");
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_complex() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"1"), 1);
	x.insert(2, Bytes::from_static(b"3"), 1);
	x.insert(4, Bytes::from_static(b"5"), 1);
	x.insert(0, Bytes::from_static(b"123456"), 6);
	assert_eq!(drain(&mut x), b"123456");
}

#[test]
fn assemble_old() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"1234"), 4);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"1234");
	x.insert(0, Bytes::from_static(b"1234"), 4);
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_duplicate_after_read() {
	let mut x = Assembler::new();
	x.insert(3, Bytes::from_static(b"def"), 3);
	assert_eq!(x.read(usize::MAX), None);
	x.insert(0, Bytes::from_static(b"a"), 1);
	x.insert(1, Bytes::from_static(b"bcdefghi"), 9);
	x.insert(0, Bytes::from_static(b"abcd"), 4);
	assert_eq!(drain(&mut x), b"abcdefghi");
	x.insert(8, Bytes::from_static(b"ijkl"), 4);
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"jkl")));
	assert_eq!(x.read(usize::MAX), None);
	x.insert(12, Bytes::from_static(b"mno"), 3);
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"mno")));
	assert_eq!(x.read(usize::MAX), None);
	x.insert(2, Bytes::from_static(b"cde"), 3);
	assert_eq!(x.read(usize::MAX), None);
}

#[test]
fn ordered_partial_overlap() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"0123456789"), 10);
	x.insert(2, Bytes::from_static(b"23456789abcdef"), 14);
	assert_eq!(x.read(5), Some(Bytes::from_static(b"01234")));
	assert_eq!(drain(&mut x), b"56789abcdef");
}

/// The byte every frame carries at `offset`
fn byte(offset: u64) -> u8 {
	(offset * 7 + offset / 251) as u8
}

fn stream(offset: u64, len: usize) -> Bytes {
	(offset..offset + len as u64).map(byte).collect()
}

/// Read `x` dry
fn drain(x: &mut Assembler) -> Vec<u8> {
	iter::from_fn(|| x.read(usize::MAX)).flatten().collect()
}

/// Bytes held for buffered data and its bookkeeping, besides the packets that slices share
fn footprint(x: &Assembler) -> usize {
	x.slices.capacity() * size_of::<Bytes>() + x.pages.len() * size_of::<(u64, Box<Page>, Page)>()
}

/// What the storage of `span` unread bytes may take: a presence bit and an eighth of a map entry
/// per byte at most, and the rest of the page at each end
fn budget(span: u64) -> usize {
	(span as usize + 2 * PAGE).div_ceil(PAGE) * size_of::<(u64, Box<Page>, Page)>()
}

/// Panics unless `x` holds no more than its unread bytes call for
#[track_caller]
fn assert_bounded(x: &Assembler) {
	assert_eq!(
		x.sliced - x.bytes_read,
		x.slices.iter().map(|slice| slice.len() as u64).sum::<u64>()
	);
	assert!(x.slices.iter().all(|slice| !slice.is_empty()));
	for (index, page) in &x.pages {
		let start = x.sliced.saturating_sub(index * PAGE as u64) as usize;
		assert!(page.any_from(start), "page {index} holds nothing unread");
	}
}

#[derive(Debug, Clone)]
enum Op {
	/// Deliver `len` bytes at `offset`, or at the first gap, in a packet with `rest` other bytes
	Insert {
		offset: Option<u64>,
		len: usize,
		rest: usize,
	},
	Read(usize),
	Drain,
	Truncate(u64),
	Clear,
}

/// Several pages, so frames land within, across, and pages apart
const SPAN: u64 = 12 * PAGE as u64;

fn op() -> impl Strategy<Value = Op> {
	let len = prop_oneof![1..4usize, 1..300usize, 1..4 * PAGE];
	let rest = prop_oneof![Just(0), 0..100usize, 0..8 * PAGE];
	prop_oneof![
		12 => (prop::option::weighted(0.6, 0..SPAN), len, rest)
			.prop_map(|(offset, len, rest)| Op::Insert { offset, len, rest }),
		2 => prop_oneof![1..8usize, 1..3 * PAGE].prop_map(Op::Read),
		2 => Just(Op::Drain),
		1 => (0..SPAN).prop_map(Op::Truncate),
		1 => Just(Op::Clear),
	]
}

/// A byte per offset, set while it is buffered or once it was read
struct Model {
	bytes: Vec<Option<u8>>,
	read: usize,
	/// Where a truncation ended the stream, past which nothing is delivered
	end: u64,
}

impl Model {
	fn gap(&self) -> u64 {
		(self.read..self.bytes.len())
			.find(|&at| self.bytes[at].is_none())
			.unwrap_or(self.bytes.len()) as u64
	}

	/// Check a read of up to `max` bytes, returning whether it found any
	fn read(&mut self, x: &mut Assembler, max: usize) -> Result<bool, TestCaseError> {
		let Some(chunk) = x.read(max) else {
			prop_assert_eq!(self.gap(), self.read as u64, "missed buffered bytes");
			return Ok(false);
		};
		prop_assert!(!chunk.is_empty() && chunk.len() <= max);
		for &got in &chunk {
			prop_assert_eq!(Some(got), self.bytes[self.read], "at {}", self.read);
			self.read += 1;
		}
		Ok(true)
	}
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(512))]

	/// Any mix of frames, reads, and cuts delivers what a plain byte map would, and holds no
	/// packet but those a large in-order frame is a slice of
	#[test]
	fn matches_a_byte_map(ops in prop::collection::vec(op(), 1..80)) {
		let mut x = Assembler::new();
		let mut model = Model { bytes: vec![None; SPAN as usize], read: 0, end: SPAN };
		let mut packets: Vec<(usize, Bytes)> = Vec::new();
		for op in ops {
			match op {
				Op::Insert { offset, len, rest } => {
					let offset = offset.unwrap_or_else(|| model.gap());
					let len = len.min(model.end.saturating_sub(offset) as usize);
					let packet = stream(offset, len + rest);
					x.insert(offset, packet.slice(..len), packet.len());
					for at in offset..offset + len as u64 {
						model.bytes[at as usize] = Some(byte(at));
					}
					if !packet.is_empty() {
						packets.push((len, packet));
					}
				}
				Op::Read(max) => {
					model.read(&mut x, max)?;
				}
				Op::Drain => while model.read(&mut x, usize::MAX)? {},
				Op::Truncate(end) => {
					model.end = model.end.min(end);
					x.truncate(end);
					model.bytes[model.read.max(end as usize)..].fill(None);
				}
				Op::Clear => {
					x.clear();
					model.bytes[model.read..].fill(None);
					prop_assert_eq!(footprint(&x), 0);
				}
			}
			assert_bounded(&x);
			prop_assert_eq!(x.bytes_read(), model.read as u64);
			for end in [model.read as u64, model.gap(), model.gap() + 1, SPAN + 1] {
				prop_assert_eq!(x.is_contiguous_to(end), end <= model.gap());
			}
			for (len, packet) in &packets {
				prop_assert!(
					packet.is_unique() || (*len >= MIN_SLICE && *len >= packet.len() / 2),
					"{len} bytes hold a packet of {}",
					packet.len()
				);
			}
			// Everything unread is copied exactly, sliced from a packet at least half of it, or paged
			let unread = model.bytes.iter().rposition(Option::is_some).map_or(0, |last| last + 1);
			let paged = x.pages.len() * PAGE;
			prop_assert!(paged <= (unread as u64).saturating_sub(x.sliced) as usize + 2 * PAGE);
		}
	}
}

/// Every other 1200-byte packet of a full stream window is lost, then retransmitted
fn lossy_window(window: u64) {
	const PACKET: usize = 1200;
	let packets = |skip| (0..window).step_by(PACKET).skip(skip).step_by(2);
	let frame = |at: u64| stream(at, PACKET.min((window - at) as usize));

	let mut x = Assembler::new();
	// Offset 0 is lost too, so nothing reads until the retransmissions arrive
	for at in packets(1) {
		x.insert(at, frame(at), PACKET);
		assert!(footprint(&x) <= budget(at + PACKET as u64));
	}
	assert_eq!(x.read(usize::MAX), None);
	assert!(!x.is_contiguous_to(window));
	for at in packets(0) {
		x.insert(at, frame(at), PACKET);
	}
	assert!(x.is_contiguous_to(window));
	assert!(footprint(&x) <= budget(window));
	assert!(drain(&mut x) == stream(0, window as usize));
	assert_eq!(footprint(&x), x.slices.capacity() * size_of::<Bytes>());
}

#[test]
fn lossy_4mib_window() {
	lossy_window(4 << 20);
}

#[test]
fn lossy_64mib_window() {
	lossy_window(64 << 20);
}

/// The cheapest frames a peer can split a window into, whichever way it orders them
#[test]
fn tiny_frames_stay_bounded() {
	const WINDOW: u64 = 1 << 20;
	let gapped: Vec<_> = (1..WINDOW).step_by(2).collect();
	let backwards: Vec<_> = (1..WINDOW).rev().collect();
	let in_order: Vec<_> = (0..WINDOW).collect();
	for order in [gapped, backwards, in_order] {
		let packet = Bytes::from(vec![0; 1200]);
		let mut x = Assembler::new();
		for at in order {
			x.insert(at, packet.slice(..1), packet.len());
		}
		assert!(packet.is_unique());
		assert!(footprint(&x) <= budget(WINDOW));
	}
}

/// A frame at the end of a large window allocates for itself, not for the gap before it
#[test]
fn distant_frame_costs_its_own_bytes() {
	let mut x = Assembler::new();
	x.insert(1 << 40, Bytes::from_static(b"a"), 1);
	assert_eq!(x.pages.len(), 1);
}

#[test]
fn truncate_releases_the_cut_bytes() {
	let packet = stream(0, 10_000);
	let mut x = Assembler::new();
	x.insert(0, packet.clone(), packet.len());
	assert!(!packet.is_unique());
	let mut end = packet.len() as u64;
	while end > 100 {
		end -= 100;
		x.truncate(end);
		assert!(packet.is_unique());
		assert!(footprint(&x) <= budget(end));
		assert!(x.is_contiguous_to(end));
	}
	assert_eq!(drain(&mut x), packet[..end as usize]);
	assert!(x.pages.is_empty());
}

/// A stream read as it arrives reuses one list of slices, and a burst does not grow it for good
#[test]
fn read_keeps_a_short_slice_list() {
	let mut x = Assembler::new();
	let mut burst = |frames: usize| {
		for _ in 0..frames {
			x.insert(x.sliced, Bytes::from(vec![0; MIN_SLICE]), MIN_SLICE);
		}
		drain(&mut x);
		x.slices.capacity()
	};
	let kept = burst(SPARE_SLICES);
	assert_eq!(burst(SPARE_SLICES), kept);
	assert!(burst(64 * SPARE_SLICES) <= SPARE_SLICES);
}
