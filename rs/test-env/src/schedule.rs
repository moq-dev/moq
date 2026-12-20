//! Explore short, finite schedules against the actual locks, futures and wakers.
//!
//! Cloning a future or a channel would share state across branches. Instead klaw
//! keeps the exact history and replays it on fresh objects for each successor.
//! Offer each external input a bounded number of times and only offer a parked
//! task another poll when its own waker fired.

use std::{
	fmt::Debug,
	hash::Hash,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Wake, Waker},
};

use klaw::{Disabled, Explore, Fair, Machine, Property};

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
pub trait Scenario: Copy + Debug + Eq + Hash {
	/// Run the prefix, list enabled steps and report whether the obligation was fulfilled.
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool;

	/// Check all fair schedules, including stuttering once no step is enabled.
	/// Require each named interleaving to be reachable.
	fn check(witness: &[Self], others: &[&[Self]]) {
		let mut initial = Schedule {
			trace: Vec::new(),
			enabled: Vec::new(),
			done: false,
		};
		initial.done = Self::replay(&[], &mut initial.enabled);
		klaw::checker(initial.clone())
			.exact()
			.live(&[Property::settles("Completes", |s: &Schedule<Self>| s.done)])
			.unwrap();
		// Each state is an exact history. Check its edges directly instead of
		// searching the entire graph again for every witness.
		for path in std::iter::once(witness).chain(others.iter().copied()) {
			let mut state = initial.clone();
			for &step in path {
				assert!(
					state.enabled.contains(&step),
					"cannot take {step:?} after {:?}",
					state.trace
				);
				state.step(step, &mut Vec::new()).unwrap();
			}
		}
	}
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct Schedule<E> {
	trace: Vec<E>,
	enabled: Vec<E>,
	done: bool,
}

impl<E: Scenario> Machine for Schedule<E> {
	type Event = E;
	type Output = ();

	fn step(&mut self, event: E, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.trace.push(event);
		self.enabled.clear();
		self.done = E::replay(&self.trace, &mut self.enabled);
		Ok(())
	}
}

impl<E: Scenario> Explore for Schedule<E> {
	fn events(&self, out: &mut Vec<E>) {
		out.extend_from_slice(&self.enabled);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		// A quiescent state may stutter. The temporal property decides whether that's safe.
		Ok(())
	}
}

impl<E: Scenario> Fair for Schedule<E> {
	type Class = ();

	fn fairness(&self, _: &E) -> Option<()> {
		// The environment eventually takes *some* enabled step. It cannot
		// manufacture a wake once every participant has parked.
		Some(())
	}

	fn strong(_: &()) -> bool {
		false
	}
}
