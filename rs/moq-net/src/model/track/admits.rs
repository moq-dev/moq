//! The groups a track's cursors read, counted, so ingest paces a group no reader picked up
//! yet only while some cursor may still pick it up.
//!
//! The first reader to pick a group up reads from its start, so until one does, the group's
//! writer keeps to its pace window (see `group::Handle::poll_unowed`). A cursor reads only the
//! groups its window admits from its floor, below its cap ([`Admitted`]), so a group no cursor
//! admits is owed to nobody, however many stay attached. Each cursor counts what it admits
//! here as its window, floor, or cap moves, so asking costs one descent of the counted cover
//! whatever the audience, and a move costs what moved.
//!
//! A reader's subscription to a relayed copy counts every group within its local bounds until
//! its cursor exists (see `Subscribing::reading`). A relay front's own subscription on a copy
//! only holds its readers' demand upstream, and stands in for them while none of that front's
//! readers counts here (see `Subscribing::stand_in`): until one does, a group that lands is
//! still owed to them, whatever other fronts sharing the copy read.
//!
//! Known limits, accepted as rare and no worse than owing every group to any consumer:
//! - A front's stand-in ends once any one of its readers counts, so another of its
//!   subscribers still resolving is owed only what the counted readers admit. A group past
//!   the cache's tail that lands only in its ranges then may shed its start.
//! - Behind chained fronts, the inner front's stand-in on the ingest copy admits everything
//!   until one of its readers, the outer front's copy, resolves. An outer subscriber that
//!   subscribes, caps, and never polls holds even the groups its cap excludes paused until it
//!   polls or drops, as it holds every group it admits.
//! - A move that loses admission wakes every parked writer of the track, not only those whose
//!   group it let go; each re-checks and parks again if still owed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use super::{Admitted, Cover};
use crate::cache;

/// The relay front a stand-in or a reader's count belongs to, unique within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::model) struct Front(u64);

impl Front {
	/// A front no other shares.
	pub(in crate::model) fn new() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		Self(NEXT.fetch_add(1, Ordering::Relaxed))
	}
}

/// What every cursor of one track admits, counted.
#[derive(Default)]
pub(in crate::model) struct Admits(Mutex<State>);

#[derive(Default)]
struct State {
	/// Each cursor's admitted runs, counted once per cursor.
	cover: Cover,
	/// By front, its stand-ins and its readers counted here, while it has either.
	fronts: HashMap<Front, Standing>,
	/// Writers waiting for the last cursor admitting their group to let it go.
	parked: kio::WaiterList,
}

#[derive(Default)]
struct Standing {
	stand_ins: usize,
	readers: usize,
}

impl Standing {
	/// Whether it stands in for readers none of which counts yet.
	fn admits(&self) -> bool {
		self.stand_ins > 0 && self.readers == 0
	}
}

impl State {
	fn admits(&self, key: u64) -> bool {
		self.cover.contains(key) || self.fronts.values().any(Standing::admits)
	}

	/// Change `front`'s standing, forgetting it once it has neither stand-ins nor readers.
	/// Returns whether it stopped standing in.
	fn stand(&mut self, front: Front, change: impl FnOnce(&mut Standing)) -> bool {
		let standing = self.fronts.entry(front).or_default();
		let before = standing.admits();
		change(standing);
		let after = standing.admits();
		if standing.stand_ins == 0 && standing.readers == 0 {
			self.fronts.remove(&front);
		}
		before && !after
	}
}

impl Admits {
	/// Whether some cursor admits group `key`.
	pub(in crate::model) fn admits(&self, key: u64) -> bool {
		self.lock().admits(key)
	}

	/// Ready once no cursor admits group `key`; otherwise `waiter` wakes at the next move that
	/// loses any admission, whether or not it lets this group go.
	pub(in crate::model) fn poll_passed(&self, key: u64, waiter: &kio::Waiter) -> Poll<()> {
		let mut state = self.lock();
		if !state.admits(key) {
			return Poll::Ready(());
		}
		state.parked.register(waiter);
		Poll::Pending
	}

	/// Count `new` in place of `old` for a reader of `front`, if a front's, waking the parked
	/// writers when it admits less.
	fn replace(&self, old: Option<&Admitted>, new: Option<&Admitted>, front: Option<Front>) {
		self.update(|state| {
			// A front's first reader ends its stand-ins.
			let mut lost = match (front, old.is_some(), new.is_some()) {
				(Some(front), false, true) => state.stand(front, |standing| standing.readers += 1),
				(Some(front), true, false) => state.stand(front, |standing| standing.readers -= 1),
				_ => false,
			};
			let moved = old
				.zip(new)
				.and_then(|(old, new)| Some((new.gained(old, 0, u64::MAX)?, old.gained(new, 0, u64::MAX)?)));
			let (gained, left) = match moved {
				Some(moved) => moved,
				None => (
					new.map(Admitted::runs).unwrap_or_default(),
					old.map(Admitted::runs).unwrap_or_default(),
				),
			};
			lost |= !left.is_empty();
			for run in left {
				state.cover.add(run, -1);
			}
			for run in gained {
				state.cover.add(run, 1);
			}
			lost
		});
	}

	/// Count a stand-in of `front` more, or one fewer when `!join`.
	fn stand(&self, front: Front, join: bool) {
		self.update(|state| {
			state.stand(front, |standing| match join {
				true => standing.stand_ins += 1,
				false => standing.stand_ins -= 1,
			})
		});
	}

	/// Apply `change` under the lock, then wake the parked writers when it says something may
	/// no longer be admitted.
	fn update(&self, change: impl FnOnce(&mut State) -> bool) {
		let mut parked = {
			let mut state = self.lock();
			match change(&mut state) {
				true => state.parked.take(),
				false => kio::WaiterList::new(),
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
	/// The relay front whose reader this is, if one's.
	front: Option<Front>,
}

impl Counted {
	/// Count `admitted` in the track behind `cache`, for a reader of `front` if one's.
	pub(super) fn new(cache: Arc<cache::Track>, admitted: Admitted, front: Option<Front>) -> Self {
		cache.admits().replace(None, Some(&admitted), front);
		Self { cache, admitted, front }
	}

	/// Count `admitted` in place of what this counted, unless it is the same.
	pub(super) fn set(&mut self, admitted: Admitted) {
		if admitted == self.admitted {
			return;
		}
		self.cache
			.admits()
			.replace(Some(&self.admitted), Some(&admitted), self.front);
		self.admitted = admitted;
	}

	/// Count the same groups in the track behind `cache` instead, if it is another.
	pub(super) fn moved(self, cache: &Arc<cache::Track>) -> Self {
		match Arc::ptr_eq(&self.cache, cache) {
			true => self,
			false => Self::new(cache.clone(), self.admitted.clone(), self.front),
		}
	}
}

impl Drop for Counted {
	fn drop(&mut self) {
		self.cache.admits().replace(Some(&self.admitted), None, self.front);
	}
}

/// A relay front's subscription holding its readers' demand on a track, standing in for them
/// in its [`Admits`] while none of them counts there, until it drops.
pub(super) struct StandIn {
	cache: Arc<cache::Track>,
	front: Front,
}

impl StandIn {
	/// Stand in for `front`'s readers of the track behind `cache`.
	pub(super) fn new(cache: Arc<cache::Track>, front: Front) -> Self {
		cache.admits().stand(front, true);
		Self { cache, front }
	}

	/// Stand in on the track behind `cache` instead, if it is another.
	pub(super) fn moved(self, cache: &Arc<cache::Track>) -> Self {
		match Arc::ptr_eq(&self.cache, cache) {
			true => self,
			false => Self::new(cache.clone(), self.front),
		}
	}
}

impl Drop for StandIn {
	fn drop(&mut self) {
		self.cache.admits().stand(self.front, false);
	}
}

#[cfg(test)]
mod tests;
