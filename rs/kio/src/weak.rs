use std::{
	sync::{self, Arc, atomic::Ordering},
	task::Poll,
};

use crate::{
	Closed, Counts,
	channel::{Channel, Mut, Ref},
	consumer::Consumer,
	producer::Producer,
	waiter::*,
};

/// A handle that keeps neither the channel open nor its state alive
/// ([`Producer::downgrade`](crate::Producer::downgrade)).
///
/// Unlike [`ProducerPassive`], which keeps the state allocated so it stays readable after
/// the channel closes, this drops with the last real handle. That makes it the one
/// handle you can store *inside* the state it points at (a child holding a link back to
/// its parent, say) without the two keeping each other alive forever.
///
/// [`upgrade`](Self::upgrade) it back to a [`Producer`] while the channel is still live.
///
/// The handle is `Send + Sync` exactly when `T: Send`.
///
/// ```compile_fail,E0277
/// fn require_send<T: Send>() {}
/// require_send::<kio::Weak<std::rc::Rc<()>>>();
/// ```
///
/// ```compile_fail,E0277
/// fn require_sync<T: Sync>() {}
/// require_sync::<kio::Weak<std::rc::Rc<()>>>();
/// ```
pub struct Weak<T> {
	pub(crate) state: sync::Weak<Channel<T>>,
	pub(crate) counts: Arc<Counts>,
}

crate::channel::handle_traits!(Weak { state, counts });

impl<T> Weak<T> {
	/// A handle that never upgrades, mirroring [`std::sync::Weak::new`].
	///
	/// Useful as a placeholder for a link that isn't wired up yet, or that a
	/// standalone (channel-less) value doesn't have.
	pub fn new() -> Self {
		Self {
			state: sync::Weak::new(),
			counts: Arc::new(Counts::default()),
		}
	}

	/// Recover a [`Producer`], or `None` once the state has been dropped or the
	/// channel closed.
	///
	/// This counts: while the returned producer lives the channel stays open, and
	/// dropping it can be what finally closes it.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn upgrade(&self) -> Option<Producer<T>> {
		// Reuse `ProducerPassive::upgrade`'s increment-then-check ordering, which is what keeps the
		// last `Producer::drop` from closing the channel out from under us.
		ProducerPassive {
			state: self.state.upgrade()?,
			counts: self.counts.clone(),
		}
		.upgrade()
	}

	/// Read the state while another handle keeps it allocated, even once the channel
	/// closed. Counts as neither a producer nor a consumer. `None` once it was dropped.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn read<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
		let state = self.state.upgrade()?;
		let guard = state.read();
		Some(f(&guard))
	}

	/// [`Producer::write_any`](crate::Producer::write_any) while another handle keeps the
	/// state allocated, even once the channel closed, which stays closed. Counts as neither a
	/// producer nor a consumer, so it never keeps the state allocated past `f`: `None` once
	/// every other handle dropped it.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn write_any<R>(&self, f: impl FnOnce(Mut<'_, T>) -> R) -> Option<R> {
		let state = self.state.upgrade()?;
		Some(f(Mut::new(state.read())))
	}
}

impl<T> Default for Weak<T> {
	fn default() -> Self {
		Self::new()
	}
}

impl<T> Clone for Weak<T> {
	fn clone(&self) -> Self {
		Self {
			state: self.state.clone(),
			counts: self.counts.clone(),
		}
	}
}

impl<T> std::fmt::Debug for Weak<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Weak")
			.field("alive", &(self.state.strong_count() > 0))
			.finish()
	}
}

/// A producing-side handle that counts as neither a producer nor a consumer
/// ([`Producer::passive`](crate::Producer::passive)).
///
/// It never keeps the channel open. Upgrade it to a [`Producer`] while the channel is
/// live, or create a [`Consumer`] to read even after closure.
///
/// It does keep the state *allocated*, which is what lets it read a closed channel's final
/// value. Reach for [`Weak`] instead when the handle is stored inside that same state.
///
/// The handle is `Send + Sync` exactly when `T: Send`.
///
/// ```compile_fail,E0277
/// fn require_send<T: Send>() {}
/// require_send::<kio::ProducerPassive<std::rc::Rc<()>>>();
/// ```
///
/// ```compile_fail,E0277
/// fn require_sync<T: Sync>() {}
/// require_sync::<kio::ProducerPassive<std::rc::Rc<()>>>();
/// ```
#[derive(Debug)]
pub struct ProducerPassive<T> {
	pub(crate) state: Arc<Channel<T>>,
	pub(crate) counts: Arc<Counts>,
}

crate::channel::handle_traits!(ProducerPassive { state, counts });

impl<T> ProducerPassive<T> {
	/// Upgrade to a [`Producer`], returning `None` if the channel is already closed.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn upgrade(&self) -> Option<Producer<T>> {
		{
			// Registering under the same lock that guards `closed` is what makes the
			// returned producer keep the channel open: a concurrent last-producer drop
			// either closes first (and we bail) or sees our count and doesn't close.
			let state = self.state.read();
			if state.is_closed() {
				return None;
			}
			self.counts.producers.fetch_add(1, Ordering::Relaxed);
		}

		Some(Producer {
			state: self.state.clone(),
			counts: self.counts.clone(),
		})
	}

	/// Create a consumer that can read the final value even after the channel closes.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn consume(&self) -> Consumer<T> {
		crate::consumer::consume(&self.state, &self.counts)
	}

	/// Create an [`ConsumerPassive`], which reads the state without joining the consumer count.
	pub fn consume_passive(&self) -> ConsumerPassive<T> {
		ConsumerPassive {
			state: self.state.clone(),
			counts: self.counts.clone(),
		}
	}

	/// Create a consumer only if the channel is open.
	///
	/// The closed check and count increment share the lock held by
	/// [`Producer::write_unwanted`], so an idle teardown either sees this consumer
	/// or closes the channel before this returns `None`.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn try_consume(&self) -> Option<Consumer<T>> {
		crate::consumer::consume_open(&self.state, &self.counts)
	}

	/// Get read-only access to the shared state.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn read(&self) -> Ref<'_, T> {
		self.state.read()
	}

	/// Returns `true` if the channel has been closed.
	pub fn is_closed(&self) -> bool {
		self.state.is_closed()
	}

	/// Resolves once the channel is closed.
	#[cfg_attr(feature = "async", kio_macros::wrapper)]
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_closed(&self, waiter: &Waiter) -> Poll<()> {
		self.state.poll_closed(waiter)
	}

	/// Whether any consumer handle exists right now.
	///
	/// A point-in-time snapshot with no registration; use
	/// [`Self::poll_wanted_changed`] to wait for it to change instead.
	pub fn wanted(&self) -> bool {
		self.counts.consumers.load(Ordering::Relaxed) > 0
	}

	/// Poll for [`Self::wanted`] to differ from `last`: `Ready(Ok)` with the new value once
	/// it does, [`Closed`] if the channel closed first, else `Pending`.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_wanted_changed(&self, waiter: &Waiter, last: bool) -> Poll<Result<bool, Closed>> {
		crate::consumer::poll_wanted_changed(&self.state, &self.counts, waiter, last)
	}

	/// Poll for [`Self::wanted`] to differ from `last`, whether or not the channel closed:
	/// a closed channel's consumers may still be draining its final value. `Ready` with the
	/// new value once it does, else `Pending`.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_held_changed(&self, waiter: &Waiter, last: bool) -> Poll<bool> {
		crate::consumer::poll_held_changed(&self.state, &self.counts, waiter, last)
	}

	/// Returns `true` if both handles share the same underlying state.
	pub fn is_clone(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.state, &other.state)
	}
}

impl<T> Clone for ProducerPassive<T> {
	fn clone(&self) -> Self {
		Self {
			state: self.state.clone(),
			counts: self.counts.clone(),
		}
	}
}

/// A consuming-side handle that counts as neither a producer nor a consumer
/// ([`Consumer::passive`](crate::Consumer::passive)).
///
/// It never keeps the channel open and is never demand. Like [`ProducerPassive`] it keeps
/// the state allocated, but it can only mint more [`Consumer`]s, so a read-only handle can
/// never grow write access.
///
/// The handle is `Send + Sync` exactly when `T: Send`.
///
/// ```compile_fail,E0277
/// fn require_send<T: Send>() {}
/// require_send::<kio::ConsumerPassive<std::rc::Rc<()>>>();
/// ```
///
/// ```compile_fail,E0277
/// fn require_sync<T: Sync>() {}
/// require_sync::<kio::ConsumerPassive<std::rc::Rc<()>>>();
/// ```
#[derive(Debug)]
pub struct ConsumerPassive<T> {
	pub(crate) state: Arc<Channel<T>>,
	pub(crate) counts: Arc<Counts>,
}

crate::channel::handle_traits!(ConsumerPassive { state, counts });

impl<T> ConsumerPassive<T> {
	/// Create a consumer that can read the final value even after the channel closes.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn consume(&self) -> Consumer<T> {
		crate::consumer::consume(&self.state, &self.counts)
	}

	/// Get read-only access to the shared state.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn read(&self) -> Ref<'_, T> {
		self.state.read()
	}

	/// Poll the shared state with a closure, exactly as [`Consumer::poll`] does.
	///
	/// Available here so a watcher can register for changes without joining the
	/// consumer count, which is what [`Producer::poll_wanted_changed`](crate::Producer::poll_wanted_changed)
	/// keys off.
	#[cfg_attr(any(debug_assertions, feature = "sim"), track_caller)]
	pub fn poll<F, R>(&self, waiter: &Waiter, f: F) -> Poll<Result<R, Ref<'_, T>>>
	where
		F: FnOnce(&Ref<'_, T>) -> Poll<R>,
	{
		self.state.poll(waiter, f)
	}

	/// Returns `true` if the channel has been closed.
	pub fn is_closed(&self) -> bool {
		self.state.is_closed()
	}

	/// Resolves once the channel is closed.
	#[cfg_attr(feature = "async", kio_macros::wrapper)]
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_closed(&self, waiter: &Waiter) -> Poll<()> {
		self.state.poll_closed(waiter)
	}

	/// Returns `true` if both handles share the same underlying state.
	pub fn is_clone(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.state, &other.state)
	}
}

impl<T> Clone for ConsumerPassive<T> {
	fn clone(&self) -> Self {
		Self {
			state: self.state.clone(),
			counts: self.counts.clone(),
		}
	}
}

#[cfg(test)]
mod test {
	use super::*;

	/// A closed, consumer-free channel reports the same thing through either handle.
	/// Both check closure before the consumer count, so neither reports `Ok(())` for a
	/// channel that is merely out of consumers because it's dead.
	#[tokio::test]
	async fn passive_and_producer_agree_once_closed() {
		let producer = Producer::new(0u32);
		let passive = producer.passive();

		// No consumers were ever created, and the channel is now closed.
		producer.close().expect("open");

		for last in [false, true] {
			assert_eq!(producer.wanted_changed(last).await, Err(Closed));
			assert_eq!(crate::wait(|w| passive.poll_wanted_changed(w, last)).await, Err(Closed));
		}
	}

	/// While the channel is open the two handles still agree on the consumer count.
	#[tokio::test]
	async fn passive_and_producer_agree_while_open() {
		let producer = Producer::new(0u32);
		let passive = producer.passive();

		assert!(!producer.wanted());
		assert!(!passive.wanted());

		let consumer = producer.consume();
		assert_eq!(producer.wanted_changed(false).await, Ok(true));
		assert_eq!(crate::wait(|w| passive.poll_wanted_changed(w, false)).await, Ok(true));

		drop(consumer);
		assert_eq!(crate::wait(|w| passive.poll_wanted_changed(w, true)).await, Ok(false));
	}

	/// A state holding a handle back to itself is still deallocated once the last real
	/// handle drops. `ProducerPassive` would keep it (and everything it owns) alive forever.
	#[test]
	fn weak_breaks_a_self_reference() {
		struct Node {
			// Only its refcount matters: it's how the test sees the state deallocate.
			_alive: Arc<()>,
			back: Option<Weak<Node>>,
		}

		let alive = Arc::new(());
		let producer = Producer::new(Node {
			_alive: alive.clone(),
			back: None,
		});
		producer.write().ok().expect("open").back = Some(producer.downgrade());
		assert_eq!(Arc::strong_count(&alive), 2, "the state is alive");

		let weak = producer.downgrade();
		assert!(weak.upgrade().is_some(), "upgradeable while the channel is live");

		drop(producer);
		assert_eq!(Arc::strong_count(&alive), 1, "the state is gone despite the cycle");
		assert!(weak.upgrade().is_none());
	}

	/// A closed channel never upgrades, even while a consumer is still draining it.
	/// Producing into it again would resurrect a channel every reader has been told
	/// is over.
	#[test]
	fn weak_does_not_upgrade_once_closed() {
		let producer = Producer::new(0u32);
		let weak = producer.downgrade();
		let consumer = producer.consume();

		drop(producer);
		assert!(weak.upgrade().is_none(), "closed, despite the state being alive");

		drop(consumer);
		assert!(weak.upgrade().is_none());
	}

	/// A closed channel stays readable through the weak handle while any handle keeps
	/// it allocated, without that read reopening it or counting as demand.
	#[test]
	fn weak_reads_a_closed_channel() {
		let producer = Producer::new(7u32);
		let weak = producer.downgrade();
		let consumer = producer.consume();

		drop(producer);
		assert_eq!(weak.read(|value| *value), Some(7));
		assert!(weak.upgrade().is_none(), "reading does not reopen it");

		drop(consumer);
		assert_eq!(weak.read(|value| *value), None);
	}

	/// An upgrade racing the last producer's drop either loses (no handle) or wins
	/// (a handle that is genuinely open). It must never hand back a producer for a
	/// channel that the drop is about to close.
	///
	/// A smoke test, not a reproducer: the window is a few instructions wide and this
	/// doesn't trip on the unsynchronized ordering even with the barrier. What rules
	/// the interleaving out is doing the count transition under the state lock.
	#[test]
	fn upgrade_never_wins_a_closing_channel() {
		for _ in 0..2_000 {
			let producer = Producer::new(0u32);
			let weak = producer.downgrade();
			// Keeps the state allocated so the upgrade is about the channel, not the
			// allocation.
			let consumer = producer.consume();

			// Line both threads up on the drop/upgrade window.
			let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
			let dropper = {
				let gate = gate.clone();
				std::thread::spawn(move || {
					gate.wait();
					drop(producer);
				})
			};

			gate.wait();
			if let Some(upgraded) = weak.upgrade() {
				assert!(
					upgraded.write().is_ok(),
					"an upgrade must not resolve a closing channel"
				);
			}
			dropper.join().expect("dropper panicked");
			drop(consumer);
		}
	}

	/// An upgrade counts as a producer for as long as it lives, so the channel can't
	/// close underneath it.
	#[test]
	fn upgrade_holds_the_channel_open() {
		let producer = Producer::new(0u32);
		let weak = producer.downgrade();
		let consumer = producer.consume();

		let upgraded = weak.upgrade().expect("open");

		drop(producer);
		assert!(!consumer.is_closed(), "the upgrade keeps it open");

		drop(upgraded);
		assert!(consumer.is_closed(), "dropping the last one closes it");
	}

	/// An passive consumer waits on the value without counting as a reader, so the producer
	/// never sees demand from it.
	#[test]
	fn passive_consumer_polls_without_demand() {
		struct Count(std::sync::atomic::AtomicUsize);
		impl std::task::Wake for Count {
			fn wake(self: Arc<Self>) {
				self.0.fetch_add(1, Ordering::Relaxed);
			}
		}

		let producer = Producer::new(0u32);
		let passive = producer.consume().passive();
		assert!(!producer.wanted());

		let count = Arc::new(Count(Default::default()));
		let waiter = Waiter::new(std::task::Waker::from(count.clone()));
		let changed = |value: &Ref<'_, u32>| {
			if **value > 0 {
				Poll::Ready(**value)
			} else {
				Poll::Pending
			}
		};
		assert!(passive.poll(&waiter, changed).is_pending());
		assert!(!producer.wanted(), "an passive poll counted as a reader");

		*producer.write().ok().expect("open") = 3;
		assert_eq!(
			count.0.load(Ordering::Relaxed),
			1,
			"the write missed the passive waiter"
		);
		assert!(matches!(passive.poll(&waiter, changed), Poll::Ready(Ok(3))));
	}

	#[tokio::test]
	async fn passive_consumer_reads_and_observes_close() {
		let producer = Producer::new(7u32);
		let consumer = producer.consume();
		let passive = consumer.passive();

		assert_eq!(*passive.read(), 7);
		assert!(!passive.is_closed());

		// Dropping the last producer closes the channel, resolving `closed()`.
		drop(producer);
		passive.closed().await;
		assert!(passive.is_closed());
		assert!(passive.read().is_closed());
	}
}
