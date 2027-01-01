//! `slab_store` from safe Rust, where every byte that a reader still has has to stay as it was written.

mod cases;

use parity::{SliceRef, StreamSlab};

fn fold(hash: u64, word: u64) -> u64 {
	(hash ^ word).wrapping_mul(0x100000001b3)
}

fn front(bytes: &[u8], len: usize) -> &[u8] {
	&bytes[..len.min(bytes.len())]
}

/// What `store_cases` does in Rattle, but each call crosses from safe Rust.
fn from_safe_rust(bytes: &[u8]) -> u64 {
	let mut store = StreamSlab::new(64, 4);
	let mut held: Vec<(SliceRef, Vec<u8>)> = Vec::new();
	let mut hash: u64 = 0xcbf29ce484222325;
	for (at, it) in bytes.iter().enumerate() {
		let number = usize::from(it / 8);
		let source = front(&bytes[at + 1..], number * 3);
		let answer = match it % 8 {
			0 | 1 => store.append(source).map_or(1000, |piece| {
				let len = piece.len();
				held.push((piece, front(source, len as usize).to_vec()));
				len.into()
			}),
			2 => store.append_whole(source).map_or(1000, |piece| {
				held.push((piece, source.to_vec()));
				1
			}),
			3 => held.last_mut().map_or(1001, |(piece, wanted)| {
				let count = store.extend(piece, source);
				wanted.extend_from_slice(front(source, count as usize));
				count.into()
			}),
			4 => match (held.get(number), held.first()) {
				(Some((piece, wanted)), _) => {
					let start = number.min(wanted.len());
					let wanted = wanted[start..].to_vec();
					store
						.slice(piece, start as u32, wanted.len() as u32)
						.map_or(1000, |piece| {
							held.push((piece, wanted));
							2
						})
				}
				(None, Some((piece, _))) => store.slice(piece, 1, piece.len()).is_some().into(),
				(None, None) => 1001,
			},
			5 => match store.tail(number as u32) {
				Some(tail) => {
					let count = tail.len().min(source.len());
					tail[..count].copy_from_slice(&source[..count]);
					store.publish(count as u32).map_or(1000, |piece| {
						held.push((piece, source[..count].to_vec()));
						count as u64
					})
				}
				None => 1001,
			},
			6 if number == 31 => {
				store.trim();
				0
			}
			_ if number < held.len() => {
				store.release(held.swap_remove(number).0);
				1
			}
			_ => 0,
		};
		if held.len() > 12 {
			store.release(held.swap_remove(0).0);
		}
		hash = fold(fold(hash, answer), store.allocated());
		for (piece, wanted) in &held {
			let found = store.get(piece).expect("ours");
			assert_eq!(found, wanted);
			hash = found
				.iter()
				.fold(fold(hash, found.len() as u64), |hash, it| fold(hash, (*it).into()));
		}
	}
	hash | 1
}

/// `store_cases` compares its copies too, and answers 0 if a byte changed.
#[test]
fn a_store_agrees_from_safe_rust() {
	cases::agree("store_cases", from_safe_rust);
}

/// Changing slab size must retire idle lane slabs rather than orphaning them permanently.
#[test]
fn set_size_retires_idle_lane_slabs() {
	let mut store = StreamSlab::new(64, 4);
	let s1 = store.append(b"stream").expect("stream slab");
	let s2 = store.append_whole(b"small").expect("small slab");
	assert_eq!(store.slabs(), 2);
	assert_eq!(store.allocated(), 128);
	store.release(s1);
	store.release(s2);
	assert_eq!(store.in_use(), 0);
	// Both slabs are still current lane slabs with readers == 0.
	store.set_size(128);
	// Requesting >64 bytes on both lanes (`tail(100)` for `Lane::Stream`, `append_whole` for `Lane::Small`)
	// forces both lanes through `open` -> `retire_idle` -> `reuse`, retiring and resizing the old 64-byte
	// idle lane slabs instead of orphaning them (still 2 slabs total, 256 bytes allocated, not 4 slabs / 384 bytes).
	let tail = store.tail(100).expect("new stream slab tail");
	tail[..100].fill(0xaa);
	let s3 = store.publish(100).expect("published stream slab");
	let s4 = store.append_whole(&[0xbb; 100]).expect("new small slab");
	assert_eq!(store.slabs(), 2, "idle lane slabs were orphaned instead of reused after set_size");
	assert_eq!(store.allocated(), 256, "old 64-byte lane slab buffers remained allocated after set_size");
	assert_eq!(store.get(&s3), Some(&[0xaa; 100][..]));
	assert_eq!(store.get(&s4), Some(&[0xbb; 100][..]));
	store.release(s3);
	store.release(s4);
	store.trim();
	assert_eq!(store.in_use(), 0);
	assert_eq!(store.allocated(), 0, "idle lane slabs orphaned after set_size");

	// Also verify set_size while a lane slab is still in use: no double-free, bytes remain intact,
	// and releasing + trim cleans up everything.
	let live = store.append(b"still-live").expect("live slab");
	store.set_size(256);
	let next = store.append(b"bigger").expect("bigger slab");
	assert_eq!(store.get(&live), Some(&b"still-live"[..]));
	assert_eq!(store.get(&next), Some(&b"bigger"[..]));
	store.release(live);
	store.release(next);
	store.trim();
	assert_eq!(store.in_use(), 0);
	assert_eq!(store.allocated(), 0);
}

/// `release_and_free` must free earlier warm slabs left in `free` by regular `release()`.
#[test]
fn release_and_free_frees_earlier_warm_slabs() {
	let mut store = StreamSlab::new(64, 8);
	// Allocate 5 distinct slabs by filling each 64-byte slab completely.
	let a = store.append(&[1u8; 64]).expect("slab a");
	let b = store.append(&[2u8; 64]).expect("slab b");
	let c = store.append(&[3u8; 64]).expect("slab c");
	let d = store.append(&[4u8; 64]).expect("slab d");
	let e = store.append(&[5u8; 64]).expect("slab e");
	assert_eq!(store.allocated(), 5 * 64);

	// Regular releases push warm slabs onto `free` without freeing their buffers.
	store.release(a);
	store.release(b);
	store.release(c);
	assert_eq!(store.allocated(), 5 * 64);

	// With `e` still live (not idle), release_and_free(d) keeps at most 1 warm slab (`d`) in `free`
	// and discards all earlier warm slabs (`a`, `b`, `c`).
	store.release_and_free(d);
	assert_eq!(store.in_use(), 1);
	assert_eq!(
		store.allocated(),
		2 * 64,
		"expected 1 warm slab + 1 live slab, got allocated={}",
		store.allocated()
	);
	assert_eq!(store.get(&e), Some(&[5u8; 64][..]));

	// Once the final live ref (`e`, the current `stream` lane slab) is released with release_and_free,
	// the store is idle so the warm slab in `free` (`d`) is also freed, leaving only `self.stream` (64 B).
	store.release_and_free(e);
	assert_eq!(store.in_use(), 0);
	assert_eq!(store.allocated(), 64, "only current stream lane slab should remain warm");
	store.trim();
	assert_eq!(store.allocated(), 0);
}
