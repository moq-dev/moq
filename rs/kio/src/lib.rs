//! Producer/consumer shared state with async waker-based notification.
//!
//! This crate provides [`Producer`] and [`Consumer`] types that share state through
//! a mutex-protected value. Producers can modify the state and consumers are
//! automatically notified via async wakers. The channel auto-closes when all
//! producers are dropped.
//!
//! For state that both sides legitimately mutate (e.g. a reverse request queue),
//! [`Shared`] is a role-less sibling: every handle can lock, read, or park on a
//! predicate, with no liveness of its own.
//!
//! [`Watch`] wraps a [`Consumer`] for one predicate that reads only its value, so a
//! re-poll the channel hasn't changed since skips the predicate and the lock.
//!
//! [`Queue`] is a poll-native FIFO queue built in the same style: role-less
//! clone-able handles, bounded or unbounded, with separate wake lists for the
//! push and pop sides.
//!
//! [`log`] is an append-only log whose readers take committed entries by index
//! without a lock, for fan-out state paired with a channel that parks them.
//!
//! [`Bridge`] lets many waiters poll one `Context`-based handle, the inverse of [`Park`].
//!
//! [`coop`] bounds the passes a loop makes per poll, so one that always finds
//! work ready still yields.
//!
//! [`clock`] is the time those waits run on: logical instants, wall time,
//! deadlines, timers, and a deterministic simulator for tests.
//!
//! [`sim_always!`] and [`sim_sometimes!`] mark invariants and edge cases in library code
//! for the simulator to check; without the `sim` feature they compile to nothing.
//!
//! With the `model` feature, `kio::model` checks a pure state machine by visiting every
//! state it can reach, printing the shortest trace to a broken rule.
//!
//! Every wait is a `poll_*` method first. The `async` feature adds the `async fn` that
//! awaits each one, so a build without it compiles no coroutines (`async` bodies).
//!
//! With the `macros` feature, `#[kio::machine]` writes a `poll_*` state machine from
//! straight-line code with explicit waits, and `#[kio::wrapper]` generates the `async
//! fn` that awaits a `poll_*` method.
//!
//! # Lock order
//!
//! Debug builds check lock order when `KIO_LOCK_ORDER=1` is in the environment. Each
//! [`Lock`] and each channel behind a [`Producer`], [`Consumer`], or [`Shared`] has a class,
//! the type it guards and where it was made (the call to `new` or `default`), and taking a lock while
//! holding another records that order between their classes. Once one thread takes classes
//! in an order another took them the other way, the process exits with the acquisition sites,
//! whether or not the two ever collided; nesting two locks of one class counts too.
//! Release builds compile none of it.

#![warn(missing_docs)]
// Verus's attribute syntax puts macro attributes on statements in `log`'s proof. Only
// Verus, which allows unstable features, sets the cfg.
#![cfg_attr(verus_keep_ghost, feature(proc_macro_hygiene))]

// Runs the README's example as a doctest, so it keeps building against the API.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

use std::{
	fmt,
	sync::atomic::{AtomicUsize, Ordering},
};

mod assert;
mod channel;
mod lock;
mod order;
mod waiter;

pub mod clock;
pub mod coop;
pub mod log;
#[cfg(feature = "model")]
pub mod model;

mod bridge;
mod consumer;
mod pending;
mod producer;
mod queue;
mod shared;
mod task;
mod watch;
mod weak;

#[cfg(test)]
mod tests;

#[cfg(feature = "macros")]
pub use kio_macros::{machine, wrapper};

pub use bridge::Bridge;
pub use channel::{Mut, Ref};
pub use consumer::Consumer;
pub use lock::{Lock, LockGuard};
pub use pending::Pending;
pub use producer::{Producer, Unwanted};
pub use queue::{PushError, Queue};
pub use shared::Shared;
pub use task::{Task, TaskKey, Tasks};
pub use waiter::{Hold, Park, Waiter, WaiterList, hold, wait, wake};
pub use watch::Watch;
pub use weak::{ConsumerPassive, ProducerPassive, Weak};

/// Run an `async fn` test to completion on [`clock::sim::run`].
#[cfg(feature = "sim")]
pub use kio_macros::test;

// So `#[kio::test]` resolves inside this crate's own tests, and the wrappers
// `#[kio::wrapper]` generates here reach `::kio::wait`.
#[cfg(any(test, feature = "async"))]
extern crate self as kio;

/// Bytes an `Arc<T>` allocation occupies: `T` behind two reference counts, padded to
/// `T`'s alignment and rounded up to the whole layout's.
///
/// The `const` equivalent of `Layout::extend` followed by `pad_to_align`, neither of
/// which is `const`. `arc_heap_matches_layout` holds it to those.
const fn arc_heap<T>() -> usize {
	let counts = 2 * size_of::<usize>();
	let align = align_of::<T>();
	let layout = if align > align_of::<usize>() {
		align
	} else {
		align_of::<usize>()
	};
	(counts.next_multiple_of(align) + size_of::<T>()).next_multiple_of(layout)
}

#[cfg(test)]
mod heap {
	use std::alloc::Layout;

	// Not a glob: it would import `test`, kio's attribute, over the built-in one.
	use super::{arc_heap, channel::Channel};

	/// [`arc_heap`] hand-rolls what `Layout` does, because `Layout` isn't `const`. Hold
	/// it to the real thing, including a `T` aligned past the reference counts.
	#[test]
	fn arc_heap_matches_layout() {
		#[repr(align(64))]
		struct Overaligned;

		fn layout<T>() -> usize {
			Layout::new::<[usize; 2]>()
				.extend(Layout::new::<T>())
				.unwrap()
				.0
				.pad_to_align()
				.size()
		}

		assert_eq!(arc_heap::<u8>(), layout::<u8>());
		assert_eq!(arc_heap::<Overaligned>(), layout::<Overaligned>());
		assert_eq!(arc_heap::<Channel<()>>(), layout::<Channel<()>>());
	}
}

/// The channel closed before the awaited condition held.
///
/// The `async` methods report closure with this instead of handing back a [`Ref`],
/// because a guard bound from an `Err` and held across a later `.await` would keep
/// kio's mutex locked and stall every other handle. The synchronous `poll_*`/`write`
/// methods still return a [`Ref`]: there is no await to deadlock across, and the
/// caller already holds the lock. If you need the final state after an `async`
/// method returns `Closed`, call `read()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Closed;

impl fmt::Display for Closed {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "channel closed")
	}
}

impl std::error::Error for Closed {}

#[derive(Debug)]
pub(crate) struct Counts {
	pub producers: AtomicUsize,
	pub consumers: AtomicUsize,
}

impl Counts {
	/// Add a consumer only while one already exists, so demand never goes from zero to one here.
	// A hand-rolled loop: `fetch_update` is deprecated from Rust 1.99 and its replacement,
	// `try_update`, needs 1.95, above the 1.91 floor.
	pub fn join_consumers(&self) -> bool {
		let mut count = self.consumers.load(Ordering::Acquire);
		while count > 0 {
			match self
				.consumers
				.compare_exchange_weak(count, count + 1, Ordering::AcqRel, Ordering::Acquire)
			{
				Ok(_) => return true,
				Err(actual) => count = actual,
			}
		}
		false
	}
}

impl Default for Counts {
	fn default() -> Self {
		Self {
			producers: AtomicUsize::new(1),
			consumers: AtomicUsize::new(0),
		}
	}
}

#[cfg(test)]
mod invariants;
