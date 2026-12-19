//! One UDP reactor per worker pool. A pool's shutdown must join its reactor before
//! an embedder can unload the library, even when endpoint handles are still alive.

use std::{
	collections::HashMap,
	io,
	sync::{LazyLock, Mutex},
	thread,
};
use tokio::{
	runtime::{Handle, Id},
	sync::oneshot,
};

static REACTORS: LazyLock<Mutex<HashMap<Id, Reactor>>> = LazyLock::new(Default::default);

struct Reactor {
	handle: Handle,
	stop: oneshot::Sender<()>,
	thread: thread::JoinHandle<()>,
}

/// Held by a parked task until the pool cancels its tasks, even if never polled.
struct Owner(Id);

impl Drop for Owner {
	fn drop(&mut self) {
		let reactor = REACTORS.lock().unwrap().remove(&self.0).unwrap();
		let _ = reactor.stop.send(());
		// No registry lock across the join. Dropping the runtime releases every endpoint.
		if reactor.thread.join().is_err() {
			tracing::error!("QUIC I/O thread panicked");
		}
	}
}

pub(super) fn get(pool: &Handle) -> io::Result<Handle> {
	let id = pool.id();
	let mut reactors = REACTORS.lock().unwrap();
	if let Some(reactor) = reactors.get(&id) {
		return Ok(reactor.handle.clone());
	}

	let (stop, stopped) = oneshot::channel();
	let (ready, started) = std::sync::mpsc::sync_channel(1);
	let thread = thread::Builder::new().name("moq-quic-io".into()).spawn(move || {
		match tokio::runtime::Builder::new_current_thread().enable_all().build() {
			Ok(runtime) => {
				let _ = ready.send(Ok(runtime.handle().clone()));
				let _ = runtime.block_on(stopped);
			}
			Err(error) => {
				let _ = ready.send(Err(error));
			}
		}
	})?;
	let handle = match started
		.recv()
		.map_err(io::Error::other)
		.and_then(std::convert::identity)
	{
		Ok(handle) => handle,
		Err(error) => {
			let _ = thread.join();
			return Err(error);
		}
	};
	reactors.insert(
		id,
		Reactor {
			handle: handle.clone(),
			stop,
			thread,
		},
	);
	// Spawning during shutdown can drop the task immediately, taking this lock.
	drop(reactors);
	let owner = Owner(id);
	drop(pool.spawn(async move {
		let _owner = owner;
		std::future::pending::<()>().await;
	}));
	Ok(handle)
}
