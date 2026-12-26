//! When each whole live group first arrived, kept across the received copies of a track.
//!
//! A relay drops an idle copy and makes another for the next reader, whose groups arrive anew. A
//! group that arrived whole already proved when the one before it was superseded, so the next copy
//! judges that one by the first arrival instead of restarting its clock. One still open when its
//! copy let it go proved nothing: the next copy's arrival is its first.
//!
//! Only the groups no copy holds are kept here: a copy takes a group's record as the group lands
//! and puts it back as the group leaves.

use std::{
	collections::{BTreeMap, VecDeque},
	sync::{Arc, Mutex, PoisonError, Weak},
};

use super::{Key, cache};
use crate::clock::Instant;

/// The most groups kept per track, newest first. Presentation time already convicts what lies far
/// below the live edge, so only a reader joining near it needs these: this is five seconds of audio
/// at a group per 20ms frame, and minutes of video.
pub(super) const MAX_GROUPS: usize = 256;

/// The most tracks kept per broadcast, the least recently served forgotten first.
pub(super) const MAX_TRACKS: usize = 256;

/// What one group bills to the pool, doubled for a half-full `BTreeMap` node.
pub(super) const OVERHEAD: u64 = 2 * size_of::<(u64, Instant)>() as u64;

/// The records of a broadcast's received tracks, the most recently served first.
#[derive(Default)]
pub(in super::super) struct Carries(VecDeque<(Key, Arc<Carry>)>);

impl Carries {
	/// The record for the track `key`, which every copy of it shares.
	pub(super) fn join(&mut self, key: &Key, pool: &cache::Pool) -> Arc<Carry> {
		let at = self.0.iter().position(|(held, _)| held == key);
		let carry = match at.and_then(|at| self.0.remove(at)) {
			Some((_, carry)) => carry,
			None => Arc::new_cyclic(|this| Carry {
				pool: pool.clone(),
				this: this.clone(),
				kept: Mutex::default(),
			}),
		};
		// One no copy shares and nothing is left in says nothing to the next.
		self.0
			.retain(|(_, carry)| Arc::strong_count(carry) > 1 || carry.len() > 0);
		self.0.push_front((key.clone(), carry.clone()));
		self.0.truncate(MAX_TRACKS);
		carry
	}
}

/// One track's record, billed to the pool until it sits idle for the pool's expiry.
pub(in super::super) struct Carry {
	pool: cache::Pool,
	this: Weak<Self>,
	kept: Mutex<Kept>,
}

#[derive(Default)]
struct Kept {
	arrivals: BTreeMap<u64, Instant>,
	/// The pool's tick at the last change, which its expiry counts from.
	at: u64,
	/// Whether the pool holds this to expire it.
	registered: bool,
}

impl Carry {
	/// Keep that whole group `key` first arrived at `arrived`, or earlier if already kept so.
	pub(super) fn keep(&self, key: u64, arrived: Instant) {
		let register = {
			let mut kept = self.lock();
			let before = kept.arrivals.len();
			let first = kept.arrivals.entry(key).or_insert(arrived);
			*first = arrived.min(*first);
			if kept.arrivals.len() > MAX_GROUPS {
				kept.arrivals.pop_first();
			}
			// Paid by what the group's own release frees, which is always more.
			self.pool.add((kept.arrivals.len() - before) as u64 * OVERHEAD);
			kept.at = self.pool.now();
			!std::mem::replace(&mut kept.registered, true)
		};
		// Outside the lock, which the pool takes under its own.
		if register {
			self.pool.expire_carry(self.this.clone());
		}
	}

	/// Take when group `key` first arrived whole, as it lands in a copy again.
	pub(super) fn take(&self, key: u64) -> Option<Instant> {
		let first = self.lock().arrivals.remove(&key)?;
		self.pool.sub(OVERHEAD);
		Some(first)
	}

	/// Forget every group: they were another track's.
	pub(super) fn clear(&self) {
		self.empty(&mut self.lock());
	}

	pub(super) fn len(&self) -> usize {
		self.lock().arrivals.len()
	}

	/// Forget every group once the pool's idle window passed since the last change, returning
	/// whether none is left, so the pool forgets this too. Pressure frees nothing here: a full
	/// pool is a relay's steady state, and the caps already bound this below what the groups it
	/// names were billed.
	pub(in super::super) fn expire(&self) -> bool {
		let mut kept = self.lock();
		if self.pool.now().saturating_sub(kept.at) >= self.pool.expiry_ticks() {
			self.empty(&mut kept);
		}
		kept.registered = !kept.arrivals.is_empty();
		!kept.registered
	}

	fn empty(&self, kept: &mut Kept) {
		let billed = std::mem::take(&mut kept.arrivals).len() as u64 * OVERHEAD;
		self.pool.sub(billed);
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, Kept> {
		self.kept.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

impl Drop for Carry {
	fn drop(&mut self) {
		self.clear();
	}
}

#[cfg(test)]
mod test;
