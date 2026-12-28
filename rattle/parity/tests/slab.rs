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
