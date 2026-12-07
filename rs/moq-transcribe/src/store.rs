//! The groups the transcriber published, and the spans its runs heard.
//!
//! The transcriber is the publisher of its groups, not a cache of them: where an utterance starts
//! depends on where a run began listening, so a fresh run over a span may cut it differently and
//! never repeats its text exactly. Each group is kept for as long as the source holds the audio
//! beneath it, and a later request for its span is answered from here. The spans a run heard are
//! kept the same way, so a request into the silence between groups is answered without
//! transcribing it again.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kio::clock::Instant;

/// One published group: where it ends, and the frames it holds as written.
#[derive(Clone, Debug)]
pub(crate) struct Kept {
	pub end: u64,
	pub frames: Vec<moq_net::frame::Frame>,
}

#[derive(Debug)]
struct Entry<T> {
	value: T,
	/// When the source no longer holds the audio beneath it.
	until: Instant,
}

#[derive(Debug)]
struct Inner {
	/// Published groups by start, which never overlap.
	groups: BTreeMap<u64, Entry<Kept>>,
	/// Spans a run heard, by start, merged so none overlap or touch.
	heard: BTreeMap<u64, Entry<u64>>,
	/// Where the running live session started listening, which a gap run stops short of.
	live: Option<u64>,
	retention: Duration,
}

impl Inner {
	fn prune(&mut self, now: Instant) {
		self.groups.retain(|_, entry| entry.until > now);
		self.heard.retain(|_, entry| entry.until > now);
	}
}

/// What the transcriber published and heard, shared by the live session and every fill.
#[derive(Clone, Debug)]
pub(crate) struct Store {
	inner: Arc<Mutex<Inner>>,
}

impl Store {
	/// A store keeping what it is given for `retention`: at least as long as the source holds the
	/// audio beneath it, and as the track's cache holds the groups.
	pub fn new(retention: Duration) -> Self {
		Self {
			inner: Arc::new(Mutex::new(Inner {
				groups: BTreeMap::new(),
				heard: BTreeMap::new(),
				live: None,
				retention,
			})),
		}
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
		let mut inner = self.inner.lock().expect("never poisoned");
		inner.prune(kio::clock::now());
		inner
	}

	/// Keep the group published at `start`, and count its span as heard.
	pub fn insert(&self, start: u64, kept: Kept) {
		let end = kept.end;
		{
			let mut inner = self.lock();
			let until = kio::clock::now().saturating_add(inner.retention);
			inner.groups.insert(start, Entry { value: kept, until });
		}
		self.hear(start..end);
	}

	/// Count `span` as heard: a run listened to it, so every group starting in it is kept.
	pub fn hear(&self, span: Range<u64>) {
		if span.is_empty() {
			return;
		}
		let mut inner = self.lock();
		let until = kio::clock::now().saturating_add(inner.retention);
		let (mut start, mut end) = (span.start, span.end);
		// Absorb every span this one overlaps or touches.
		let touching: Vec<u64> = inner
			.heard
			.range(..=end)
			.filter(|(from, entry)| entry.value >= start || **from >= start)
			.map(|(from, _)| *from)
			.collect();
		for from in touching {
			let entry = inner.heard.remove(&from).expect("listed above");
			start = start.min(from);
			end = end.max(entry.value);
		}
		inner.heard.insert(start, Entry { value: end, until });
	}

	/// The group containing `time`: starting at or before it and ending after it.
	pub fn containing(&self, time: u64) -> Option<(u64, Kept)> {
		let inner = self.lock();
		let (start, entry) = inner.groups.range(..=time).next_back()?;
		(*start == time || entry.value.end > time).then(|| (*start, entry.value.clone()))
	}

	/// The groups starting in `span`, oldest first.
	pub fn groups(&self, span: Range<u64>) -> Vec<(u64, Kept)> {
		self.lock()
			.groups
			.range(span)
			.map(|(start, entry)| (*start, entry.value.clone()))
			.collect()
	}

	/// Whether a run heard `time`.
	pub fn heard(&self, time: u64) -> bool {
		let inner = self.lock();
		inner
			.heard
			.range(..=time)
			.next_back()
			.is_some_and(|(_, entry)| entry.value > time)
	}

	/// The parts of `span` no run heard, oldest first.
	pub fn unheard(&self, span: Range<u64>) -> Vec<Range<u64>> {
		let inner = self.lock();
		let mut gaps = Vec::new();
		let mut at = span.start;
		// The heard span containing the start, if any, then every one starting inside.
		let before = inner.heard.range(..=span.start).next_back();
		let inside = inner.heard.range(span.start.saturating_add(1)..span.end);
		for (from, entry) in before.into_iter().chain(inside) {
			if *from > at {
				gaps.push(at..(*from).min(span.end));
			}
			at = at.max(entry.value);
			if at >= span.end {
				break;
			}
		}
		if at < span.end {
			gaps.push(at..span.end);
		}
		gaps
	}

	/// Where the latest heard span at or before `time` ends, which a run into `time` starts
	/// publishing at: no kept group reaches past it.
	pub fn floor(&self, time: u64) -> u64 {
		let inner = self.lock();
		inner
			.heard
			.range(..=time)
			.next_back()
			.map_or(0, |(_, entry)| entry.value.min(time))
	}

	/// Where the next heard span after `time` starts, or the live session's start past it: a run
	/// into `time` stops there.
	pub fn ceiling(&self, time: u64) -> Option<u64> {
		let inner = self.lock();
		let heard = inner
			.heard
			.range(time.saturating_add(1)..)
			.next()
			.map(|(from, _)| *from);
		let live = inner.live.filter(|live| *live > time);
		match (heard, live) {
			(Some(heard), Some(live)) => Some(heard.min(live)),
			(heard, live) => heard.or(live),
		}
	}

	/// Where the latest kept group ends: a live session's groups start no earlier.
	pub fn end(&self) -> u64 {
		let inner = self.lock();
		inner
			.groups
			.values()
			.next_back()
			.map_or(0, |entry| entry.value.end)
			.max(inner.heard.values().next_back().map_or(0, |entry| entry.value))
	}

	/// Mark a live session listening from `start`, or none.
	pub fn live(&self, start: Option<u64>) {
		self.lock().live = start;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn kept(end: u64) -> Kept {
		Kept {
			end,
			frames: Vec::new(),
		}
	}

	#[tokio::test(start_paused = true)]
	async fn heard_spans_merge_and_leave_gaps() {
		let store = Store::new(Duration::from_secs(60));
		store.hear(10..20);
		store.hear(30..40);
		store.hear(20..25);
		assert_eq!(store.unheard(0..50), vec![0..10, 25..30, 40..50]);
		assert_eq!(store.unheard(12..18), Vec::<Range<u64>>::new());
		assert_eq!(store.unheard(15..35), vec![25..30]);
		assert!(store.heard(10) && store.heard(24) && !store.heard(25));
		assert_eq!(store.floor(27), 25);
		assert_eq!(store.floor(15), 15);
		assert_eq!(store.ceiling(27), Some(30));
		assert_eq!(store.ceiling(45), None);
	}

	#[tokio::test(start_paused = true)]
	async fn a_group_is_found_by_any_time_in_it() {
		let store = Store::new(Duration::from_secs(60));
		store.insert(100, kept(200));
		assert_eq!(store.containing(150).map(|(start, _)| start), Some(100));
		assert!(store.containing(200).is_none());
		assert_eq!(store.groups(0..101).len(), 1);
		assert!(store.heard(150));
		assert_eq!(store.end(), 200);
	}

	#[tokio::test(start_paused = true)]
	async fn the_live_session_bounds_a_run() {
		let store = Store::new(Duration::from_secs(60));
		store.live(Some(500));
		assert_eq!(store.ceiling(100), Some(500));
		store.hear(200..300);
		assert_eq!(store.ceiling(100), Some(200));
		store.live(None);
		assert_eq!(store.ceiling(300), None);
	}

	#[tokio::test(start_paused = true)]
	async fn what_the_source_no_longer_holds_is_forgotten() {
		let store = Store::new(Duration::from_secs(60));
		store.insert(100, kept(200));
		tokio::time::advance(Duration::from_secs(61)).await;
		assert!(store.containing(150).is_none());
		assert!(!store.heard(150));
	}
}
