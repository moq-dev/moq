//! Best-effort diagnostics for local publishers. Never retain frame bytes or a producer.
use super::{Arc, Info, Mutex, PoisonError, TrackWeak, VecDeque};
use bytes::Buf;
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(in super::super) struct Recent(VecDeque<Arc<Entry>>);

struct Entry {
	name: Arc<str>,
	history: Mutex<History>,
}

#[derive(Default)]
struct History {
	info: Option<Info>,
	end: Option<u64>,
	last: Option<(u64, u64)>,
}

pub(in super::super) struct Check {
	rewind_reported: AtomicBool,
	end_reported: AtomicBool,
	entry: Arc<Entry>,
	// Clones can complete their first frames in a different order from group creation.
	// Compare only against the preceding publication, never a concurrent append.
	previous: Option<(u64, u64)>,
}

impl Recent {
	pub(in super::super) fn attach(&mut self, track: &TrackWeak) {
		dispatch!(&track.state, |channel| self.attach_state(track, &channel.read()));
	}

	fn attach_state<B>(&mut self, track: &TrackWeak, state: &super::State<B>) {
		state.reuse.get_or_init(|| {
			let entry = self
				.0
				.iter()
				.position(|e| e.name == *track.name())
				.and_then(|i| self.0.remove(i))
				.unwrap_or_else(|| {
					Arc::new(Entry {
						name: track.name().clone(),
						history: Mutex::default(),
					})
				});
			self.0.push_front(entry.clone());
			self.0.truncate(256);
			let previous = entry.history.lock().unwrap_or_else(PoisonError::into_inner).last;
			let check = Arc::new(Check {
				entry,
				previous,
				rewind_reported: AtomicBool::new(false),
				end_reported: AtomicBool::new(false),
			});
			// Direct creation installs info before insertion. Requests install it later.
			if let Some(info) = &state.info {
				check.info(info);
			}
			check
		});
	}
}

impl Check {
	fn history(&self) -> std::sync::MutexGuard<'_, History> {
		self.entry.history.lock().unwrap_or_else(PoisonError::into_inner)
	}

	fn report(&self, reason: &'static str) {
		tracing::error!(track = %self.entry.name, reason, "track name reused inconsistently; use unique_track or a fresh broadcast Identity");
	}

	pub(super) fn info(&self, info: &Info) {
		if self.history().info.get_or_insert_with(|| info.clone()) != info {
			self.report("track info changed");
		}
	}

	pub(super) fn finish(&self, end: u64) {
		self.history().end.get_or_insert(end);
	}

	pub(super) fn group(&self, start: u64) {
		if self.history().end.is_some_and(|end| start >= end) && !self.end_reported.swap(true, Ordering::Relaxed) {
			self.report("group at or beyond the declared end");
		}
	}

	// Explicit create_group is random-access archive/backfill, not an append.
	pub(in super::super) fn append(&self, start: u64, mut payload: impl Buf) {
		// Give the hasher identical write boundaries for whole and segmented frames.
		let mut hasher = DefaultHasher::new();
		while payload.has_remaining() {
			let len = payload.chunk().len().min(crate::frame::SEGMENT);
			hasher.write(&payload.chunk()[..len]);
			payload.advance(len);
		}
		let hash = hasher.finish();
		if let Some((key, prior)) = self.previous {
			if start < key && !self.rewind_reported.swap(true, Ordering::Relaxed) {
				self.report("append restarted before the last group");
			} else if start == key && prior != hash {
				self.report("first frame changed at the same group key");
			}
		}
		let mut history = self.history();
		if history.last.is_none_or(|(key, _)| start > key) {
			history.last = Some((start, hash));
		}
	}
}
