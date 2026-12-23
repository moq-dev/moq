use super::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

/// What a log's segments really occupy, but for the list of them.
fn slots<T>(log: &Log<T>, writer: &Writer<T>) -> usize {
	let slots = log.read();
	let segments = slots.0.segments.iter().chain(&writer.spare);
	segments.map(|segment| segment.capacity()).sum()
}

/// Every slot of the first thousand falls in exactly one segment, sized as documented.
#[test]
fn segments_tile_the_slots() {
	let sizes: Vec<usize> = (0..7).map(|at| segment_start(at + 1) - segment_start(at)).collect();
	assert_eq!(sizes, [4, 8, 16, 32, 64, 64, 64]);
	for offset in 0..1000 {
		let at = segment_of(offset);
		assert!((segment_start(at)..segment_start(at + 1)).contains(&offset), "{offset}");
	}
}

#[derive(Clone, Debug)]
enum Op {
	Reserve,
	Push(usize),
	/// Evict up to this far past the base.
	Evict(usize),
}

fn op() -> impl Strategy<Value = Op> {
	prop_oneof![
		Just(Op::Reserve),
		(1..100usize).prop_map(Op::Push),
		(0..150usize).prop_map(Op::Evict),
	]
}

proptest! {
	#![proptest_config(ProptestConfig {
		cases: if cfg!(miri) { 4 } else { 512 },
		failure_persistence: None,
		..ProptestConfig::default()
	})]

	/// Whatever the writes and evictions, the log holds exactly what a map does, an eviction
	/// returns exactly what it took, in order, and the heap counted without the lock is what
	/// the segments occupy, before and after an eviction it predicts.
	#[test]
	fn matches_a_map(start in prop_oneof![Just(0), 0..1000usize, usize::MAX - 200..usize::MAX - 1], ops in proptest::collection::vec(op(), 1..40)) {
		let log = Log::default();
		let mut writer = Writer::default();
		let mut model = BTreeMap::new();
		let (mut base, mut end) = (0, 0);
		if start > 0 {
			prop_assert_eq!(writer.evict(&log, start).iter().count(), 0);
			(base, end) = (start, start);
		}
		for op in ops {
			match op {
				Op::Reserve => {
					let before = writer.heap();
					let grown = writer.reserve();
					prop_assert_eq!(writer.heap() - before, grown);
				}
				Op::Push(count) => {
					for _ in 0..count.min(usize::MAX - 1 - end) {
						writer.push(&log, Arc::new(end));
						model.insert(end, end);
						end += 1;
					}
				}
				Op::Evict(past) => {
					let index = base.saturating_add(past).min(usize::MAX - 1);
					let predicted = writer.heap_after(index);
					let evicted: Vec<usize> = writer.evict(&log, index).iter().map(|value| **value).collect();
					let kept = model.split_off(&index);
					let taken = std::mem::replace(&mut model, kept);
					prop_assert_eq!(evicted, taken.into_values().collect::<Vec<_>>());
					base = index;
					end = end.max(index);
					prop_assert_eq!(writer.heap(), predicted);
				}
			}
			prop_assert_eq!((writer.base(), writer.end()), (base, end));
			prop_assert!(log.read_from(end).is_none(), "nothing to read at the end");
			prop_assert_eq!(log.read_from(base).is_some(), base < end);
			let read = log.read();
			for index in base.saturating_sub(2)..end.saturating_add(2) {
				prop_assert_eq!(read.get(index).map(|value| **value), model.get(&index).copied());
			}
			let live = read.0.segments.len() + usize::from(writer.spare.is_some());
			drop(read);
			let heap = slots(&log, &writer) * size_of::<Option<Arc<usize>>>() + live * Writer::<Arc<usize>>::LINK;
			// Near the end of the index space the last segment's slots past it go uncounted.
			match end > usize::MAX - 200 {
				true => prop_assert!(writer.heap() <= heap),
				false => prop_assert_eq!(writer.heap(), heap),
			}
		}
	}
}

/// A log of one entry at a time, as a group of one frame is, allocates nothing.
#[test]
fn a_lone_entry_is_inline() {
	let log = Log::default();
	let mut writer = Writer::default();
	for index in 0..10 {
		writer.reserve();
		writer.push(&log, index);
		assert_eq!(writer.heap(), 0);
		assert_eq!(slots(&log, &writer), 0);
		assert_eq!(log.read().get(index), Some(&index));
		assert_eq!(writer.evict(&log, index + 1).iter().count(), 1);
	}
}

/// An entry dropped by an eviction may itself read the log, so none drops under the lock.
#[test]
fn evicted_entries_drop_unlocked() {
	struct Entry(Arc<Log<Entry>>);
	impl Drop for Entry {
		fn drop(&mut self) {
			assert!(self.0.slots.try_write().is_ok(), "dropped under the lock");
		}
	}
	let log = Arc::new(Log::default());
	let mut writer = Writer::default();
	for _ in 0..100 {
		writer.push(&log, Entry(log.clone()));
	}
	// Part of a segment, whole segments and part of the next, then the rest.
	for index in [3, 50, 100] {
		writer.evict(&log, index);
	}
	assert_eq!(Arc::strong_count(&log), 1);
}

/// A reader racing the writer finds each entry it is owed: from one it found, the next is
/// there, not committed yet, or below the base, and it always holds its own index.
#[test]
fn racing_readers_see_whole_entries() {
	const ENTRIES: usize = if cfg!(miri) { 200 } else { 20_000 };
	const KEPT: usize = 70;
	let log = Log::<Box<usize>>::default();
	let done = AtomicBool::new(false);
	std::thread::scope(|scope| {
		for _ in 0..3 {
			scope.spawn(|| {
				let mut seen = HashSet::new();
				let mut next = 0;
				loop {
					let last = done.load(Ordering::Acquire);
					let read = log.read();
					next = next.max(read.0.span.base);
					while let Some(value) = read.get(next) {
						assert_eq!(**value, next);
						assert!(seen.insert(next));
						next += 1;
					}
					assert_eq!(next, read.0.span.end, "a gap below the end");
					if last {
						break;
					}
				}
				assert_eq!(next, ENTRIES);
			});
		}
		let mut writer = Writer::default();
		for index in 0..ENTRIES {
			writer.push(&log, Box::new(index));
			writer.evict(&log, (index + 1).saturating_sub(KEPT));
		}
		done.store(true, Ordering::Release);
	});
}
