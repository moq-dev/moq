//! Run the same lifecycle with both storage implementations. The feature matrix
//! compares the observations, including which lookups were empty versus evicted.

use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

use super::{Evicted, Reader, Writer};

struct Entry {
	index: u64,
	drops: Arc<AtomicUsize>,
}

impl Drop for Entry {
	fn drop(&mut self) {
		assert_eq!(self.drops.fetch_add(1, Ordering::Relaxed), 0);
	}
}

#[test]
fn storage_trace() {
	fn send_sync<T: Send + Sync>() {}
	send_sync::<Writer<Entry>>();
	send_sync::<Reader<Entry>>();

	let mut writer = Writer::<Entry>::new(5);
	// The last reader drops the private collector. No global pins or
	// assumptions about when collection runs enter the comparison.
	#[cfg(feature = "unsafe")]
	{
		Arc::get_mut(&mut writer.shared).unwrap().collector = Some(super::epoch::Collector::new());
	}
	let mut reader = writer.reader();
	let mut other = reader.clone();
	let drops = [(); 4].map(|_| Arc::new(AtomicUsize::new(0)));
	let mut trace = Vec::new();
	let mut observe = |index| {
		let result = other.read().get(index).map(|entry| entry.map(|entry| entry.index));
		trace.push((index, result));
		result
	};
	let push = |writer: &mut Writer<Entry>, slot: usize| {
		let before = writer.heap();
		let index = writer.end();
		writer.reserve();
		let charge = writer.heap();
		assert!(charge >= before);
		writer.reserve();
		assert_eq!(writer.heap(), charge);
		assert!(writer.get(index).is_none());
		writer.push(Entry {
			index,
			drops: drops[slot].clone(),
		});
		assert_eq!(writer.heap(), charge);
		assert_eq!(writer.get(index).unwrap().index, index);
	};

	let empty = writer.heap();
	assert_eq!(observe(5), Ok(None));
	push(&mut writer, 0);
	assert_eq!(writer.heap(), Writer::<Entry>::HEAP);
	push(&mut writer, 1);
	let mut read = reader.read();
	let held = read.get(5).unwrap().unwrap();
	writer.reserve();
	let before = writer.heap();
	writer.evict(6);
	assert!(writer.heap() <= before);
	let reserved = writer.heap();
	writer.reserve();
	assert_eq!(writer.heap(), reserved);
	assert_eq!(observe(7), Ok(None));
	assert!(writer.get(5).is_none());
	assert_eq!(observe(5), Err(Evicted));
	assert_eq!(observe(6), Ok(Some(6)));
	writer.evict(12);
	assert_eq!(writer.heap(), empty);
	writer.reserve();
	writer.evict(writer.end());
	assert_eq!(writer.heap(), empty);
	assert_eq!(observe(11), Err(Evicted));
	push(&mut writer, 2);
	assert_eq!(observe(12), Ok(Some(12)));
	assert_eq!(held.index, 5);
	assert_eq!(drops[0].load(Ordering::Relaxed), 0);
	assert!(read.get(5).is_err());
	push(&mut writer, 3);
	let last = read.get(13).unwrap().unwrap();
	drop(writer);
	assert_eq!(observe(13), Err(Evicted));
	assert_eq!(observe(14), Ok(None));
	assert_eq!(last.index, 13);
	assert_eq!(drops[3].load(Ordering::Relaxed), 0);
	drop(read);
	drop((reader, other));
	let destroyed = drops.map(|count| count.load(Ordering::Relaxed));
	assert_eq!(destroyed, [1; 4]);
	if let Some(dir) = std::env::var_os("STORAGE_TRACE_DIR") {
		std::fs::write(
			std::path::PathBuf::from(dir).join("log"),
			format!("{trace:?} {destroyed:?}\n"),
		)
		.unwrap();
	}
}

/// Readers on other threads see every entry the writer published, in order, while
/// it evicts behind them.
#[test]
fn concurrent_readers_see_every_entry() {
	// Miri takes minutes over the full run; a tenth still evicts under the readers.
	const ENTRIES: u64 = if cfg!(miri) { 1_000 } else { 10_000 };
	let mut writer = Writer::new(0);
	let readers: Vec<_> = (0..4)
		.map(|_| {
			let mut reader = writer.reader();
			std::thread::spawn(move || {
				for index in 0..ENTRIES {
					while let Ok(entry) = reader.read().get(index) {
						if let Some(value) = entry {
							assert_eq!(*value, index);
							break;
						}
						std::thread::yield_now();
					}
				}
			})
		})
		.collect();
	for i in 0..ENTRIES {
		writer.push(i);
		if i % 100 == 0 {
			writer.evict(i.saturating_sub(500));
		}
	}
	for reader in readers {
		reader.join().unwrap();
	}
}

/// `evictions` names the heap each eviction leaves, whichever index it runs to: the last
/// step at or below it, or none freed before the first step.
#[test]
fn evictions_predict_heap() {
	// A log of `len` entries after evicting `cut` of them, reserved for another if `reserve`.
	fn log(len: u64, cut: u64, reserve: bool) -> Writer<u64> {
		let mut writer = Writer::new(3);
		for index in 0..len {
			writer.push(index);
		}
		writer.evict(3 + cut);
		if reserve {
			writer.reserve();
		}
		writer
	}

	let lens: &[u64] = if cfg!(miri) {
		&[0, 1, 5, 70]
	} else {
		&[0, 1, 2, 5, 64, 65, 130, 300]
	};
	for &len in lens {
		for cut in [0, len / 3, len] {
			for reserve in [false, true] {
				let writer = log(len, cut, reserve);
				let steps: Vec<_> = writer.evictions().collect();
				assert!(
					steps
						.windows(2)
						.all(|pair| pair[0].index < pair[1].index && pair[0].heap_after > pair[1].heap_after),
					"one step per index, in order, each freeing more"
				);
				assert!(
					steps.iter().all(|step| step.heap_after < writer.heap()),
					"each step frees heap"
				);
				// Evicting to the base does something only to an empty log.
				let first = match writer.base() == writer.end() {
					true => writer.base(),
					false => writer.base() + 1,
				};
				for index in first..=writer.end() {
					let expected = steps
						.iter()
						.rev()
						.find(|step| step.index <= index)
						.map_or(writer.heap(), |step| step.heap_after);
					let mut evicted = log(len, cut, reserve);
					evicted.evict(index);
					assert_eq!(
						evicted.heap(),
						expected,
						"len {len}, cut {cut}, reserve {reserve}, evicting to {index}"
					);
				}
			}
		}
	}
}
