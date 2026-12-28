//! When an export applies each catalog snapshot: on arrival, or as its media reaches it.

use std::collections::VecDeque;
use std::task::Poll;
use std::time::Duration;

use hang::Catalog;
use moq_net::Timestamp;

use super::Stream;

#[cfg(test)]
mod test;

/// A catalog stream feeding an export, which applies each update when it is due.
///
/// An export with a max delay is live: it applies every snapshot on arrival. One without reads
/// recorded media from the start, so it holds each snapshot until its tracks reach the snapshot's
/// timestamp, and no track reads past the next one ([`Self::cutoff`]) before it applies.
pub(crate) struct Schedule<S, U> {
	feed: Feed<S>,
	/// The updates read and not applied, oldest first: at most one, except in [`Self::poll_scan`].
	queue: VecDeque<Update<U>>,
	last: Last,
}

/// Where the catalog subscription stands.
enum Feed<S> {
	Live(S),
	/// The publisher ended the catalog.
	Ended,
	/// [`Schedule::stop`] dropped it.
	Stopped,
}

/// The snapshot last read off the stream.
enum Last {
	/// None yet.
	None,
	/// Its timestamp, and the instant it belongs to: `None` for the first one's.
	Read(Timestamp, Option<Duration>),
}

/// A catalog snapshot, as the export keeps it.
pub(crate) struct Update<U> {
	pub(crate) value: U,
	/// When it takes effect, or `None` when it applies on arrival.
	pub(crate) at: Option<Duration>,
	/// When the renditions it adds begin, or `None` to read them whole.
	///
	/// A publisher changing several renditions at once stamps each a tick after the last to keep the
	/// timestamps ascending, so this is the first of such a run.
	pub(crate) since: Option<Duration>,
}

impl<S: Stream, U> Schedule<S, U> {
	pub(crate) fn new(stream: S) -> Self {
		Self {
			feed: Feed::Live(stream),
			queue: VecDeque::new(),
			last: Last::None,
		}
	}

	/// Read the next snapshot off the stream, noting its end.
	fn poll_read(
		&mut self,
		timed: bool,
		waiter: &kio::Waiter,
		mut convert: impl FnMut(Catalog) -> U,
	) -> Poll<crate::Result<Option<Update<U>>>> {
		let Feed::Live(stream) = &mut self.feed else {
			return Poll::Ready(Ok(None));
		};
		let Some(snapshot) = std::task::ready!(stream.poll_next(waiter))? else {
			self.feed = Feed::Ended;
			return Poll::Ready(Ok(None));
		};
		let stamp = snapshot.at;
		let time = crate::container::time(stamp).filter(|_| timed);
		let (at, since) = match self.last {
			// Nothing plays yet, so the first snapshot applies at once and leaves nothing out.
			Last::None => (None, None),
			Last::Read(last, since) => {
				let follows = stamp.scale() == last.scale() && stamp.value() == last.value().saturating_add(1);
				(time, if follows { since } else { time })
			}
		};
		self.last = Last::Read(stamp, since);
		let value = convert(snapshot.value.without_ext());
		Poll::Ready(Ok(Some(Update { value, at, since })))
	}

	/// The next update to apply on arrival, or `None` once every one is applied and the stream ended.
	///
	/// When `timed`, pending while an update waits for its media to reach [`Self::cutoff`], which
	/// [`Self::take`] then hands out.
	pub(crate) fn poll_arrived(
		&mut self,
		timed: bool,
		waiter: &kio::Waiter,
		convert: impl FnMut(Catalog) -> U,
	) -> Poll<crate::Result<Option<Update<U>>>> {
		if self.queue.is_empty() {
			match std::task::ready!(self.poll_read(timed, waiter, convert))? {
				Some(update) => self.queue.push_back(update),
				None => return Poll::Ready(Ok(None)),
			}
		}
		match self.queue.front() {
			Some(Update { at: Some(_), .. }) => Poll::Pending,
			_ => Poll::Ready(Ok(self.queue.pop_front())),
		}
	}

	/// Read every update published so far, up to `limit` of them, before the first applies.
	///
	/// `merge` folds an update into the one before it when nothing but metadata changed, returning it
	/// otherwise.
	pub(crate) fn poll_scan(
		&mut self,
		limit: usize,
		waiter: &kio::Waiter,
		mut convert: impl FnMut(Catalog) -> U,
		merge: impl Fn(&mut U, U) -> Option<U>,
	) -> Poll<crate::Result<()>> {
		while self.queue.len() < limit {
			match self.poll_read(true, waiter, &mut convert)? {
				Poll::Ready(Some(update)) => {
					let Update { value, at, since } = update;
					let value = match self.queue.back_mut() {
						Some(previous) => merge(&mut previous.value, value),
						None => Some(value),
					};
					if let Some(value) = value {
						self.queue.push_back(Update { value, at, since });
					}
				}
				Poll::Ready(None) => break,
				Poll::Pending => {
					let Feed::Live(stream) = &mut self.feed else { break };
					return stream.poll_caught_up(waiter).map(Ok);
				}
			}
		}
		Poll::Ready(Ok(()))
	}

	/// The updates read and not applied, oldest first.
	pub(crate) fn queued(&self) -> impl Iterator<Item = &Update<U>> {
		self.queue.iter()
	}

	/// The next update, held until its media reaches [`Self::cutoff`].
	pub(crate) fn held(&self) -> Option<&Update<U>> {
		self.queue.front().filter(|update| update.at.is_some())
	}

	/// When the update held takes effect: nothing reads past it until it applies.
	pub(crate) fn cutoff(&self) -> Option<Duration> {
		self.held()?.at
	}

	/// Apply the update held, now that its media reached it.
	pub(crate) fn take(&mut self) -> Option<Update<U>> {
		self.queue.pop_front()
	}

	/// The updates read and not applied, oldest first.
	pub(crate) fn queued_mut(&mut self) -> impl Iterator<Item = &mut Update<U>> {
		self.queue.iter_mut()
	}

	/// Whether an update may still apply.
	pub(crate) fn live(&self) -> bool {
		matches!(self.feed, Feed::Live(_)) || !self.queue.is_empty()
	}

	/// Whether every update published so far was applied.
	pub(crate) fn caught_up(&mut self, waiter: &kio::Waiter) -> bool {
		self.queue.is_empty()
			&& match &mut self.feed {
				Feed::Live(stream) => stream.poll_caught_up(waiter).is_ready(),
				Feed::Ended | Feed::Stopped => true,
			}
	}

	/// Drop the subscription and every update held.
	pub(crate) fn stop(&mut self) {
		self.feed = Feed::Stopped;
		self.queue.clear();
	}

	pub(crate) fn stopped(&self) -> bool {
		matches!(self.feed, Feed::Stopped)
	}
}
