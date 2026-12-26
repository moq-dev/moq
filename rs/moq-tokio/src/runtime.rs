//! The tokio runtime moq-tokio runs in: the caller's, else a fallback started on first use.
//!
//! A caller outside tokio, such as a C binding polling futures from its own event
//! loop, gets a process-wide multi-threaded runtime instead of a panic. Its workers
//! drive connections and timers. Real QUIC sockets on a worker pool share a
//! dedicated I/O thread. A caller inside tokio never starts the fallback.

use std::{pin::Pin, sync::OnceLock};

mod quic;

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

	/// Only a worker pool benefits from taking the socket out of its run queue. A
	/// current-thread worker already owns its shard, and a simulation owns its clock.
	pub(crate) fn multi_thread(&self) -> bool {
		#[cfg(feature = "_manual")]
		if kio::clock::Installed::current().is_some() {
			return false;
		}
		matches!(self, Self::Tokio(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
	}

	/// Keep the UDP reactor and real endpoint drivers together, away from the thousands
	/// of connection tasks competing for worker time during a join storm.
	pub(crate) fn quic_io(&self) -> std::io::Result<Self> {
		match self {
			Self::Tokio(pool) if self.multi_thread() => quic::get(pool).map(Self::Tokio),
			_ => Ok(self.clone()),
		}
	}

	/// Enter the runtime until the guard drops, so what a caller elsewhere registers lands here.
	/// The simulator has none to enter.
	pub(crate) fn enter(&self) -> Option<tokio::runtime::EnterGuard<'_>> {
		match self {
			Self::Tokio(handle) => Some(handle.enter()),
			#[cfg(feature = "test-support")]
			Self::Sim => None,
		}
	}

	/// Run `future` in the background, with nobody to join it. The simulator names a task by the
	/// caller.
	#[cfg_attr(feature = "test-support", track_caller)]
	pub(crate) fn spawn<F>(&self, future: F)
	where
		F: Future + Send + 'static,
		F::Output: Send + 'static,
	{
		// Mapped, not awaited in an async block, which would hold the future twice: once as
		// its capture and once as the awaited value.
		let task = boxed(futures_util::FutureExt::map(future, drop));
		match self {
			Self::Tokio(handle) => drop(handle.spawn(task)),
			#[cfg(feature = "test-support")]
			Self::Sim => drop(kio::clock::sim::spawn(task)),
		}
	}
}

/// Register a real QUIC socket on the reactor that drives its endpoint.
pub(crate) fn udp_socket(socket: std::net::UdpSocket) -> std::io::Result<tokio::net::UdpSocket> {
	kio::clock::host_time();
	let runtime = Spawner::current().quic_io()?;
	let _guard = match &runtime {
		Spawner::Tokio(handle) => handle.enter(),
		#[cfg(feature = "test-support")]
		Spawner::Sim => return Err(std::io::Error::other("a simulated endpoint needs a simulated socket")),
	};
	tokio::net::UdpSocket::from_std(socket)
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
	tokio::spawn(boxed(future))
}

/// Box `future` before spawning it, so tokio's task machinery (vtable, harness, panic
/// catching) compiles once per output type instead of once per future type.
pub(crate) fn boxed<F>(future: F) -> Pin<Box<dyn Future<Output = F::Output> + Send + 'static>>
where
	F: Future + Send + 'static,
{
	Box::pin(future)
}
