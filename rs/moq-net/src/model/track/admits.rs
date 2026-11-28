//! The groups a track's cursors read, counted, so ingest paces a group no reader picked up
//! yet only while some cursor may still pick it up.
//!
//! The first reader to pick a group up reads from its start, so until one does, the group's
//! writer keeps to its pace window (see `group::Handle::poll_unowed`). A cursor reads only the
//! groups its window admits from its floor, below its cap ([`Admitted`]), so a group no cursor
//! admits is owed to nobody, however many stay attached. Each cursor counts what it admits
//! here as its window, floor, or cap moves, so asking costs one descent of the counted cover
//! whatever the audience, and a move costs the runs of the two snapshots. A reader's
//! subscription to a relayed copy counts every group until its cursor exists (see
//! `Subscribing::reading`); a subscription only holding demand upstream counts nothing.

use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use super::{Admitted, Cover};
use crate::cache;

/// What every cursor of one track admits, counted.
#[derive(Default)]
pub(in crate::model) struct Admits(Mutex<State>);

#[derive(Default)]
struct State {
	/// Each cursor's admitted runs, counted once per cursor.
	cover: Cover,
	/// Writers waiting for the last cursor admitting their group to let it go.
	parked: kio::WaiterList,
}

impl Admits {
	/// Whether some cursor admits group `key`.
	pub(in crate::model) fn admits(&self, key: u64) -> bool {
		self.lock().cover.contains(key)
	}

	/// Ready once no cursor admits group `key`; otherwise `waiter` wakes at the next move of
	/// any cursor's admitted groups.
	pub(in crate::model) fn poll_passed(&self, key: u64, waiter: &kio::Waiter) -> Poll<()> {
		let mut state = self.lock();
		if !state.cover.contains(key) {
			return Poll::Ready(());
		}
		state.parked.register(waiter);
		Poll::Pending
	}

	/// Count `new` in place of `old`, waking the parked writers when `old` was counted, since
	/// what it admitted may be gone now.
	fn replace(&self, old: Option<&Admitted>, new: Option<&Admitted>) {
		let mut parked = {
			let mut state = self.lock();
			for run in old.into_iter().flat_map(Admitted::runs) {
				state.cover.add(run, -1);
			}
			for run in new.into_iter().flat_map(Admitted::runs) {
				state.cover.add(run, 1);
			}
			match old {
				Some(_) => state.parked.take(),
				None => kio::WaiterList::new(),
			}
		};
		// Released first, so a woken writer never waits on this lock.
		parked.wake();
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, State> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// What one cursor admits, or one reader's subscription before its cursor exists, counted
/// in its track's [`Admits`] until it drops.
pub(super) struct Counted {
	cache: Arc<cache::Track>,
	admitted: Admitted,
}

impl Counted {
	/// Count `admitted` in the track behind `cache`.
	pub(super) fn new(cache: Arc<cache::Track>, admitted: Admitted) -> Self {
		cache.admits().replace(None, Some(&admitted));
		Self { cache, admitted }
	}

	/// Count `admitted` in place of what this counted, unless it is the same.
	pub(super) fn set(&mut self, admitted: Admitted) {
		if admitted == self.admitted {
			return;
		}
		self.cache.admits().replace(Some(&self.admitted), Some(&admitted));
		self.admitted = admitted;
	}
}

impl Drop for Counted {
	fn drop(&mut self) {
		self.cache.admits().replace(Some(&self.admitted), None);
	}
}
