use super::*;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

// A fake weak handle: liveness is a shared flag, identity is the `Arc` pointer.
#[derive(Clone)]
struct Fake(Arc<AtomicBool>);

impl Fake {
	fn open() -> Self {
		Self(Arc::new(AtomicBool::new(false)))
	}

	fn close(&self) {
		self.0.store(true, Ordering::SeqCst);
	}
}

impl WeakEntry for Fake {
	fn is_closed(&self) -> bool {
		self.0.load(Ordering::SeqCst)
	}
	fn same_channel(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}

#[test]
fn get_ignores_closed() {
	let mut cache = WeakCache::default();
	let entry = Fake::open();
	cache.insert("a", entry.clone());
	assert!(cache.get("a").is_some());

	entry.close();
	assert!(cache.get("a").is_none(), "a closed entry must not resolve");
}

#[test]
fn removals_release_handles_without_followup() {
	for conditional in [false, true] {
		let mut cache = WeakCache::default();
		let entry = Fake::open();
		let weak = Arc::downgrade(&entry.0);
		for key in 0..1000 {
			cache.insert(key, Fake::open());
		}
		cache.insert(1000, entry);
		let removed = if conditional {
			cache.remove_if(&1000, |_| true)
		} else {
			cache.remove(&1000)
		};
		assert!(removed.is_some());
		drop(removed);
		assert!(weak.upgrade().is_none(), "the idle cache still pins a removed handle");
	}
}

/// Owners leaving one by one, live or closed, with nothing inserted after them: each
/// removal leaves a successor's entry alone without scanning the cache.
#[test]
fn owners_leaving_preserve_the_successor() {
	let mut cache = WeakCache::default();
	let entries: Vec<Fake> = (0..1000).map(|_| Fake::open()).collect();
	for (i, entry) in entries.iter().enumerate() {
		cache.insert(i, entry.clone());
	}

	// A successor holds key 0: its predecessor's removal finds someone else's entry.
	entries[0].close();
	let successor = Fake::open();
	cache.insert(0, successor.clone());
	assert!(cache.remove_if(&0, |entry| entry.same_channel(&entries[0])).is_none());
	assert!(cache.get(&0).expect("the successor stays").same_channel(&successor));

	for (i, entry) in entries.iter().enumerate().skip(1) {
		assert!(cache.remove_if(&i, |current| current.same_channel(entry)).is_some());
	}
	assert_eq!(cache.len(), 1, "only the successor is left");
}

#[test]
fn distinct_one_shot_paths_stay_bounded() {
	// The reported leak: many distinct keys, each served once then closed and never
	// requested again. Amortized GC must keep the map bounded rather than growing per key.
	let mut cache = WeakCache::default();
	for i in 0..1000 {
		let entry = Fake::open();
		cache.insert(i, entry.clone());
		entry.close();
	}
	assert!(cache.len() <= GC_PROBE + 1, "map grew unbounded: {}", cache.len());
}

#[test]
fn same_key_churn_does_not_leak() {
	// Re-serving the same key with a fresh handle after the old one closed must replace its
	// old slot, without accumulating superseded handles.
	let mut cache = WeakCache::default();
	for _ in 0..1000 {
		let entry = Fake::open();
		cache.insert("hot", entry.clone());
		entry.close();
	}
	assert_eq!(cache.len(), 1, "one key must map to at most one entry");
}

#[test]
fn insert_dedups_live_replaces_closed() {
	let mut cache = WeakCache::default();
	let first = Fake::open();
	assert!(
		cache.insert("a", first.clone()).is_none(),
		"first insert takes the slot"
	);

	// A live entry is kept: the racing insert gets it back and is not applied.
	let second = Fake::open();
	let existing = cache.insert("a", second.clone()).expect("live entry returned");
	assert!(existing.same_channel(&first), "the existing live entry wins");
	assert!(cache.get("a").expect("still present").same_channel(&first));

	// Once the live entry closes, the name is free and a fresh insert replaces it.
	first.close();
	let third = Fake::open();
	assert!(cache.insert("a", third.clone()).is_none(), "closed entry is replaced");
	assert!(cache.get("a").expect("present").same_channel(&third));
}
