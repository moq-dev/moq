//! What the proof of lite-07 copies bills, and which subscription ends once it cannot fit.
//!
//! A copy whose wire names every start keeps the runs its publisher accounted for, in its
//! subscription's tail and in its record of arrivals. Folding one would claim a group nobody
//! named, so under pressure a proven copy frees nothing: its subscription ends instead, and a
//! fresh one proves the rest again.
//!
//! Each copy has one account for both ledgers. The first [`ALLOWANCE`] counts as pinned, beside
//! the live edge the copy keeps anyway, so ordinary reordering neither ranks a copy nor ends it
//! when the capacity is below the pins. The rest is its excess, the only part that is ranked.
//!
//! The session whose copies' excess is largest in all pays, with its costliest copy: a session
//! spreading its excess over many small tails still pays for them itself.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::*;

/// What a copy's proof bills before it is ranked: a cached group's fixed cost, which every live
/// track already pins for its live edge.
pub(super) const ALLOWANCE: u64 = ENTRY_OVERHEAD;

/// One copy's proof, which its track account holds.
#[derive(Default)]
pub(super) struct Account {
	/// What the copy's ledgers bill in all.
	bytes: AtomicU64,
	/// The excess it is ranked at, zero while it is not. Changed only under the ranking's lock.
	ranked: AtomicU64,
	/// Chosen to end, so it is never ranked again. Set only under the ranking's lock.
	ended: AtomicBool,
	/// The session serving the copy, waiting to hear that.
	waiters: Mutex<kio::WaiterList>,
}

/// The copies with excess proof, in the order they end.
#[derive(Default)]
pub(super) struct Ranking {
	sessions: HashMap<Option<Id>, Session>,
	// Every session above, by what its copies' excess comes to.
	order: BTreeSet<(u64, Option<Id>)>,
}

#[derive(Default)]
struct Session {
	bytes: u64,
	// Its copies by their excess.
	copies: BTreeMap<(u64, Id), Weak<Track>>,
}

impl Ranking {
	/// Move `track` to the excess it bills now, or out once it bills none or was ended.
	/// Returns the change to the excess ranked in all.
	fn rank(&mut self, track: &Arc<Track>) -> (u64, u64) {
		let old = track.proof.ranked.load(Ordering::Relaxed);
		let new = match track.proof.ended.load(Ordering::Relaxed) {
			true => 0,
			// Read under the lock, so whichever of two racing changes ranks last sees both.
			false => remaining(track.proof.bytes.load(Ordering::Relaxed), ALLOWANCE),
		};
		if old == new {
			return (old, new);
		}
		let key = track.edges.session;
		let session = self.sessions.entry(key).or_default();
		self.order.remove(&(session.bytes, key));
		if old > 0 {
			session.copies.remove(&(old, track.id));
		}
		if new > 0 {
			session.copies.insert((new, track.id), Arc::downgrade(track));
		}
		session.bytes = session.bytes - old + new;
		match session.copies.is_empty() {
			true => {
				self.sessions.remove(&key);
			}
			false => {
				self.order.insert((session.bytes, key));
			}
		}
		track.proof.ranked.store(new, Ordering::Relaxed);
		(old, new)
	}

	/// The costliest copy of the session with the most excess.
	fn costliest(&self) -> Option<Arc<Track>> {
		let (_, key) = self.order.last()?;
		let (_, track) = self.sessions.get(key)?.copies.last_key_value()?;
		track.upgrade()
	}
}

impl Pool {
	/// The excess proof ranked now, which only ending a subscription frees.
	pub(super) fn proven(&self) -> u64 {
		self.inner.proven.load(Ordering::Relaxed)
	}

	fn rank(&self, track: &Arc<Track>) {
		let mut ranking = self.inner.proofs.lock();
		self.rank_locked(&mut ranking, track);
	}

	/// Rank `track`, publishing the total while the ranking is still locked.
	fn rank_locked(&self, ranking: &mut Ranking, track: &Arc<Track>) {
		let (old, new) = ranking.rank(track);
		let total = self.proven() - old + new;
		self.inner.proven.store(total, Ordering::Relaxed);
	}

	/// Whether the excess proof does not fit beside what pressure always spares.
	fn unproven(&self) -> bool {
		let proven = self.proven();
		proven > 0 && self.kept().saturating_add(proven) > self.inner.capacity.load(Ordering::Relaxed)
	}

	/// End the costliest subscriptions until the proof left fits the target beside the pins:
	/// every cached group could be evicted and it still would not. Each one chosen stops
	/// counting at once, so one overrun never ends another while the first lets go. Wakes the
	/// session serving it: call with no track lock held.
	pub(super) fn end_unproven(&self) {
		while self.unproven() {
			let victim = {
				let mut ranking = self.inner.proofs.lock();
				let Some(victim) = ranking.costliest().filter(|_| self.unproven()) else {
					return;
				};
				victim.proof.ended.store(true, Ordering::Relaxed);
				self.rank_locked(&mut ranking, &victim);
				victim
			};
			let mut waiters = {
				let mut waiters = victim.proof.waiters.lock().unwrap_or_else(PoisonError::into_inner);
				waiters.take()
			};
			waiters.wake();
		}
	}
}

/// What one proven ledger bills to its copy's proof. Released on drop.
pub(crate) struct Proof {
	track: Arc<Track>,
	bytes: u64,
}

impl Proof {
	/// Bill `bytes` in all, settling the track's debt after a growth: call with no track lock
	/// held.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn set(&mut self, bytes: u64) {
		let grown = bytes > self.bytes;
		self.bill(bytes);
		if grown {
			self.track.charge_over();
			self.track.pool.end_unproven();
		}
	}

	/// Bill `bytes` in all, leaving any debt to the track's next write.
	pub(in super::super) fn bill(&mut self, bytes: u64) {
		let (track, old) = (&self.track, self.bytes);
		if bytes == old {
			return;
		}
		let delta = bytes.abs_diff(old);
		let before = match bytes > old {
			true => {
				track.pool.add(delta);
				track.written.fetch_add(delta, Ordering::Relaxed);
				track.proof.bytes.fetch_add(delta, Ordering::Relaxed)
			}
			false => {
				track.pool.sub(delta);
				track.proof.bytes.fetch_sub(delta, Ordering::Relaxed)
			}
		};
		let after = before - old + bytes;
		self.bytes = bytes;
		let (was, is) = (before.min(ALLOWANCE), after.min(ALLOWANCE));
		if was != is {
			track.pool.count(Class::Pinned, was.abs_diff(is), is > was);
		}
		// The usual few gaps never take the pool-wide lock.
		if before.max(after) > ALLOWANCE {
			track.pool.rank(track);
		}
	}
}

impl std::fmt::Debug for Proof {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Proof").field("bytes", &self.bytes).finish_non_exhaustive()
	}
}

impl Drop for Proof {
	fn drop(&mut self) {
		self.bill(0);
	}
}

/// Tells the session serving a proven copy that the pool chose to end its subscription.
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
pub(crate) struct Unproven(Arc<Track>);

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl Unproven {
	/// Ready once the copy's proof no longer fits the pool.
	pub(crate) fn poll(&self, waiter: &kio::Waiter) -> Poll<()> {
		let proof = &self.0.proof;
		// Registered before the check: the pool sets the flag, then takes the waiters.
		waiter.register(&mut proof.waiters.lock().unwrap_or_else(PoisonError::into_inner));
		match proof.ended.load(Ordering::Relaxed) {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}
}

impl Track {
	/// Open an empty bill for one proven ledger of this copy.
	pub(in super::super) fn prove(self: &Arc<Self>) -> Proof {
		Proof {
			track: self.clone(),
			bytes: 0,
		}
	}

	/// Watch for the pool ending this copy's subscription.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn unproven(self: &Arc<Self>) -> Unproven {
		Unproven(self.clone())
	}
}

#[cfg(test)]
mod test;
