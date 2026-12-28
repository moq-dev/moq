//! Keep the gateway Send even though the simulator's join handle is thread-local.
pub(crate) enum Task<T> {
	Host(tokio::task::JoinHandle<T>),
	#[cfg(feature = "_test")]
	// Only the owning task can poll or close the receiver. Shared Server references
	// can never observe a receiver left mid-poll by an unwind.
	Sim(std::panic::AssertUnwindSafe<tokio::sync::oneshot::Receiver<T>>),
}

impl<T: Send + 'static> Task<T> {
	pub(crate) fn spawn(future: impl Future<Output = T> + Send + 'static) -> Self {
		#[cfg(feature = "_test")]
		if kio::clock::sim::is_running() {
			let (mut tx, rx) = tokio::sync::oneshot::channel();
			drop(kio::clock::sim::spawn(async move {
				tokio::select! {
					biased;
					_ = tx.closed() => (),
					value = future => { let _ = tx.send(value); }
				}
			}));
			return Self::Sim(std::panic::AssertUnwindSafe(rx));
		}
		Self::Host(tokio::spawn(future))
	}

	pub(crate) async fn join(&mut self) -> Option<T> {
		match self {
			Self::Host(task) => task.await.ok(),
			#[cfg(feature = "_test")]
			Self::Sim(rx) => (&mut rx.0).await.ok(),
		}
	}

	pub(crate) fn abort(&mut self) {
		match self {
			Self::Host(task) => task.abort(),
			#[cfg(feature = "_test")]
			Self::Sim(rx) => rx.close(),
		}
	}
}

pub(crate) fn detach(future: impl Future<Output = ()> + Send + 'static) {
	#[cfg(feature = "_test")]
	if kio::clock::sim::is_running() {
		drop(kio::clock::sim::spawn(future));
		return;
	}
	drop(tokio::spawn(future));
}
