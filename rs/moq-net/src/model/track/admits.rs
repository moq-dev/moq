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
//! its cursor exists (see `Subscribing::reading`). The relay's own subscription on a copy only
//! holds its readers' demand upstream, and stands in for them until the first reader counts
//! here (see `Subscribing::stand_in`): until then, a group that lands is still owed to them.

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
	/// Subscriptions standing in for readers yet to subscribe, counted.
	standing: usize,
	/// Whether a reader ever counted here, after which a stand-in admits nothing.
	read: bool,
	/// Writers waiting for the last cursor admitting their group to let it go.
	parked: kio::WaiterList,
}

impl State {
	fn admits(&self, key: u64) -> bool {
		self.cover.contains(key) || (self.standing > 0 && !self.read)
	}
}

impl Admits {
	/// Whether some cursor admits group `key`.
	pub(in crate::model) fn admits(&self, key: u64) -> bool {
		self.lock().admits(key)
	}

	/// Ready once no cursor admits group `key`; otherwise `waiter` wakes at the next move that
	/// may let it go.
	pub(in crate::model) fn poll_passed(&self, key: u64, waiter: &kio::Waiter) -> Poll<()> {
		let mut state = self.lock();
		if !state.admits(key) {
			return Poll::Ready(());
		}
		state.parked.register(waiter);
		Poll::Pending
	}

	/// Count `new` in place of `old`, waking the parked writers when it admits less.
	fn replace(&self, old: Option<&Admitted>, new: Option<&Admitted>) {
		self.update(|state| {
			// A first reader ends every stand-in.
			let mut lost = new.is_some() && !std::mem::replace(&mut state.read, true) && state.standing > 0;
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

	/// Count a stand-in more, or one fewer when `!join`.
	fn stand(&self, join: bool) {
		self.update(|state| match join {
			true => {
				state.standing += 1;
				false
			}
			false => {
				state.standing -= 1;
				true
			}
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

/// A subscription holding readers' demand on a track, standing in for them in its
/// [`Admits`] until the first reader counts, or it drops.
pub(super) struct StandIn(Arc<cache::Track>);

impl StandIn {
	/// Stand in for the readers of the track behind `cache`.
	pub(super) fn new(cache: Arc<cache::Track>) -> Self {
		cache.admits().stand(true);
		Self(cache)
	}
}

impl Drop for StandIn {
	fn drop(&mut self) {
		self.0.admits().stand(false);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::subscription::Cover;

	/// A deterministic stream of small numbers, so a failure replays.
	struct Rng(u64);

	impl Rng {
		fn below(&mut self, n: u64) -> u64 {
			self.0 = self
				.0
				.wrapping_mul(6364136223846793005)
				.wrapping_add(1442695040888963407);
			(self.0 >> 33) % n
		}

		fn admitted(&mut self) -> Admitted {
			let groups = match self.below(4) {
				0 => None,
				_ => Some(Cover::new((0..self.below(4)).map(|_| {
					let start = self.below(24);
					start..=start + self.below(6)
				}))),
			};
			Admitted {
				groups,
				floor: self.below(16),
				cap: (self.below(3) != 0).then(|| self.below(32)),
			}
		}
	}

	fn brute(admitted: &Admitted, key: u64) -> bool {
		!admitted.overlapping(key..=key).is_empty()
	}

	/// Recounting a cursor's moves by what moved counts each key as often as the cursors that
	/// admit it, the same as counting every run again would.
	#[test]
	fn moves_count_what_each_cursor_admits() {
		let mut rng = Rng(7);
		for _ in 0..200 {
			let admits = Admits::default();
			let mut cursors: Vec<Admitted> = Vec::new();
			for _ in 0..40 {
				match rng.below(3) {
					0 if !cursors.is_empty() => {
						let index = rng.below(cursors.len() as u64) as usize;
						let gone = cursors.swap_remove(index);
						admits.replace(Some(&gone), None);
					}
					1 if !cursors.is_empty() => {
						let index = rng.below(cursors.len() as u64) as usize;
						let next = rng.admitted();
						admits.replace(Some(&cursors[index]), Some(&next));
						cursors[index] = next;
					}
					_ => {
						let next = rng.admitted();
						admits.replace(None, Some(&next));
						cursors.push(next);
					}
				}
				for key in 0..40 {
					let want = cursors.iter().filter(|cursor| brute(cursor, key)).count() as i64;
					assert_eq!(admits.lock().cover.count(key), want, "key {key} of {cursors:?}");
				}
			}
		}
	}

	/// A stand-in admits every group until the first reader counts, and nothing after.
	#[test]
	fn a_stand_in_admits_until_a_reader_counts() {
		let admits = Admits::default();
		admits.stand(true);
		assert!(admits.admits(5));
		let only = Admitted {
			groups: None,
			floor: 0,
			cap: Some(1),
		};
		admits.replace(None, Some(&only));
		assert!(!admits.admits(5), "a reader counted, so the stand-in is done");
		assert!(admits.admits(0));
		admits.stand(false);
	}
}
