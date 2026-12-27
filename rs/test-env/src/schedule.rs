//! Explore short, finite schedules against the actual locks, futures and wakers.
//!
//! Cloning a future or a channel would share state across branches. Instead klaw
//! keeps the exact history and replays it on fresh objects for each successor.
//! Offer each external input a bounded number of times and only offer a parked
//! task another poll when its own waker fired.

use std::{
	fmt::Debug,
	marker::PhantomData,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Wake, Waker},
};

use klaw::{Disabled, History, ReplayCx, history::Report};

/// One coalescing executor notification.
#[derive(Default)]
pub struct Signal(AtomicBool);

impl Signal {
	/// An initially parked task and the waker that schedules it.
	pub fn new() -> (Arc<Self>, Waker) {
		let signal = Arc::new(Self::default());
		(signal.clone(), Waker::from(signal))
	}

	/// Consume any notification, as an executor does before polling.
	pub fn take(&self) -> bool {
		self.0.swap(false, Ordering::AcqRel)
	}
}

impl Wake for Signal {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Release);
	}
}

/// A bounded environment for a real component.
pub trait Scenario: Copy + Debug + Eq {
	/// The most steps a schedule may take, past which it counts as never ending.
	const MAX_DEPTH: usize = 64;

	/// Run the prefix, list enabled steps and report whether the obligation was fulfilled.
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool;

	/// Check that every schedule ends, with the obligation fulfilled.
	/// Require each named interleaving to be reachable.
	fn check(witness: &[Self], others: &[&[Self]]) {
		explore::<Self>().unwrap_or_else(|err| panic!("{err}"));
		// Replay each interleaving directly instead of searching for it.
		for path in std::iter::once(witness).chain(others.iter().copied()) {
			let mut enabled = Vec::new();
			Self::replay(&[], &mut enabled);
			for (taken, step) in path.iter().enumerate() {
				let trace = &path[..taken];
				assert!(enabled.contains(step), "cannot take {step:?} after {trace:?}");
				enabled.clear();
				Self::replay(&path[..=taken], &mut enabled);
			}
		}
	}
}

/// Search every schedule of `E`.
///
/// Each one either stops, where [`History::quiet`] asks for the obligation, or outgrows
/// [`Scenario::MAX_DEPTH`]. So a pass says what weak fairness would: an environment that keeps
/// taking *some* enabled step fulfills it. It cannot manufacture a wake once every participant
/// has parked.
fn explore<E: Scenario>() -> Result<Report<E>, klaw::Error<Vec<E>>> {
	let report = klaw::history(Schedule::<E>(PhantomData))
		.max_depth(E::MAX_DEPTH)
		.check()?;
	assert!(report.stats.quiet > 0, "no schedule ended: {:?}", report.stats);
	Ok(report)
}

struct Schedule<E>(PhantomData<E>);

/// What a schedule leaves.
struct Observed<E> {
	enabled: Vec<E>,
	done: bool,
}

impl<E: Scenario> History for Schedule<E> {
	type Event = E;
	type Observation = Observed<E>;

	fn events(&self, _: &[E], observed: &Observed<E>, out: &mut Vec<E>) {
		out.extend_from_slice(&observed.enabled);
	}

	fn replay(&self, trace: &[E], _: &mut ReplayCx) -> Result<Observed<E>, Disabled> {
		let mut enabled = Vec::new();
		let done = E::replay(trace, &mut enabled);
		Ok(Observed { enabled, done })
	}

	fn quiet(&self, observed: &Observed<E>) -> Result<(), &'static str> {
		observed.done.then_some(()).ok_or("Completes")
	}
}

#[cfg(test)]
mod test;
