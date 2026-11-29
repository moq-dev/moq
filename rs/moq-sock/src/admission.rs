//! Holding a server open until the connections it admitted have left.

/// Tracks admitted connections until their handshake or session ends.
#[derive(Clone, Debug, Default)]
pub struct Admission {
	state: std::sync::Arc<kio::Producer<AdmissionState>>,
}

#[derive(Debug, Default)]
struct AdmissionState {
	active: usize,
	draining: bool,
	closed: Option<kio::clock::Instant>,
}

impl Admission {
	/// Hold the server active until the returned guard is dropped, or `None` once closed.
	pub fn enter(&self) -> Option<Admitted> {
		let mut state = self.state.write().ok()?;
		state.active += 1;
		Some(Admitted {
			state: std::sync::Arc::downgrade(&self.state),
		})
	}

	/// Refuse new admissions as soon as every active connection has left.
	pub fn drain(&self) {
		let Ok(mut state) = self.state.write() else { return };
		if state.draining {
			return;
		}
		state.draining = true;
		if state.active == 0 {
			state.closed = Some(kio::clock::now());
			state.close();
		}
	}

	/// Resolve with the instant admission closed after every active connection left.
	#[kio::wrapper]
	pub fn poll_close(&self, waiter: &kio::Waiter) -> std::task::Poll<kio::clock::Instant> {
		self.drain();
		std::task::ready!(self.state.poll_closed(waiter));
		std::task::Poll::Ready(self.state.read().closed.expect("admission closed"))
	}
}

/// Keeps an admitted connection in the server's active set.
#[derive(Debug)]
#[must_use]
pub struct Admitted {
	// A connection observes its source without keeping it open.
	state: std::sync::Weak<kio::Producer<AdmissionState>>,
}

impl Drop for Admitted {
	fn drop(&mut self) {
		let Some(source) = self.state.upgrade() else { return };
		let Ok(mut state) = source.write() else { return };
		state.active -= 1;
		if state.draining && state.active == 0 {
			state.closed = Some(kio::clock::now());
			state.close();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[kio::test]
	async fn admission_closes_at_its_last_drop() {
		use futures::FutureExt;
		use std::time::Duration;

		let admission = Admission::default();
		let first = admission.enter().unwrap();
		admission.drain();
		let last = admission.enter().expect("admission stays open while active");
		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(first);
		assert!(admission.close().now_or_never().is_none());
		kio::clock::sleep(Duration::from_secs(1)).await;
		let ended = kio::clock::now();
		drop(last);
		assert!(admission.enter().is_none(), "last drop did not close admission");
		kio::clock::sleep(Duration::from_secs(100)).await;
		assert_eq!(admission.close().await, ended, "the observer changed the close time");

		let admission = Admission::default();
		let active = admission.enter().unwrap();
		let source = admission.state.uncounted();
		drop(admission);
		assert!(source.is_closed(), "an active connection kept its source open");
		drop(active);
	}
}
