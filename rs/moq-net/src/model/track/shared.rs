//! SPIKE: a front's logical track holding group handles its serving copy owns.
use super::*;

impl Consumer {
	/// The copy serving group `key` here, for a front's logical track to borrow.
	pub(in super::super) fn lend(&self, key: u64) -> Option<group::Handle> {
		self.with_state(|state| state?.read().cached_handle(key))
	}
}

impl Request {
	pub(in super::super) fn watch_subscription(&self, waiter: &kio::Waiter) {
		watch_combined(&self.state, waiter);
	}

	pub(in super::super) fn key(&self) -> Key {
		Key {
			name: self.name.clone(),
			meta: self.meta(),
		}
	}
}

impl Producer {
	/// Place ranges against whichever copy `routes` serves.
	pub(in super::super) fn front(&self, routes: super::super::resume::Consumer) {
		if let Ok(mut state) = self.modify() {
			state.data.front = Some(routes);
		}
	}

	/// Forget every verdict but a skip: the copy that gave it no longer serves.
	pub(in super::super) fn forget_verdicts(&self) {
		let Ok(mut state) = self.modify() else { return };
		let runs: Vec<_> = (state.data.drops.map.iter())
			.filter(|(_, hole)| **hole != Hole::Skip)
			.map(|(run, _)| run.clone())
			.collect();
		for run in runs {
			state.change_drops(run, None);
		}
	}

	/// Cache borrowed `groups`, each with whether the live feed delivered it, under one lock
	/// so a range places against all of them. Returns those inserted.
	pub(in super::super) fn insert_shared(&self, groups: Vec<(group::Handle, bool)>) -> Vec<group::Handle> {
		let mut inserted = Vec::new();
		let state = self.state.read();
		if state.outcome.aborted().is_some() {
			return inserted;
		}
		drop(state);
		let Ok(mut state) = TrackState::modify_fill(&self.state) else {
			return inserted;
		};
		for (handle, live) in groups {
			let key = handle.start;
			if handle.is_aborted() || state.refuse_skipped(key) || state.limit_key().is_some_and(|fin| key >= fin) {
				continue;
			}
			if let Some(slot) = state.data.lookup.get(&key) {
				let held = &slot.group;
				let serves = !held.is_aborted()
					&& (held.is_clone(&handle)
						|| held.finished_holding(group::Bounds::default())
						|| (!live && slot.visible));
				if serves && (slot.visible || !live) {
					continue;
				}
				state.displace(key);
			}
			let placement = match live {
				true => state::Placement::Publish,
				false => state::Placement::Backfill,
			};
			state.insert_group(&handle, placement, !live);
			if !live {
				state.record_produced(key);
			}
			inserted.push(handle);
		}
		state.evict_expired();
		let deferred = state.deferred();
		drop(state);
		deferred.wake();
		inserted
	}

	/// A borrowed group started: count it as content, as its own producer tells its own track.
	pub(in super::super) fn reveal_shared(&self, group: &group::Handle) {
		let answers = self.state.read().reveal(group);
		if answers && let Ok(mut state) = self.state.write() {
			state.shown(group.start);
		}
	}

	/// A borrowed group ended or failed.
	pub(in super::super) fn settle_shared(&self, group: &group::Handle) {
		let key = group.start;
		let cache = self.state.read().cache.clone();
		if group.is_aborted() && !group.is_released() {
			cache.group_loosened(key);
			let held = (self.state.read().data.lookup.get(&key)).is_some_and(|slot| slot.group.is_clone(group));
			if held {
				TrackState::abandon_group(&self.state, key);
			}
		}
		cache.record_change(key);
	}
}
