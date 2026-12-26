//! What one session's proven tails hold together.
//!
//! A proven tail never folds a gap, so its runs grow with whatever the peer leaves open. Past
//! the session's cap its costliest subscription is cut, for a fresh one to resume. Sessions
//! share nothing.

use std::{
	collections::{BTreeSet, HashMap},
	sync::Arc,
	task::Poll,
};

use kio::Lock;

/// The most runs one session's proven tails hold together, past the first of each: a few times
/// what one tail keeps before it forgets, so a lone subscription never reaches it. Matches
/// `@moq/net`.
pub(crate) const MAX_PROVEN_RUNS: usize = 4 * crate::ledger::MAX_RUNS;

/// Caps the runs of one session's proven tails.
#[derive(Clone)]
pub(crate) struct Budget {
	max: usize,
	state: Lock<State>,
}

#[derive(Default)]
struct State {
	total: usize,
	opened: u64,
	/// Each subscription's runs, until it is cut or gone.
	held: HashMap<u64, Held>,
	/// Those holding runs, costliest last, so an in-order feed never enters it.
	ranked: BTreeSet<(usize, u64)>,
}

struct Held {
	runs: usize,
	/// Dropped to cut the subscription.
	_open: kio::Producer<()>,
}

impl Default for Budget {
	fn default() -> Self {
		Self::new(MAX_PROVEN_RUNS)
	}
}

impl Budget {
	pub fn new(max: usize) -> Self {
		Self {
			max,
			state: Default::default(),
		}
	}

	/// Count a subscription, along with the recoveries that fill its copy.
	pub fn open(&self) -> Share {
		let open = kio::Producer::new(());
		let cut = open.consume();
		let mut state = self.state.lock();
		let id = state.opened;
		state.opened += 1;
		state.held.insert(id, Held { runs: 0, _open: open });
		Share(Arc::new(Shared {
			budget: self.clone(),
			id,
			cut,
		}))
	}

	/// The runs held by every subscription not cut.
	#[cfg(test)]
	pub fn runs(&self) -> usize {
		self.state.lock().total
	}

	/// Move one tail of subscription `id` from `before` runs to `after`, cutting the costliest
	/// subscription while the session is over its cap. One cut already counts nothing.
	fn set(&self, id: u64, before: usize, after: usize) {
		let mut guard = self.state.lock();
		let state = &mut *guard;
		let Some(held) = state.held.get_mut(&id) else {
			return;
		};
		if held.runs > 0 {
			state.ranked.remove(&(held.runs, id));
		}
		held.runs = held.runs - before + after;
		if held.runs > 0 {
			state.ranked.insert((held.runs, id));
		}
		state.total = state.total - before + after;
		let mut cut = Vec::new();
		while state.total > self.max
			&& let Some((runs, id)) = state.ranked.pop_last()
		{
			state.total -= runs;
			cut.extend(state.held.remove(&id));
		}
		// Dropping these wakes each subscription, so not under the lock.
		drop(guard);
		drop(cut);
	}
}

/// One subscription's share of its session's [`Budget`], shared by every tail feeding its copy.
#[derive(Clone)]
pub(crate) struct Share(Arc<Shared>);

struct Shared {
	budget: Budget,
	id: u64,
	cut: kio::Consumer<()>,
}

impl Share {
	/// Ready once the budget cut this subscription, whose serve ends its copy.
	pub fn poll_cut(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.0.cut.poll_closed(waiter)
	}

	/// Count another tail's runs.
	pub(super) fn count(&self) -> Runs {
		Runs {
			share: self.clone(),
			held: 0,
		}
	}
}

impl Drop for Shared {
	fn drop(&mut self) {
		// Every tail let go of its runs by now, since each holds the share.
		let held = self.budget.state.lock().held.remove(&self.id);
		debug_assert!(held.is_none_or(|held| held.runs == 0));
	}
}

/// The runs one tail holds of its subscription's [`Share`], released as it drops.
pub(super) struct Runs {
	share: Share,
	held: usize,
}

impl Runs {
	/// Hold `runs` from now on.
	pub fn set(&mut self, runs: usize) {
		if runs == self.held {
			return;
		}
		let before = std::mem::replace(&mut self.held, runs);
		self.share.0.budget.set(self.share.0.id, before, runs);
	}
}

impl Drop for Runs {
	fn drop(&mut self) {
		self.set(0);
	}
}

#[cfg(test)]
mod tests;
