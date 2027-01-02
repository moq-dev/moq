use futures_util::{FutureExt, StreamExt, stream};

use super::*;
use crate::layout::{Entry, Frame, Object, Table};

fn read(chunks: impl Stream<Item = Bytes> + Unpin, size: u64, timed: bool) -> Result<Summary> {
	Summary::read(chunks.map(Ok), size, timed)
		.now_or_never()
		.expect("every chunk is ready")
}

/// Two long-running groups and a short last one, with fields of every length.
fn object(end: Option<u64>) -> Object {
	let entry = |sequence: u64, sizes: &[usize], end| Entry {
		sequence,
		end,
		frames: (sequence..)
			.zip(sizes)
			.map(|(pts, size)| Frame {
				timestamp: Some(pts),
				payload: vec![sequence as u8; *size].into(),
			})
			.collect(),
	};
	Object {
		frame_start: 20_000,
		entries: vec![
			entry(5, &[300, 0, 7], Some(90)),
			entry(1 << 40, &[1, 70_000], Some(u64::MAX)),
			entry(1 << 41, &[3, 3], end),
		],
		skips: Some(vec![20..30, 40..41, 1000..1 << 30]),
	}
}

/// However a store splits an object, its summary is what its whole table says.
#[test]
fn any_split_reads_the_same() {
	for end in [None, Some(1 << 50)] {
		let object = object(end);
		let bytes = object.encode(3, true).unwrap();
		let size = bytes.len() as u64;
		let table = Table::decode(&bytes, size, true).unwrap().unwrap();
		let expected = Summary {
			start: table.start().unwrap(),
			last: 1 << 41,
			next: table.next().unwrap(),
		};
		let len = table.entries[0].payload.start as usize;
		// Every chunk length shorter than a field and longer, then a cut at every offset.
		for chunk in 1..=len {
			let chunks = (0..len).step_by(chunk).map(|at| bytes.slice(at..len.min(at + chunk)));
			assert_eq!(read(stream::iter(chunks), size, true).unwrap(), expected, "{chunk}");
		}
		for cut in 0..=len {
			let chunks = [bytes.slice(..cut), Bytes::new(), bytes.slice(cut..)];
			assert_eq!(read(stream::iter(chunks), size, true).unwrap(), expected, "{cut}");
		}
		// The payload is never asked for, and a table cut short is refused.
		let whole = stream::iter([bytes.slice(..len)]).chain(stream::poll_fn(|_| panic!("read past the table")));
		assert_eq!(read(whole, size, true).unwrap(), expected);
		for short in 0..len {
			let chunks = stream::iter([bytes.slice(..short)]);
			assert!(matches!(read(chunks, size, true), Err(Error::Table)), "{short}");
		}
		assert!(matches!(
			read(stream::iter([bytes.clone()]), size + 1, true),
			Err(Error::Table)
		));
	}
}

/// The one thing a summary lets through that a table does not: a skip run over an entry between the
/// first and the last, which a consumer still refuses.
#[test]
fn only_a_skipped_middle_entry_goes_unnoticed() {
	// Version 3, groups 2, 5, and 9 of one empty frame each, then one skip run.
	let object = |frame_start, gap, more| {
		Bytes::from(vec![
			3,
			frame_start,
			3,
			2,
			0,
			1,
			0,
			2,
			0,
			1,
			0,
			3,
			0,
			1,
			0,
			1,
			gap,
			more,
		])
	};
	let refused = |bytes: &Bytes| {
		let size = bytes.len() as u64;
		crate::fuzz::summary(bytes, false);
		let table = Table::decode(bytes, size, false).is_err();
		(table, read(stream::iter([bytes.clone()]), size, false).is_err())
	};
	assert_eq!(refused(&object(0, 6, 2)), (false, false), "6..9 is between entries");
	assert_eq!(refused(&object(0, 1, 1)), (true, true), "1..3 crosses the first entry");
	assert_eq!(refused(&object(0, 2, 0)), (true, true), "2..3 skips the first entry");
	assert_eq!(refused(&object(0, 4, 2)), (true, false), "4..7 covers the middle one");
	assert_eq!(refused(&object(0, 6, 3)), (true, true), "6..10 covers the last one");
	assert_eq!(refused(&object(1, 1, 0)), (true, true), "1..2 is before a continuation");
}
