//! The tokio runtime moq-tokio runs in: the caller's, else a fallback started on first use.
//!
//! A caller outside tokio, such as a C binding polling futures from its own event
//! loop, gets a process-wide multi-threaded runtime instead of a panic. Its workers
//! drive the sockets, timers, and tasks the entry points create, and wake whatever
//! executor polls the futures. A caller inside tokio never starts it.

use std::{pin::Pin, sync::OnceLock};

/// A spawned future, boxed so tokio's task machinery (vtable, harness, panic
/// catching) compiles once per output type instead of once per future type.
pub(crate) type Task<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Enter the fallback runtime until the guard drops, unless the caller is already in one
/// or in the `kio::clock` simulator, which runs what the guard would hand the fallback.
pub(crate) fn enter() -> Option<tokio::runtime::EnterGuard<'static>> {
	#[cfg(feature = "test-support")]
	if kio::clock::sim::is_running() {
		return None;
	}
	match tokio::runtime::Handle::try_current() {
		Ok(_) => None,
		Err(_) => Some(fallback().enter()),
	}
}

/// Where detached tasks run, captured once so tasks spawned later land beside the first.
#[derive(Debug, Clone)]
pub(crate) enum Spawner {
	/// The caller's tokio runtime, else the fallback.
	Tokio(tokio::runtime::Handle),
	/// The `kio::clock` simulator the caller was running in.
	#[cfg(feature = "test-support")]
	Sim,
}

impl Spawner {
	/// The `kio::clock` simulator when called inside one, else the caller's runtime or the fallback.
	pub(crate) fn current() -> Self {
		#[cfg(feature = "test-support")]
		if kio::clock::sim::is_running() {
			return Self::Sim;
		}
		Self::Tokio(tokio::runtime::Handle::try_current().unwrap_or_else(|_| fallback().handle().clone()))
	}

	/// Run `future` in the background, with nobody to join it.
	pub(crate) fn spawn<F>(&self, future: F)
	where
		F: Future + Send + 'static,
		F::Output: Send + 'static,
	{
		self.spawn_task(Box::pin(async move { drop(future.await) }));
	}

	#[inline(never)]
	fn spawn_task(&self, task: Task<()>) {
		match self {
			Self::Tokio(handle) => drop(handle.spawn(task)),
			#[cfg(feature = "test-support")]
			Self::Sim => drop(kio::clock::sim::spawn(task)),
		}
	}
}

/// Run `future` in the background with nobody to join it, where [`Spawner::current`] picks.
pub(crate) fn detach<F>(future: F)
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	Spawner::current().spawn(future);
}

fn fallback() -> &'static tokio::runtime::Runtime {
	// Its workers would wake the simulator's tasks at moments no seed replays.
	#[cfg(feature = "test-support")]
	assert!(
		!kio::clock::sim::is_running(),
		"moq-tokio's fallback runtime started inside kio's simulator; give the simulated client a `sim` host or `network`"
	);
	static FALLBACK: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
	FALLBACK.get_or_init(|| {
		tokio::runtime::Builder::new_multi_thread()
			.enable_all()
			.thread_name("moq-tokio")
			.build()
			.expect("failed to start the fallback tokio runtime")
	})
}

/// Run `future` with [`enter`] held for each poll, since a poll may spawn or make timers.
pub(crate) async fn scope<F: Future>(future: F) -> F::Output {
	let mut future = std::pin::pin!(future);
	std::future::poll_fn(|cx| {
		let _runtime = enter();
		future.as_mut().poll(cx)
	})
	.await
}

/// Spawn `future` on the caller's runtime, else the fallback.
pub(crate) fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	let _runtime = enter();
	spawn_task(Box::pin(future))
}

#[inline(never)]
fn spawn_task<T: Send + 'static>(task: Task<T>) -> tokio::task::JoinHandle<T> {
	tokio::spawn(task)
}

/// Box `future` as a [`Task`], for spawners such as `JoinSet` with no helper here.
pub(crate) fn boxed<F>(future: F) -> Task<F::Output>
where
	F: Future + Send + 'static,
{
	Box::pin(future)
}

/// Spawn `future` on `handle`, boxed as [`Task`].
pub(crate) fn spawn_on<F>(handle: &tokio::runtime::Handle, future: F) -> tokio::task::JoinHandle<F::Output>
where
	F: Future + Send + 'static,
	F::Output: Send + 'static,
{
	spawn_task_on(handle, Box::pin(future))
}

#[inline(never)]
fn spawn_task_on<T: Send + 'static>(handle: &tokio::runtime::Handle, task: Task<T>) -> tokio::task::JoinHandle<T> {
	handle.spawn(task)
}
