//! A codec pinned to one OS thread, driven from anywhere over a channel.
//!
//! Shared by [`encode::Sink`](crate::encode::Sink) and
//! [`decode::Sink`](crate::decode::Sink), which differ only in the requests they
//! serve and the outputs they queue. The reason both need it is the same: on Windows a Media Foundation
//! transform's COM apartment is per-thread, so the codec has to be created,
//! driven, and dropped on one thread, and a `!Send`-in-practice handle cannot be
//! left to migrate between executor workers or FFI callers.
//!
//! On macOS and iOS the reason is the caller's executor instead: VideoToolbox
//! decode, the NV12 download, and encode or resize work run long enough per
//! picture that several 1080p60 streams inline would starve the binding's host
//! executor or tokio workers.
//!
//! This owns the parts that are easy to get subtly wrong (the open handshake,
//! the cancellation poison, teardown on drop). Each codec supplies its own
//! request type and serve loop, and picks its [`Teardown`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use tokio::sync::{mpsc, oneshot};

use crate::Error;

/// Outputs the codec thread readied and the caller has not popped yet.
///
/// The thread fills it before replying to the call that readied them, so a
/// caller that awaited that call pops synchronously. Reused, so it stops
/// allocating once it has held one call's worth.
pub(crate) struct Queue<T>(Arc<Mutex<VecDeque<T>>>);

impl<T> Queue<T> {
	/// Lock the queue. A thread that panicked holding it left only whole items.
	pub(crate) fn lock(&self) -> MutexGuard<'_, VecDeque<T>> {
		self.0.lock().unwrap_or_else(|err| err.into_inner())
	}

	/// Pop the oldest output.
	pub(crate) fn pop(&self) -> Option<T> {
		self.lock().pop_front()
	}
}

impl<T> Default for Queue<T> {
	fn default() -> Self {
		Self(Arc::default())
	}
}

impl<T> Clone for Queue<T> {
	fn clone(&self) -> Self {
		Self(self.0.clone())
	}
}

/// The reply channel a worker thread uses to report that its codec is built.
///
/// Sending what the codec resolved to (`I`, at least its backend name) hands the
/// caller a live worker; sending an error fails its `open`. Dropping it without
/// either (the thread panicked) fails it too.
pub(crate) struct Ready<I>(oneshot::Sender<Result<I, Error>>);

impl<I> Ready<I> {
	/// Report the codec as open, with what it resolved to. `false` means the
	/// caller gave up already, so the thread should exit without serving
	/// anything.
	#[must_use]
	pub(crate) fn ok(self, info: I) -> bool {
		self.0.send(Ok(info)).is_ok()
	}

	/// Report that the codec could not be built.
	pub(crate) fn err(self, err: Error) {
		let _ = self.0.send(Err(err));
	}
}

/// What dropping a [`Worker`], or cancelling its [`open`](Worker::open), waits for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Teardown {
	/// Join the thread, so the codec's teardown (COM uninit, a hardware
	/// session's release) completes before drop returns. A codec wedged in a
	/// call, or still opening, stalls the drop, the same tradeoff as the capture
	/// pump.
	Join,
	/// Leave the thread to finish its current call and drop the codec on its
	/// own, so the dropping thread (usually an executor worker) never waits on it.
	Detach,
}

/// The codec's thread and the channel to it, torn down on drop.
///
/// Apart from [`Worker`] so it owns the thread from the moment it spawns, before
/// the codec has reported anything.
struct Thread<R> {
	/// `Option` so `Drop` can drop the sender (signalling the thread to exit)
	/// before joining.
	tx: Option<mpsc::UnboundedSender<R>>,
	handle: Option<JoinHandle<()>>,
	teardown: Teardown,
}

/// A codec running on its own thread, and the channel to it.
///
/// `R` is the request type the codec's serve loop matches on, and `I` what the
/// codec reported resolving to when it opened.
pub(crate) struct Worker<R, I> {
	thread: Thread<R>,
	info: I,
	/// Set between queueing a request and taking its reply, so a cancelled call
	/// is caught rather than silently skipped. See [`Worker::request`].
	abandoned: bool,
}

impl<R: Send + 'static, I: Send + 'static> Worker<R, I> {
	/// Spawn `run` on a thread called `thread_name` and wait for it to report
	/// its codec open, so a bad config surfaces here rather than on first use.
	/// `teardown` is what dropping the worker waits for, and dropping this future
	/// once it has spawned the thread, or a failed open, waits for the same.
	///
	/// `run` owns the whole thread: build the codec, report through [`Ready`],
	/// then serve requests until the receiver closes. Everything it builds is
	/// created and dropped there, which is the point.
	pub(crate) async fn open(
		thread_name: &'static str,
		teardown: Teardown,
		run: impl FnOnce(Ready<I>, mpsc::UnboundedReceiver<R>) + Send + 'static,
	) -> Result<Self, Error> {
		let (req_tx, req_rx) = mpsc::unbounded_channel::<R>();
		let (ready_tx, ready_rx) = oneshot::channel::<Result<I, Error>>();

		// The executor's scoped subscriber does not follow a codec onto its OS thread.
		let dispatcher = tracing::dispatcher::get_default(Clone::clone);
		let handle = std::thread::Builder::new()
			.name(thread_name.into())
			.spawn(move || {
				let _guard = tracing::dispatcher::set_default(&dispatcher);
				run(Ready(ready_tx), req_rx)
			})
			.map_err(|err| Error::CodecGone(format!("failed to spawn the {thread_name} thread: {err}")))?;

		// Built before the await, so a cancelled open tears the thread down too.
		let thread = Thread {
			tx: Some(req_tx),
			handle: Some(handle),
			teardown,
		};

		let info = ready_rx
			.await
			.map_err(|_| Error::CodecGone(format!("{thread_name} thread exited before opening")))??;
		Ok(Self {
			thread,
			info,
			abandoned: false,
		})
	}

	/// What the codec reported resolving to when it opened.
	pub(crate) fn info(&self) -> &I {
		&self.info
	}

	/// Queue a request without waiting for it, mapping a dead thread onto an
	/// error. For work with nothing to report back.
	pub(crate) fn send(&self, req: R) -> Result<(), Error> {
		self.thread.tx.as_ref().ok_or_else(gone)?.send(req).map_err(|_| gone())
	}

	/// Queue a request built around a fresh oneshot and await its reply, mapping
	/// a dead thread onto an error either way.
	///
	/// The flag is what makes a cancelled call safe. Dropping this future after
	/// the send leaves the request queued: the thread still runs it and still
	/// advances the codec, but its reply lands in a dropped receiver. Letting the
	/// next call proceed would produce a stream quietly missing whatever that
	/// request produced, so the worker refuses instead.
	pub(crate) async fn request<T>(
		&mut self,
		build: impl FnOnce(oneshot::Sender<Result<T, Error>>) -> R,
	) -> Result<T, Error> {
		if self.abandoned {
			return Err(abandoned());
		}
		let (resp_tx, resp_rx) = oneshot::channel();
		self.send(build(resp_tx))?;

		self.abandoned = true;
		let reply = resp_rx.await;
		// Only reached if this future was polled to completion; a cancelled one
		// never gets here and leaves the flag set.
		self.abandoned = false;

		reply.map_err(|_| gone())?
	}
}

impl<R> Drop for Thread<R> {
	fn drop(&mut self) {
		// Drop the sender so the thread's `blocking_recv` returns `None` and it
		// exits, dropping the codec on its own thread.
		self.tx.take();
		let Some(handle) = self.handle.take() else {
			return;
		};
		// A reply can resume its caller inline on the codec thread, which cannot join itself.
		let own = handle.thread().id() == std::thread::current().id();
		match self.teardown {
			Teardown::Join if !own => {
				let _ = handle.join();
			}
			Teardown::Join | Teardown::Detach => detached::push(handle),
		}
	}
}

/// Threads a dropped [`Worker`] left to exit on their own.
mod detached {
	use std::thread::JoinHandle;

	#[cfg(test)]
	thread_local! {
		static DETACHED: std::cell::RefCell<Vec<JoinHandle<()>>> = const { std::cell::RefCell::new(Vec::new()) };
	}

	/// Kept per dropping thread under test so [`join`](super::join_detached) can wait them out.
	#[cfg(test)]
	pub(super) fn push(handle: JoinHandle<()>) {
		DETACHED.with_borrow_mut(|detached| detached.push(handle));
	}

	#[cfg(not(test))]
	pub(super) fn push(handle: JoinHandle<()>) {
		drop(handle);
	}

	#[cfg(test)]
	pub(super) fn take() -> Vec<JoinHandle<()>> {
		DETACHED.take()
	}
}

/// Wait for every codec thread a [`Worker`] dropped on this thread left behind,
/// so a test reads the codec's teardown deterministically. A no-op for workers
/// that join on drop.
#[cfg(test)]
pub(crate) fn join_detached() {
	for handle in detached::take() {
		let _ = handle.join();
	}
}

fn gone() -> Error {
	Error::CodecGone("the codec thread stopped unexpectedly".to_owned())
}

fn abandoned() -> Error {
	Error::CodecGone("a cancelled call left the codec ahead of this stream".to_owned())
}

#[cfg(test)]
mod test;
