use rand::prelude::*;
use rand_pcg::Pcg32;

use super::*;
use assert_matches::assert_matches;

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
fn assemble_duplicate_compact() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"123"), 3);
	x.insert(0, Bytes::from_static(b"123"), 3);
	chunks_mut(&mut x).defragment(0);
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
fn assemble_contained_compact() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"12345"), 5);
	x.insert(1, Bytes::from_static(b"234"), 3);
	chunks_mut(&mut x).defragment(0);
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
fn assemble_contains_compact() {
	let mut x = Assembler::new();
	x.insert(1, Bytes::from_static(b"234"), 3);
	x.insert(0, Bytes::from_static(b"12345"), 5);
	chunks_mut(&mut x).defragment(0);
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
fn assemble_overlapping_compact() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"123"), 4);
	x.insert(1, Bytes::from_static(b"234"), 4);
	chunks_mut(&mut x).defragment(0);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"1234");
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_complex() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"1"), 1);
	x.insert(2, Bytes::from_static(b"3"), 1);
	x.insert(4, Bytes::from_static(b"5"), 1);
	x.insert(0, Bytes::from_static(b"123456"), 6);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"123456");
	assert_matches!(x.read(32), None);
}

#[test]
fn assemble_complex_compact() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"1"), 1);
	x.insert(2, Bytes::from_static(b"3"), 1);
	x.insert(4, Bytes::from_static(b"5"), 1);
	x.insert(0, Bytes::from_static(b"123456"), 6);
	chunks_mut(&mut x).defragment(0);
	assert_matches!(x.read(32), Some(y) if &y[..] == b"123456");
	assert_matches!(x.read(32), None);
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
fn compact() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"abc"), 4);
	x.insert(3, Bytes::from_static(b"def"), 4);
	x.insert(9, Bytes::from_static(b"jkl"), 4);
	x.insert(12, Bytes::from_static(b"mno"), 4);
	chunks_mut(&mut x).defragment(0);
	assert_eq!(chunks(&x).data.len(), 2);
	assert_eq!(chunks(&x).data[0].bytes, Bytes::from_static(b"abcdef"));
	assert_eq!(chunks(&x).data[1].bytes, Bytes::from_static(b"jklmno"));
}

#[test]
fn defrag_with_missing_prefix() {
	let mut x = Assembler::new();
	x.insert(3, Bytes::from_static(b"def"), 3);
	chunks_mut(&mut x).defragment(0);
	assert_eq!(chunks(&x).data.len(), 1);
	assert_eq!(chunks(&x).data[0].offset, 3);
	assert_eq!(chunks(&x).data[0].bytes, Bytes::from_static(b"def"));
	assert!(x.read(usize::MAX).is_none());
}

#[test]
fn defrag_read_chunk() {
	let mut x = Assembler::new();
	x.insert(3, Bytes::from_static(b"def"), 4);
	x.insert(0, Bytes::from_static(b"abc"), 4);
	x.insert(7, Bytes::from_static(b"hij"), 4);
	x.insert(11, Bytes::from_static(b"lmn"), 4);
	chunks_mut(&mut x).defragment(0);
	assert_matches!(x.read(usize::MAX), Some(y) if &y[..] == b"abcdef");
	x.insert(5, Bytes::from_static(b"fghijklmn"), 9);
	assert_matches!(x.read(usize::MAX), Some(y) if &y[..] == b"ghijklmn");
	x.insert(13, Bytes::from_static(b"nopq"), 4);
	assert_matches!(x.read(usize::MAX), Some(y) if &y[..] == b"opq");
	x.insert(15, Bytes::from_static(b"pqrs"), 4);
	assert_matches!(x.read(usize::MAX), Some(y) if &y[..] == b"rs");
	assert_matches!(x.read(usize::MAX), None);
}

#[test]
fn chunks_dedup() {
	let mut x = Assembler::new();
	x.insert(3, Bytes::from_static(b"def"), 3);
	assert_eq!(x.read(usize::MAX), None);
	x.insert(0, Bytes::from_static(b"a"), 1);
	x.insert(1, Bytes::from_static(b"bcdefghi"), 9);
	x.insert(0, Bytes::from_static(b"abcd"), 4);
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"abcd")));
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"efghi")));
	assert_eq!(x.read(usize::MAX), None);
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
fn ordered_eager_discard() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"abc"), 3);
	assert_eq!(chunks(&x).data.len(), 1);
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"abc")));
	x.insert(0, Bytes::from_static(b"ab"), 2);
	assert_eq!(chunks(&x).data.len(), 0);
	x.insert(2, Bytes::from_static(b"cd"), 2);
	assert_eq!(
		chunks(&x).data.front(),
		Some(&Buffer::new(3, Bytes::from_static(b"d"), 2))
	);
}

#[test]
fn ordered_lossless_stream_is_not_rejected() {
	const FRAME_LEN: usize = 32;

	let mut x = Assembler::new();
	let data = Bytes::from(vec![0; FRAME_LEN]);
	let mut offset = 0u64;
	while offset < (2 * COMPACT_THRESHOLD * FRAME_LEN) as u64 {
		x.insert(offset, data.clone(), FRAME_LEN);
		offset += FRAME_LEN as u64;
	}
	// Contiguous data never needs dense storage's copy
	chunks(&x);
}

#[test]
fn defrag_respects_max_chunks_at_rounding_boundary() {
	let mut x = Assembler::new();
	let data = Bytes::from(vec![0; MIN_RETAINED_CHUNK_SIZE]);
	let mut offset = 0;
	// Fill with minimium sized chunks.
	for _ in 0..MAX_CHUNKS {
		x.insert(offset, data.clone(), data.len());
		offset += data.len() as u64;
	}
	// Add 1 extra chunk, defragment must coalesce the previous
	// chunks to stay within MAX_CHUNKS
	x.insert(offset, Bytes::from_static(b"x"), 1);
	chunks_mut(&mut x).defragment(0);
	assert!(chunks(&x).data.len() <= MAX_CHUNKS);
}

#[test]
fn gaps_past_max_chunks_switch_to_dense() {
	// Gapped frames whose `allocation_size` equals their length hold
	// `over_allocation` at zero, so only the chunk count triggers compaction.
	let mut x = Assembler::new();
	// Withhold offset 0 so an ordered reader can never drain anything.
	let mut offset = 1u64;
	for _ in 0..(MAX_CHUNKS * 8) {
		x.insert(offset, Bytes::from_static(b"gap"), 3);
		if let Store::Chunks(chunks) = &x.store {
			assert!(chunks.data.len() <= COMPACT_THRESHOLD + 1);
		}
		offset += 3 + 1; // 3 data bytes, 1 byte gap
	}
	dense(&x);
	// Fill every gap: the stream reads back whole, and returns to chunks
	for gap in (0..offset - 1).step_by(4) {
		x.insert(gap, Bytes::from_static(b"g"), 1);
	}
	dense(&x);
	let mut got = Vec::new();
	while let Some(chunk) = x.read(usize::MAX) {
		got.extend_from_slice(&chunk);
	}
	chunks(&x);
	assert_eq!(got, b"ggap".repeat(MAX_CHUNKS * 8));
}

#[test]
fn bounded_chunks_duplicate_flood() {
	// Duplicates against a stream already at the cap. Ordered mode does not dedup,
	// so each one pushes a chunk; they must not be rejected, or compact every frame.
	let mut x = Assembler::new();
	// Withhold offset 0 so nothing can be drained.
	for i in 0..MAX_CHUNKS as u64 {
		x.insert(1 + i * 4, Bytes::from_static(b"abc"), 3);
	}
	let mut max_len = chunks(&x).data.len();
	for _ in 0..(3 * MAX_CHUNKS) {
		x.insert(1, Bytes::from_static(b"abc"), 3);
		max_len = max_len.max(chunks(&x).data.len());
		assert!(
			chunks(&x).data.len() <= COMPACT_THRESHOLD + 1,
			"chunk count {} exceeded the bound",
			chunks(&x).data.len()
		);
	}
	// Compacting on every frame would pin the count at `MAX_CHUNKS`.
	assert!(
		max_len > MAX_CHUNKS,
		"buffer compacted on every frame (max observed len {max_len})"
	);
}

fn new_rng() -> impl Rng {
	Pcg32::from_seed(0xdeadbeefdeadbeefdeadbeefdeadbeef_u128.to_le_bytes())
}

#[track_caller]
fn chunks(x: &Assembler) -> &Chunks {
	match &x.store {
		Store::Chunks(chunks) => chunks,
		Store::Dense(_) => panic!("expected chunks, found dense storage"),
	}
}

#[track_caller]
fn chunks_mut(x: &mut Assembler) -> &mut Chunks {
	match &mut x.store {
		Store::Chunks(chunks) => chunks,
		Store::Dense(_) => panic!("expected chunks, found dense storage"),
	}
}

#[track_caller]
fn dense(x: &Assembler) -> &Dense {
	match &x.store {
		Store::Dense(dense) => dense,
		Store::Chunks(_) => panic!("expected dense storage, found chunks"),
	}
}

/// Panics unless chunks are in `Buffer::cmp` order, and dense storage covers the unread bytes
#[track_caller]
fn assert_sorted(x: &Assembler) {
	let data = match &x.store {
		Store::Chunks(chunks) => &chunks.data,
		Store::Dense(dense) => {
			assert!(!dense.bytes.is_empty());
			assert!(dense.base <= x.bytes_read && x.bytes_read - dense.base < 64);
			let end = dense.end(x.bytes_read);
			assert_eq!(dense.present.len() as u64, (end - dense.base).div_ceil(64));
			return;
		}
	};
	assert_eq!(chunks(x).buffered, data.iter().map(|b| b.bytes.len()).sum::<usize>());
	assert_eq!(
		chunks(x).allocated,
		data.iter().map(|b| b.allocation_size).sum::<usize>()
	);
	assert!(data.iter().all(|b| b.bytes.len() <= b.allocation_size));
	for i in 1..data.len() {
		assert!(
			data[i - 1] <= data[i],
			"data out of order at {i}: (offset {}, len {}) then (offset {}, len {})",
			data[i - 1].offset,
			data[i - 1].bytes.len(),
			data[i].offset,
			data[i].bytes.len(),
		);
	}
}

#[test]
fn assemble_random() {
	assert!(
		!random_stream(2048, 32, 0, 64),
		"small frames switched to dense storage"
	);
}

#[test]
fn assemble_random_dense() {
	// Frames claiming a whole packet's allocation compact early, past which gaps go dense
	assert!(random_stream(8192, 2, 1200, 4), "tiny frames stayed chunked");
}

/// Fragments arriving retransmitted and shuffled must still read back as the exact stream,
/// returning whether any run reached dense storage
fn random_stream(len: usize, max_frag: usize, allocation: usize, runs: usize) -> bool {
	let mut rng = new_rng();
	let stream: Vec<u8> = (0..len).map(|_| rng.random()).collect();
	let mut went_dense = false;
	for _ in 0..runs {
		let mut frags = Vec::new();
		let mut at = 0;
		while at < len {
			let size = rng.random_range(1..=max_frag).min(len - at);
			frags.push((at as u64, size));
			at += size;
		}
		// Retransmits are refragmented from scratch, so they overlap the original frames at
		// arbitrary boundaries rather than repeating them
		for _ in 0..frags.len() / 4 {
			let start = rng.random_range(0..len);
			let end = (start + rng.random_range(1..=2 * max_frag)).min(len);
			let mut at = start;
			while at < end {
				let size = rng.random_range(1..=max_frag).min(end - at);
				frags.push((at as u64, size));
				at += size;
			}
		}
		frags.shuffle(&mut rng);

		let mut x = Assembler::new();
		let mut delivered = vec![false; len];
		for (offset, size) in frags {
			let bytes = Bytes::copy_from_slice(&stream[offset as usize..offset as usize + size]);
			x.insert(offset, bytes, size.max(allocation));
			let is_dense = matches!(x.store, Store::Dense(_));
			went_dense |= is_dense;
			assert_sorted(&x);
			if rng.random_ratio(1, 3) {
				let max = rng.random_range(1..=64);
				drain(&mut x, max, &stream, &mut delivered);
			}
		}
		drain(&mut x, usize::MAX, &stream, &mut delivered);
		assert!(delivered.iter().all(|d| *d), "stream did not fully assemble");
		chunks(&x);
	}
	went_dense
}

/// Read `x` dry, checking chunks against `stream` and that no byte arrives twice
#[track_caller]
fn drain(x: &mut Assembler, max: usize, stream: &[u8], delivered: &mut [bool]) {
	loop {
		let start = x.bytes_read() as usize;
		let Some(chunk) = x.read(max) else { break };
		let end = start + chunk.len();
		assert_eq!(&chunk[..], &stream[start..end]);
		for d in &mut delivered[start..end] {
			assert!(!*d, "offset {start} delivered twice");
			*d = true;
		}
	}
	assert_sorted(x);
}

#[test]
fn ordered_partial_overlap() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"0123456789"), 10);
	x.insert(2, Bytes::from_static(b"23456789abcdef"), 14);
	let chunk = x.read(5).unwrap();
	assert_eq!(&chunk[..], b"01234");
	assert_sorted(&x);
	let mut got = chunk.to_vec();
	while let Some(chunk) = x.read(usize::MAX) {
		got.extend_from_slice(&chunk);
	}
	assert_eq!(&got[..], b"0123456789abcdef");
}

#[test]
fn defrag_mixed_order() {
	let mut x = Assembler::new();
	// Too badly utilized to be marked defragmented, unlike the chunk after it
	x.insert(0, Bytes::from_static(b"a"), 4096);
	x.insert(1, Bytes::from_static(b"bcdefghij"), 9);
	chunks_mut(&mut x).defragment(0);
	assert_sorted(&x);
	let mut got = Vec::new();
	while let Some(chunk) = x.read(usize::MAX) {
		got.extend_from_slice(&chunk);
	}
	assert_eq!(&got[..], b"abcdefghij");
}

#[test]
fn truncate_ordered() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"abc"), 3);
	x.insert(2, Bytes::from_static(b"cdefg"), 5);
	x.insert(6, Bytes::from_static(b"gh"), 2);
	assert_eq!(x.read(2), Some(Bytes::from_static(b"ab")));
	assert_eq!(x.unread_before(5), 3);
	x.truncate(5);
	assert_sorted(&x);
	assert_eq!(chunks(&x).buffered, 4);
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"cde")));
	assert_eq!(x.read(usize::MAX), None);
	assert_eq!(x.unread_before(5), 0);
	assert_eq!(x.unread_before(9), 4);
}

#[test]
fn compaction_discards_read_duplicates() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"0123456789"), 10);
	x.insert(2, Bytes::from_static(b"23456789abcdef"), 14);
	assert_eq!(x.read(5), Some(Bytes::from_static(b"01234")));
	// A badly over-allocated frame forces a compaction from `insert`
	x.insert(20, Bytes::from_static(b"x"), 40_000);
	assert_sorted(&x);
	// Only the unread `56789abcdef` and `x` remain
	assert_eq!(chunks(&x).buffered, 12);
	assert_eq!(chunks(&x).allocated, 12);
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"56789abcdef")));
}

#[test]
fn truncate_clamps_end() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from_static(b"abcdefgh"), 8);
	x.truncate(5);
	assert_eq!(x.end, 5);
	assert_eq!(x.read(3), Some(Bytes::from_static(b"abc")));
	// Truncating below what was already read keeps `end` at the read offset
	x.truncate(1);
	assert_eq!(x.end, 3);
	x.insert(0, Bytes::from_static(b"ab"), 2);
	assert_eq!(x.read(usize::MAX), None);
}

/// Every other byte of the first `2 * n`, so none merge
fn gapped_chunks(n: u64) -> Assembler {
	let mut x = Assembler::new();
	for i in 0..n {
		x.insert(i * 2, Bytes::from_static(b"a"), 1);
	}
	assert_eq!(chunks(&x).data.len() as u64, n);
	x
}

#[test]
fn clear_releases_the_chunk_list() {
	let mut x = gapped_chunks(1000);
	x.clear();
	assert_eq!(footprint(&x), 0);
}

#[test]
fn truncate_releases_the_chunk_list() {
	let mut x = gapped_chunks(1000);
	x.truncate(3);
	assert_sorted(&x);
	assert_eq!(footprint(&x), 2 + 2 * size_of::<Buffer>());
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"a")));
	x.truncate(0);
	assert_eq!(footprint(&x), 0);
}

#[test]
fn read_releases_the_chunk_list() {
	let mut x = gapped_chunks(1000);
	for i in 0..1000 {
		x.insert(i * 2 + 1, Bytes::from_static(b"b"), 1);
	}
	while x.read(usize::MAX).is_some() {}
	assert_eq!(x.bytes_read, 2000);
	assert!(chunks(&x).data.capacity() <= SPARE_CHUNKS);
}

/// A stream read as it arrives reuses one chunk list
#[test]
fn read_in_order_keeps_the_chunk_list() {
	let mut x = Assembler::new();
	let mut capacity = None;
	for burst in 0..10 {
		for i in 0..SPARE_CHUNKS as u64 {
			x.insert(burst * SPARE_CHUNKS as u64 + i, Bytes::from_static(b"a"), 1);
		}
		while x.read(usize::MAX).is_some() {}
		let kept = chunks(&x).data.capacity();
		assert_eq!(*capacity.get_or_insert(kept), kept);
	}
}

#[test]
fn truncate_releases_the_cut_bytes() {
	let data = Bytes::from(vec![b'a'; 10_000]);
	let mut x = Assembler::new();
	x.insert(1, data.clone(), data.len());
	// Most of the allocation is still in use
	x.truncate(9_001);
	assert!(!data.is_unique());
	assert_eq!(chunks(&x).allocated, 10_000);
	x.truncate(101);
	assert!(data.is_unique());
	assert_sorted(&x);
	assert_eq!(chunks(&x).allocated, 100);
}

/// Cutting a chunk a little at a time still releases it, whether or not compaction runs between
#[test]
fn gradual_truncation_releases_the_cut_bytes() {
	for compact in [false, true] {
		let data = Bytes::from(vec![b'a'; 100_000]);
		let mut x = Assembler::new();
		x.insert(1, data.clone(), data.len());
		let mut end = 100_000;
		while end > 200 {
			end -= end / 10;
			x.truncate(end);
			if compact {
				chunks_mut(&mut x).defragment(0);
			}
			assert_sorted(&x);
			assert!(chunks(&x).allocated as u64 <= end * 6 / 5);
		}
		assert!(data.is_unique());
	}
}

/// Dropping the bytes that justified over-allocation compacts what is left
#[test]
fn truncate_compacts_what_it_leaves() {
	let mut x = Assembler::new();
	for i in 0..100 {
		x.insert(1 + i * 2, Bytes::from_static(b"a"), 1000);
		x.insert(1000 + i * 1000, Bytes::from(vec![b'b'; 1000]), 1000);
	}
	assert_eq!(chunks(&x).allocated, 200_000);
	x.truncate(1000);
	assert_sorted(&x);
	assert_eq!((chunks(&x).buffered, chunks(&x).allocated), (100, 100));
}

/// Reading the bytes that justified over-allocation compacts what is left
#[test]
fn read_compacts_what_it_leaves() {
	let mut x = Assembler::new();
	x.insert(0, Bytes::from(vec![b'a'; 100_000]), 100_000);
	for i in 0..100 {
		x.insert(100_001 + i * 2, Bytes::from_static(b"b"), 1000);
	}
	assert_eq!(chunks(&x).allocated, 200_000);
	assert_eq!(x.read(usize::MAX).unwrap().len(), 100_000);
	assert_eq!(x.read(usize::MAX), None);
	assert_sorted(&x);
	assert_eq!((chunks(&x).buffered, chunks(&x).allocated), (100, 100));
}

/// Compaction gives each run its own allocation, so a chunk kept in place holds only its bytes
#[test]
fn compacted_runs_share_no_allocation() {
	let mut x = Assembler::new();
	x.insert(1, Bytes::from(vec![b'a'; 200]), 1000);
	x.insert(301, Bytes::from(vec![b'b'; 200]), 1000);
	chunks_mut(&mut x).defragment(0);
	assert_sorted(&x);
	assert_eq!(chunks(&x).data.len(), 2);
	assert!(chunks(&x).data.iter().all(|chunk| chunk.bytes.is_unique()));
}

/// A chunk that compaction trims below good use of its allocation is copied by the next one
#[test]
fn compaction_copies_a_trimmed_chunk() {
	let data = Bytes::from(vec![b'a'; 1000]);
	let mut x = Assembler::new();
	x.insert(1000, data.clone(), data.len());
	chunks_mut(&mut x).defragment(0);
	assert!(!data.is_unique());
	// Overlaps all but the last 200 bytes
	x.insert(800, Bytes::from(vec![b'a'; 1000]), 1000);
	chunks_mut(&mut x).defragment(0);
	assert!(data.is_unique());
	assert_sorted(&x);
	assert_eq!(chunks(&x).buffered, 1200);
}

/// Bytes held for buffered data and its bookkeeping
fn footprint(x: &Assembler) -> usize {
	match &x.store {
		Store::Chunks(chunks) => chunks.allocated + chunks.data.capacity() * size_of::<Buffer>(),
		Store::Dense(dense) => dense.bytes.capacity() + dense.present.capacity() * size_of::<u64>(),
	}
}

/// Every other 1200-byte packet of a full stream window is lost, then retransmitted
fn lossy_window(window: usize) {
	const PACKET: usize = 1200;
	// Packets coalesced into one receive batch each claim the batch's allocation
	const BATCH: usize = 64 * 1024;
	let stream: Vec<u8> = (0..window).map(|i| (i * 7 + i / 251) as u8).collect();
	let stream = Bytes::from(stream);
	let packets: Vec<_> = (0..window).step_by(PACKET).collect();
	assert!(packets.len() / 2 > MAX_CHUNKS, "too few gaps to cover the old cliff");

	let mut x = Assembler::new();
	// Offset 0 is lost too, so nothing reads until the retransmissions arrive
	for &at in packets.iter().skip(1).step_by(2) {
		let end = (at + PACKET).min(window);
		x.insert(at as u64, stream.slice(at..end), BATCH);
		assert!(
			footprint(&x) <= window * 2 + window / 4,
			"footprint {} over window {window}",
			footprint(&x)
		);
	}
	dense(&x);
	assert!(x.read(usize::MAX).is_none());
	assert!(!x.is_contiguous_to(window as u64));
	for &at in packets.iter().step_by(2) {
		let end = (at + PACKET).min(window);
		x.insert(at as u64, stream.slice(at..end), BATCH);
	}
	assert!(x.is_contiguous_to(window as u64));
	dense(&x);
	let mut got = Vec::with_capacity(window);
	while let Some(chunk) = x.read(usize::MAX) {
		got.extend_from_slice(&chunk);
	}
	assert!(got == stream, "stream did not reassemble exactly");
}

#[test]
fn lossy_4mib_window() {
	lossy_window(4 << 20);
}

#[test]
fn lossy_64mib_window() {
	lossy_window(64 << 20);
}

#[test]
fn adversarial_one_byte_gaps_stay_bounded() {
	// A peer filling its whole window with 1-byte frames and 1-byte gaps, packed many to a
	// packet so each frame claims the packet's allocation
	const WINDOW: usize = 1 << 20;
	let mut x = Assembler::new();
	let mut peak = 0;
	for at in (1..WINDOW as u64).step_by(2) {
		x.insert(at, Bytes::from_static(b"x"), 1200);
		peak = peak.max(footprint(&x));
	}
	dense(&x);
	// Dense storage is the window plus a bit per byte; allocation growth may add up to as much again
	assert!(
		peak <= 2 * (WINDOW + WINDOW / 8) + 64 * 1024,
		"peak footprint {peak} for a {WINDOW} byte window"
	);
	assert!(x.read(usize::MAX).is_none());
}

#[test]
fn dense_reads_and_truncates() {
	let mut x = Assembler::new();
	// Enough 1-byte gaps to leave chunks
	for i in 0..(COMPACT_THRESHOLD as u64 + 1) {
		x.insert(i * 2, Bytes::from_static(b"a"), 1);
	}
	dense(&x);
	let end = 2 * (COMPACT_THRESHOLD as u64 + 1);
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"a")));
	assert_eq!(x.read(usize::MAX), None);
	assert!(x.is_contiguous_to(1));
	assert!(!x.is_contiguous_to(2));
	// Fill one gap: a read runs across it up to the next
	x.insert(1, Bytes::from_static(b"ba"), 2);
	assert_eq!(x.read(1), Some(Bytes::from_static(b"b")));
	assert_eq!(x.read(usize::MAX), Some(Bytes::from_static(b"a")));
	assert_eq!(x.read(usize::MAX), None);
	assert_sorted(&x);
	// A reset keeping only what was read drops every gap, and the storage with them
	x.truncate(x.bytes_read());
	chunks(&x);
	assert_eq!(x.read(usize::MAX), None);
	assert!(x.bytes_read() < end);
}

#[test]
fn dense_truncate_keeps_gaps_below() {
	let mut x = Assembler::new();
	for i in 1..(COMPACT_THRESHOLD as u64 + 2) {
		x.insert(i * 2, Bytes::from_static(b"a"), 1);
	}
	dense(&x);
	x.truncate(101);
	assert_sorted(&x);
	assert_eq!(x.unread_before(101), 101);
	// Offsets 0, 1, 3, ... 99 are still missing
	assert!(!x.is_contiguous_to(1));
	for i in (1..101).step_by(2) {
		x.insert(i, Bytes::from_static(b"b"), 1);
	}
	x.insert(0, Bytes::from_static(b"b"), 1);
	assert_eq!(x.read(usize::MAX).map(|b| b.len()), Some(101));
	chunks(&x);
}

fn gapped_window() -> Assembler {
	let mut x = Assembler::new();
	for at in (0..8192).step_by(2) {
		x.insert(at, Bytes::from_static(b"a"), 1);
	}
	x.insert(65535, Bytes::from_static(b"a"), 1);
	dense(&x);
	x
}

#[test]
fn dense_reset_releases_capacity() {
	let mut x = gapped_window();
	x.truncate(101);
	assert!(footprint(&x) <= 2 * (101 + 16));
	assert!(!x.is_contiguous_to(101));
}

#[test]
fn dense_read_releases_capacity() {
	let mut x = gapped_window();
	x.insert(0, Bytes::from(vec![b'a'; 65533]), 65533);
	assert_eq!(x.read(usize::MAX).unwrap().len(), 65533);
	assert!(footprint(&x) <= 2 * (3 + 8));
	assert!(x.read(1).is_none());
}

#[test]
fn dense_repeated_gap_fills() {
	let mut x = gapped_window();
	x.insert(0, Bytes::from(vec![b'a'; 65536]), 65536);
	for start in (65536..98304).step_by(8192) {
		for at in (start + 1..start + 8192).step_by(2) {
			x.insert(at, Bytes::from_static(b"b"), 1);
		}
		for at in (start..start + 8192).step_by(2) {
			x.insert(at, Bytes::from_static(b"b"), 1);
		}
		dense(&x);
	}
	assert_eq!(x.read(65536).unwrap(), vec![b'a'; 65536]);
	assert_eq!(x.read(usize::MAX).unwrap(), vec![b'b'; 32768]);
	chunks(&x);
}

#[test]
fn dense_sliding_window() {
	let mut x = gapped_window();
	x.insert(0, Bytes::from(vec![0; 65536]), 65536);
	let mut expected = VecDeque::from(vec![0u8; 65536]);
	for i in 1..=32u8 {
		let at = x.bytes_read() + 65536;
		assert_eq!(x.read(4097).unwrap(), expected.drain(..4097).collect::<Vec<_>>());
		expected.extend(std::iter::repeat_n(i, 4097));
		x.insert(at, Bytes::from(vec![i; 4097]), 4097);
	}
}
