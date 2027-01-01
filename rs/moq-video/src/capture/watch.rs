//! Following a list as it changes: [`Watch`], and the [`Publisher`] a backend
//! feeds it through.

#![cfg_attr(
	target_os = "ios",
	expect(dead_code, reason = "iOS has no desktop or camera-listing backend")
)]

use std::task::Poll;
use std::time::Duration;

#[cfg(any(paced_watch, test))]
use kio::clock::Instant;

use super::{Camera, Desktop};
use crate::Error;

/// How a [`Watch::desktop`] learns that windows changed on macOS. Windows and
/// X11 report every change as an event, so they ignore it.
///
/// Either way, listing windows on macOS needs the Screen Recording permission,
/// as any capture there does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WindowEvents {
	/// Lists again every [`RELIST`] while the watch is held, and wakes it only
	/// on a difference. Needs no permission beyond Screen Recording, but costs
	/// one listing per second, and a change shows up to a second late.
	#[default]
	Relist,
	/// Observes each app's windows through the Accessibility API, so a change
	/// shows at once and nothing runs while nothing changes. Opening the watch
	/// fails with [`Error::Unsupported`] naming the permission unless this
	/// process has been granted Accessibility in System Settings.
	Accessibility,
}

/// How often [`WindowEvents::Relist`] lists again on macOS.
pub const RELIST: Duration = Duration::from_secs(1);

/// The least time between two lists a [`Watch`] hands out, so one drag of a
/// window, which reports a move per frame, wakes the caller a few times a
/// second rather than every frame.
#[cfg(any(paced_watch, test))]
pub(super) const PACE: Duration = Duration::from_millis(100);

/// Follows a list that changes: the cameras ([`Watch::cameras`]) or what is on
/// screen ([`Watch::desktop`]).
///
/// [`next`](Self::next) returns the whole current list, at once the first time
/// and then each time it differs, so a caller redraws from what it gets rather
/// than applying changes. An item keeps its id across a change for as long as
/// it is listed. The watch learns of changes from the system rather than by
/// listing on a timer, except where [`WindowEvents::Relist`] says otherwise,
/// and stops when dropped.
pub struct Watch<T> {
	latest: kio::Consumer<Latest<T>>,
	/// The version [`next`](Self::next) last returned.
	seen: Option<u64>,
	_backend: Box<dyn std::any::Any + Send>,
}

impl<T> std::fmt::Debug for Watch<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Watch")
			.field("seen", &self.seen)
			.finish_non_exhaustive()
	}
}

impl Watch<Vec<Camera>> {
	/// Follow the cameras as they are plugged in and out.
	///
	/// macOS hears of changes from AVFoundation, Windows from device interface
	/// notifications, and Linux from `/dev` (and, with the `pipewire` feature,
	/// from the PipeWire registry). Listing opens no camera.
	pub async fn cameras() -> Result<Self, Error> {
		super::watch_cameras().await
	}
}

impl Watch<Desktop> {
	/// Follow what is on screen: displays connected or rearranged, windows
	/// opened, closed, retitled, moved, resized, minimized, or restored, and the
	/// apps that own them.
	///
	/// `events` picks how macOS learns of window changes. On a Wayland session
	/// the system picker owns windows and displays ([`Source::Portal`](super::Source)),
	/// so this fails with [`Error::Unsupported`], even with XWayland running.
	pub async fn desktop(events: WindowEvents) -> Result<Self, Error> {
		super::watch_desktop(events).await
	}
}

impl<T: Clone> Watch<T> {
	/// Build a watch reading what `publisher` publishes, kept running by `backend`.
	pub(super) fn new(publisher: &Publisher<T>, backend: Box<dyn std::any::Any + Send>) -> Self {
		Self {
			latest: publisher.producer.consume(),
			seen: None,
			_backend: backend,
		}
	}

	/// Wait for the backend's first list, so a backend that fails while
	/// starting fails the open rather than the first [`next`](Self::next).
	// The macOS desktop watch alone hands itself out without waiting.
	#[cfg(any(apple_camera, linux_camera, linux_screen, windows_camera, windows_screen, test))]
	pub(super) async fn started(self) -> Result<Self, Error> {
		kio::wait(|waiter| {
			let polled = self.latest.poll(waiter, |latest| match &**latest {
				Latest::Starting => Poll::Pending,
				Latest::Listed { .. } => Poll::Ready(Ok(())),
				Latest::Failed(error) => Poll::Ready(Err(error.clone())),
			});
			polled.map(|started| {
				started.unwrap_or_else(|_| {
					Err(Error::codec(anyhow::anyhow!(
						"capture watch ended before its first list"
					)))
				})
			})
		})
		.await?;
		Ok(self)
	}

	/// The current list, at once on the first call, then each time it differs
	/// from what this returned last.
	///
	/// An error is final: the system stopped reporting changes (for example the
	/// X server went away), so open a new watch to keep following.
	pub async fn next(&mut self) -> Result<T, Error> {
		kio::wait(|waiter| self.poll_next(waiter)).await
	}

	/// [`next`](Self::next), polled.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<T, Error>> {
		let seen = self.seen;
		let ready = self.latest.poll(waiter, |latest| match &**latest {
			Latest::Listed { version, value } if seen != Some(*version) => Poll::Ready(Ok((*version, value.clone()))),
			Latest::Starting | Latest::Listed { .. } => Poll::Pending,
			Latest::Failed(error) => Poll::Ready(Err(error.clone())),
		});
		match ready {
			Poll::Pending => Poll::Pending,
			Poll::Ready(Ok(Ok((version, value)))) => {
				self.seen = Some(version);
				Poll::Ready(Ok(value))
			}
			Poll::Ready(Ok(Err(error))) => Poll::Ready(Err(error)),
			// The backend stops only by failing, which the arm above returns,
			// so a close without an error is a bug in it; say so rather than hang.
			Poll::Ready(Err(_)) => Poll::Ready(Err(Error::codec(anyhow::anyhow!(
				"capture watch ended without an error"
			)))),
		}
	}
}

/// What a [`Watch`] reads.
enum Latest<T> {
	/// Before the first list.
	Starting,
	/// The current list, and its version, bumped each time it changes.
	Listed { version: u64, value: T },
	/// The backend failed; final.
	Failed(Error),
}

/// The backend's side of a [`Watch`]: publishes each list, waking the watch
/// only when it differs from the last.
pub(super) struct Publisher<T> {
	producer: kio::Producer<Latest<T>>,
}

impl<T: PartialEq> Publisher<T> {
	pub fn new() -> Self {
		Self {
			producer: kio::Producer::new(Latest::Starting),
		}
	}

	/// Publish the current list, returning whether it differed from the last.
	pub fn publish(&self, value: T) -> bool {
		let Ok(mut latest) = self.producer.write() else {
			return false;
		};
		// Read before writing: borrowing the guard mutably marks the list
		// changed, which would wake every reader for an identical list.
		let version = match &*latest {
			Latest::Starting => 1,
			Latest::Listed {
				version,
				value: current,
			} if *current != value => version + 1,
			Latest::Listed { .. } | Latest::Failed(_) => return false,
		};
		*latest = Latest::Listed { version, value };
		true
	}

	/// End the watch with `error`. The first failure is the one reported.
	pub fn fail(&self, error: Error) {
		let Ok(mut latest) = self.producer.write() else {
			return;
		};
		if !matches!(*latest, Latest::Failed(_)) {
			*latest = Latest::Failed(error);
		}
	}
}

/// Paces a backend's listings: a change lists at once unless the last list
/// was under [`PACE`] ago, in which case it waits out the rest, so changes
/// that arrive together share one list.
#[cfg(any(paced_watch, test))]
#[derive(Debug, Default)]
pub(super) struct Pace {
	/// When the last list ran.
	last: Option<Instant>,
	/// Whether a change arrived since then.
	dirty: bool,
}

#[cfg(any(paced_watch, test))]
impl Pace {
	/// Note that something changed.
	pub fn changed(&mut self) {
		self.dirty = true;
	}

	/// When to list next, or `None` while nothing changed.
	pub fn deadline(&self) -> Option<Instant> {
		self.dirty
			.then(|| self.last.map_or(Instant::ZERO, |last| last.saturating_add(PACE)))
	}

	/// Whether to list at `now`, marking the list as run if so.
	pub fn due(&mut self, now: Instant) -> bool {
		if !self.deadline().is_some_and(|deadline| now >= deadline) {
			return false;
		}
		self.dirty = false;
		self.last = Some(now);
		true
	}

	/// How long a blocking wait may last before the next list is due: `None`
	/// to wait for an event, zero when one is due now.
	pub fn timeout(&self, now: Instant) -> Option<Duration> {
		self.deadline().map(|deadline| deadline.saturating_duration_since(now))
	}
}

/// When to list again without a change: to retry what the last list left
/// unsettled, and to confirm a list taken before its observers were installed.
/// The two are kept apart so neither displaces the other.
#[cfg(any(macos_screen, test))]
#[derive(Debug, Default)]
pub(super) struct Recheck {
	retry: Option<Instant>,
	confirm: Option<Instant>,
}

#[cfg(any(macos_screen, test))]
impl Recheck {
	/// Whether to list again at `now`, forgetting what came due.
	pub fn due(&mut self, now: Instant) -> bool {
		let retry = self.retry.take_if(|at| now >= *at).is_some();
		let confirm = self.confirm.take_if(|at| now >= *at).is_some();
		retry || confirm
	}

	/// Whether a retry is already on its way.
	pub fn retrying(&self) -> bool {
		self.retry.is_some()
	}

	/// List again [`RELIST`] after `now`, or at the retry already on its way.
	pub fn retry(&mut self, now: Instant) {
		self.retry.get_or_insert(now.saturating_add(RELIST));
	}

	/// List again [`PACE`] after `now`.
	pub fn confirm(&mut self, now: Instant) {
		self.confirm = Some(now.saturating_add(PACE));
	}

	/// How long a blocking wait may last before either is due.
	pub fn timeout(&self, now: Instant) -> Option<Duration> {
		[self.retry, self.confirm]
			.into_iter()
			.flatten()
			.min()
			.map(|at| at.saturating_duration_since(now))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn watch(publisher: &Publisher<Vec<u32>>) -> Watch<Vec<u32>> {
		Watch::new(publisher, Box::new(()))
	}

	fn now(watch: &mut Watch<Vec<u32>>) -> Poll<Result<Vec<u32>, Error>> {
		watch.poll_next(&kio::Waiter::noop())
	}

	#[test]
	fn the_first_list_returns_at_once_and_later_ones_only_when_they_differ() {
		let publisher = Publisher::new();
		let mut watch = watch(&publisher);
		assert!(now(&mut watch).is_pending(), "nothing listed yet");
		assert!(publisher.publish(vec![1, 2]));
		assert!(matches!(now(&mut watch), Poll::Ready(Ok(list)) if list == [1, 2]));
		// A parked reader stays parked through an identical list.
		struct Count(std::sync::atomic::AtomicUsize);
		impl std::task::Wake for Count {
			fn wake(self: std::sync::Arc<Self>) {
				self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			}
		}
		let woken = std::sync::Arc::new(Count(Default::default()));
		let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));
		assert!(watch.poll_next(&waiter).is_pending());
		assert!(!publisher.publish(vec![1, 2]), "the same list wakes nobody");
		assert_eq!(woken.0.load(std::sync::atomic::Ordering::Relaxed), 0);
		assert!(now(&mut watch).is_pending());
		assert!(publisher.publish(vec![2]));
		assert!(publisher.publish(vec![3]));
		// Two changes before a read hand back only the newest.
		assert!(matches!(now(&mut watch), Poll::Ready(Ok(list)) if list == [3]));
		assert!(now(&mut watch).is_pending());
	}

	#[test]
	fn a_second_watch_starts_from_the_current_list() {
		let publisher = Publisher::new();
		let mut first = watch(&publisher);
		publisher.publish(vec![1]);
		assert!(now(&mut first).is_ready());
		let mut second = watch(&publisher);
		assert!(matches!(now(&mut second), Poll::Ready(Ok(list)) if list == [1]));
	}

	#[test]
	fn a_failure_is_final_and_wins_over_a_pending_list() {
		let publisher = Publisher::new();
		let mut watch = watch(&publisher);
		publisher.publish(vec![1]);
		publisher.fail(Error::SourceUnavailable("first".into()));
		publisher.fail(Error::SourceUnavailable("second".into()));
		assert!(!publisher.publish(vec![2]));
		for _ in 0..2 {
			assert!(
				matches!(now(&mut watch), Poll::Ready(Err(Error::SourceUnavailable(message))) if message == "first")
			);
		}
	}

	#[tokio::test]
	async fn started_waits_for_the_first_list_and_reports_a_failed_start() {
		let publisher = Publisher::new();
		publisher.publish(vec![1]);
		let mut started = watch(&publisher).started().await.expect("started");
		assert!(
			matches!(now(&mut started), Poll::Ready(Ok(list)) if list == [1]),
			"the first list is still unread"
		);

		let failed = Publisher::<Vec<u32>>::new();
		failed.fail(Error::Unsupported("no hooks".into()));
		assert!(matches!(watch(&failed).started().await, Err(Error::Unsupported(_))));

		let dropped = Publisher::<Vec<u32>>::new();
		let pending = watch(&dropped);
		drop(dropped);
		assert!(pending.started().await.is_err());
	}

	#[test]
	fn a_backend_that_stops_without_failing_ends_the_watch() {
		let publisher = Publisher::new();
		let mut watch = watch(&publisher);
		publisher.publish(vec![1]);
		assert!(now(&mut watch).is_ready());
		drop(publisher);
		assert!(matches!(now(&mut watch), Poll::Ready(Err(_))));
	}

	#[test]
	fn a_confirmation_neither_displaces_nor_delays_a_retry() {
		let start = Instant::now();
		let mut recheck = Recheck::default();
		assert!(!recheck.due(start));
		assert_eq!(recheck.timeout(start), None);

		recheck.retry(start);
		recheck.confirm(start);
		assert_eq!(recheck.timeout(start), Some(PACE));
		let confirmed = start.saturating_add(PACE);
		assert!(recheck.due(confirmed), "the confirmation lists");
		assert!(recheck.retrying(), "and leaves the retry waiting");
		// The confirming list is still unsettled, which the waiting retry covers.
		recheck.retry(confirmed);
		assert_eq!(recheck.timeout(confirmed), Some(RELIST - PACE));

		let retried = start.saturating_add(RELIST);
		assert!(recheck.due(retried), "the retry lists");
		assert!(!recheck.retrying());
		assert!(!recheck.due(retried), "once");
		assert_eq!(recheck.timeout(retried), None);
	}

	#[test]
	fn pace_lists_a_lone_change_at_once_and_coalesces_a_burst() {
		let start = Instant::now();
		let mut pace = Pace::default();
		assert_eq!(pace.deadline(), None);
		assert!(!pace.due(start));
		pace.changed();
		assert!(pace.due(start), "a lone change lists at once");
		assert_eq!(pace.timeout(start), None);
		// A drag reports a move every few milliseconds.
		for step in 1..=24 {
			let at = start.saturating_add(Duration::from_millis(4 * step));
			pace.changed();
			assert!(!pace.due(at), "{step}");
			assert_eq!(pace.timeout(at), Some(PACE - Duration::from_millis(4 * step)));
		}
		let next = start.saturating_add(PACE);
		assert!(pace.due(next), "the burst lists once its pace is up");
		assert!(!pace.due(next.saturating_add(PACE)), "and nothing changed since");
		// A change long after lists at once again.
		let later = next.saturating_add(Duration::from_secs(5));
		pace.changed();
		assert_eq!(pace.timeout(later), Some(Duration::ZERO));
		assert!(pace.due(later));
	}
}
