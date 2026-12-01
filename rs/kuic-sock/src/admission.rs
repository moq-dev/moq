//! Holding a server open until the connections it admitted have left.
//!
//! One lock holds the whole lifecycle: whether new connections are admitted (open, paused,
//! draining, closed), the active pause, the terminal shutdown window, and how many admitted
//! connections are still active. A pause is reversible: [`Admission::resume`] reopens it.
//! A drain is not: once every admitted connection leaves, admission closes for good.

use std::task::{Poll, ready};
use std::time::Duration;

use kio::clock::Instant;

/// Tracks admitted connections until their handshake or session ends.
///
/// Clones share one state. A handle from [`exempt_from_pause`](Self::exempt_from_pause) also
/// admits while paused, for a listener that must stay reachable then, such as an embedder's
/// own internal peers.
#[derive(Clone, Debug, Default)]
pub struct Admission {
	state: std::sync::Arc<kio::Producer<AdmissionState>>,
	exempt: bool,
}

/// A reversible pause in admission, from [`Admission::pause`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pause {
	/// Distinguishes one pause from the next, so a deadline outlives only its own pause.
	pub generation: u64,
	/// When the pause began.
	pub started: Instant,
	/// When what the pause left pending is cut, if ever.
	pub deadline: Option<Instant>,
}

/// The terminal shutdown window, from [`Admission::start`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Window {
	/// When shutdown began.
	pub started: Instant,
	/// When whatever is still open is cut.
	pub deadline: Instant,
}

impl Window {
	/// A window from `started` until `deadline`.
	pub fn new(started: Instant, deadline: Instant) -> Self {
		Self { started, deadline }
	}
}

#[derive(Clone, Copy, Debug, Default)]
enum Gate {
	#[default]
	Open,
	Paused(Pause),
	/// Closes once the active connections leave. `admitting` keeps letting late arrivals in
	/// meanwhile; a drain begun while paused keeps refusing them, and keeps its pause.
	Draining {
		admitting: bool,
		pause: Option<Pause>,
	},
	Closed {
		closed: Instant,
		pause: Option<Pause>,
	},
}

#[derive(Debug, Default)]
struct AdmissionState {
	gate: Gate,
	shutdown: Option<Window>,
	next_generation: u64,
	/// Admitted connections that a pause refuses, and so a pause waits on.
	public_active: usize,
	/// Admitted connections from an exempt handle.
	exempt_active: usize,
}

impl AdmissionState {
	fn active(&self) -> usize {
		self.public_active + self.exempt_active
	}

	/// The active pause, if any: while paused, and through an admission-only drain begun while
	/// paused, until [`Admission::resume`] or terminal shutdown clears it.
	fn pause(&self) -> Option<Pause> {
		if self.shutdown.is_some() {
			return None;
		}
		match self.gate {
			Gate::Paused(pause) => Some(pause),
			Gate::Draining { pause, .. } | Gate::Closed { pause, .. } => pause,
			Gate::Open => None,
		}
	}

	/// Close a draining gate with nobody left in it.
	fn settle(&mut self) {
		if let Gate::Draining { pause, .. } = self.gate
			&& self.active() == 0
		{
			self.gate = Gate::Closed {
				closed: kio::clock::now(),
				pause,
			};
		}
	}
}

impl Admission {
	/// Hold the server active until the returned guard is dropped, or `None` when refused: once
	/// closed, while a drain begun during a pause runs, and while paused unless this handle is
	/// [exempt](Self::exempt_from_pause).
	pub fn enter(&self) -> Option<Admitted> {
		let mut state = self.state.write().ok()?;
		let admit = match state.gate {
			Gate::Open | Gate::Draining { admitting: true, .. } => true,
			Gate::Paused(_) => self.exempt,
			Gate::Draining { admitting: false, .. } | Gate::Closed { .. } => false,
		};
		if !admit {
			return None;
		}
		match self.exempt {
			true => state.exempt_active += 1,
			false => state.public_active += 1,
		}
		Some(Admitted {
			state: std::sync::Arc::downgrade(&self.state),
			exempt: self.exempt,
		})
	}

	/// A handle on the same state whose connections are admitted while paused and never counted
	/// in what a pause waits on. A drain or terminal shutdown still applies to them.
	pub fn exempt_from_pause(&self) -> Admission {
		Self {
			state: self.state.clone(),
			exempt: true,
		}
	}

	/// Refuse new admissions, other than [exempt](Self::exempt_from_pause) ones, until
	/// [`resume`](Self::resume), and cut what the pause leaves pending at `timeout` from now.
	///
	/// True while paused, keeping the first pause if already paused. False, changing nothing,
	/// once draining, closed, or shut down.
	pub fn pause(&self, timeout: Option<Duration>) -> bool {
		let Ok(mut state) = self.state.write() else {
			return false;
		};
		if state.shutdown.is_some() {
			return false;
		}
		match state.gate {
			Gate::Open => {
				let started = kio::clock::now();
				let generation = state.next_generation;
				state.next_generation += 1;
				state.gate = Gate::Paused(Pause {
					generation,
					started,
					deadline: timeout.and_then(|timeout| started.checked_add(timeout)),
				});
				true
			}
			Gate::Paused(_) => true,
			Gate::Draining { .. } | Gate::Closed { .. } => false,
		}
	}

	/// Reopen a paused admission. True once open; false, changing nothing, once draining,
	/// closed, or shut down.
	pub fn resume(&self) -> bool {
		let Ok(mut state) = self.state.write() else {
			return false;
		};
		if state.shutdown.is_some() {
			return false;
		}
		match state.gate {
			Gate::Paused(_) => {
				state.gate = Gate::Open;
				true
			}
			Gate::Open => true,
			Gate::Draining { .. } | Gate::Closed { .. } => false,
		}
	}

	/// Refuse new admissions as soon as every active connection has left. A drain begun while
	/// paused keeps refusing them now, and keeps the pause until [`resume`](Self::resume).
	pub fn drain(&self) {
		let Ok(mut state) = self.state.write() else { return };
		match state.gate {
			Gate::Open => {
				state.gate = Gate::Draining {
					admitting: true,
					pause: None,
				}
			}
			Gate::Paused(pause) => {
				state.gate = Gate::Draining {
					admitting: false,
					pause: Some(pause),
				}
			}
			Gate::Draining { .. } | Gate::Closed { .. } => return,
		}
		state.settle();
	}

	/// Begin terminal shutdown over `window`, draining admission as [`drain`](Self::drain) does
	/// and clearing any pause. A shutdown begun while paused keeps refusing late arrivals.
	///
	/// False, changing nothing, if shutdown already began.
	pub fn start(&self, window: Window) -> bool {
		let Ok(mut state) = self.state.write() else {
			return false;
		};
		if state.shutdown.is_some() {
			return false;
		}
		state.shutdown = Some(window);
		state.gate = match state.gate {
			Gate::Open => Gate::Draining {
				admitting: true,
				pause: None,
			},
			Gate::Paused(_) => Gate::Draining {
				admitting: false,
				pause: None,
			},
			Gate::Draining { admitting, .. } => Gate::Draining { admitting, pause: None },
			Gate::Closed { closed, .. } => Gate::Closed { closed, pause: None },
		};
		state.settle();
		true
	}

	/// The terminal shutdown window, once [`start`](Self::start) began it.
	pub fn shutdown(&self) -> Option<Window> {
		self.state.read().shutdown
	}

	/// The active pause: from [`pause`](Self::pause) until [`resume`](Self::resume) or
	/// terminal shutdown, including through a drain begun while paused.
	pub fn paused(&self) -> Option<Pause> {
		self.state.read().pause()
	}

	/// Resolve with the shutdown window once [`start`](Self::start) begins it.
	#[kio::wrapper]
	pub fn poll_started(&self, waiter: &kio::Waiter) -> Poll<Window> {
		Poll::Ready(open(ready!(self.state.poll_ref(
			waiter,
			|state| match state.shutdown {
				Some(window) => Poll::Ready(window),
				None => Poll::Pending,
			}
		))))
	}

	/// Resolve with the active pause once it differs from `last`.
	#[kio::wrapper]
	pub fn poll_pause_changed(&self, waiter: &kio::Waiter, last: Option<Pause>) -> Poll<Option<Pause>> {
		Poll::Ready(open(ready!(self.state.poll_ref(waiter, |state| match state.pause() {
			pause if pause != last => Poll::Ready(pause),
			_ => Poll::Pending,
		}))))
	}

	/// Resolve once no admitted connection a pause waits on is active: every exempt one aside.
	#[kio::wrapper]
	pub fn poll_paused_idle(&self, waiter: &kio::Waiter) -> Poll<()> {
		Poll::Ready(open(ready!(self.state.poll_ref(
			waiter,
			|state| match state.public_active {
				0 => Poll::Ready(()),
				_ => Poll::Pending,
			}
		))))
	}

	/// Resolve with the instant admission closed after every active connection left.
	#[kio::wrapper]
	pub fn poll_close(&self, waiter: &kio::Waiter) -> Poll<Instant> {
		self.drain();
		Poll::Ready(open(ready!(self.state.poll_ref(waiter, |state| match state.gate {
			Gate::Closed { closed, .. } => Poll::Ready(closed),
			_ => Poll::Pending,
		}))))
	}
}

/// What a poll of the state returned. The state never closes: nothing calls close, and the
/// handle polling it holds the last producer open.
fn open<T, E>(polled: Result<T, E>) -> T {
	match polled {
		Ok(value) => value,
		Err(_) => unreachable!("the admission state closed while a handle held it"),
	}
}

/// Keeps an admitted connection in the server's active set.
#[derive(Debug)]
#[must_use]
pub struct Admitted {
	// A connection observes its source without keeping it open.
	state: std::sync::Weak<kio::Producer<AdmissionState>>,
	exempt: bool,
}

impl Drop for Admitted {
	fn drop(&mut self) {
		let Some(source) = self.state.upgrade() else { return };
		let Ok(mut state) = source.write() else { return };
		match self.exempt {
			true => state.exempt_active -= 1,
			false => state.public_active -= 1,
		}
		state.settle();
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures::FutureExt;

	#[kio::test]
	async fn admission_closes_at_its_last_drop() {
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
		let source = admission.state.passive();
		drop(admission);
		assert!(source.is_closed(), "an active connection kept its source open");
		drop(active);
	}

	/// A pause refuses public arrivals but not exempt ones, waits only on public connections,
	/// and a resume reopens it.
	#[kio::test]
	async fn a_pause_refuses_public_arrivals_until_resumed() {
		let admission = Admission::default();
		let exempt = admission.exempt_from_pause();
		let public = admission.enter().unwrap();
		let peer = exempt.enter().unwrap();

		assert!(admission.pause(Some(Duration::from_secs(5))));
		let pause = admission.paused().expect("paused");
		assert_eq!(pause.deadline, pause.started.checked_add(Duration::from_secs(5)));
		assert!(
			admission.enter().is_none(),
			"a public arrival was admitted while paused"
		);
		let late_peer = exempt.enter().expect("an exempt arrival was refused while paused");
		assert!(admission.pause(None), "a second pause failed");
		assert_eq!(admission.paused(), Some(pause), "a second pause replaced the first");

		assert!(admission.paused_idle().now_or_never().is_none());
		drop(public);
		admission
			.paused_idle()
			.now_or_never()
			.expect("exempt peers held the pause");

		assert!(exempt.resume(), "an exempt handle could not resume");
		assert_eq!(admission.paused(), None);
		let _public = admission.enter().expect("resumed admission refused an arrival");
		assert!(admission.pause(None));
		assert_ne!(
			admission.paused().unwrap().generation,
			pause.generation,
			"a new pause reused the generation"
		);
		drop((peer, late_peer));
	}

	/// An admission-only drain begun while paused keeps the pause, refuses arrivals, and closes
	/// once the active connections leave, without starting shutdown.
	#[kio::test]
	async fn a_drain_while_paused_keeps_the_pause() {
		let admission = Admission::default();
		let active = admission.enter().unwrap();
		assert!(admission.pause(Some(Duration::from_secs(1))));
		let pause = admission.paused();
		let close = admission.close();
		futures::pin_mut!(close);
		assert!(close.as_mut().now_or_never().is_none());
		assert_eq!(admission.paused(), pause, "the drain cleared the pause");
		assert!(
			admission.exempt_from_pause().enter().is_none(),
			"a drain while paused admitted a peer"
		);
		assert!(
			!admission.pause(None) && !admission.resume(),
			"a drained admission changed its pause"
		);
		drop(active);
		close.await;
		assert_eq!(admission.paused(), pause, "closing cleared the pause");
		assert_eq!(admission.shutdown(), None, "an admission-only close started shutdown");
		assert!(admission.started().now_or_never().is_none());
	}

	/// Terminal shutdown supersedes a pause and keeps refusing, while from open it still admits
	/// late arrivals until empty; after it, neither pause nor resume changes anything.
	#[kio::test]
	async fn shutdown_supersedes_a_pause() {
		let window = |admission: &Admission| {
			let now = kio::clock::now();
			admission.start(Window::new(now, now.saturating_add(Duration::from_secs(1))))
		};

		let admission = Admission::default();
		let active = admission.enter().unwrap();
		assert!(window(&admission));
		assert!(!window(&admission), "a second start replaced the window");
		let _late = admission.enter().expect("shutdown from open refused a late arrival");
		assert!(!admission.pause(None) && !admission.resume());
		drop(active);

		let admission = Admission::default();
		let peer = admission.exempt_from_pause().enter().unwrap();
		assert!(admission.pause(None));
		assert!(window(&admission));
		assert_eq!(admission.paused(), None, "shutdown kept the pause");
		assert!(
			admission.exempt_from_pause().enter().is_none(),
			"shutdown from a pause admitted a peer"
		);
		assert!(!admission.resume(), "resume succeeded after shutdown");
		assert!(
			admission.close().now_or_never().is_none(),
			"an exempt peer did not hold shutdown"
		);
		drop(peer);
		admission
			.close()
			.now_or_never()
			.expect("the last peer did not close admission");
	}

	/// Shutdown still installs its window after an admission-only close, and wakes its waiters.
	#[kio::test]
	async fn shutdown_starts_after_an_admission_only_close() {
		let admission = Admission::default();
		admission.close().await;
		assert!(admission.started().now_or_never().is_none());
		let now = kio::clock::now();
		let window = Window::new(now, now);
		assert!(admission.start(window));
		assert_eq!(admission.started().await, window);
	}
}
