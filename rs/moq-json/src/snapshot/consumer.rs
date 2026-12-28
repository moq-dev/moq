//! Consuming a JSON value from a track: a [`Decoder`] plus the track it reads from.

use std::task::Poll;
use std::time::Duration;

use moq_net::track::{Start, Subscription};
use serde::de::DeserializeOwned;

use super::Decoder;
use crate::Result;
use crate::track::Rejoining;

/// Track-owning options for a [`Consumer`].
///
/// Build from [`Default`] and override fields (the struct is `#[non_exhaustive]`, so new options
/// stay additive).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
	/// Maximum bytes in a frame or the compact JSON of the reconstructed value.
	///
	/// Defaults to 32 MiB, the most a producer puts in a group. `None` leaves only the transport's own
	/// frame limit, so a group of deltas can grow the value without bound. A [`Consumer`] skips a
	/// group that exceeds it, like any frame that fails to decode, logging a warning.
	pub max_size: Option<usize>,

	/// What the consumer asks of the track, each time it subscribes.
	///
	/// Defaults to [`Start::LATEST`](moq_net::track::Start::LATEST), which skips a snapshot the
	/// moment a newer one arrives.
	pub subscription: moq_net::track::Subscription,

	/// The reader's playout delay behind the live edge, which replaces the `max` of every
	/// `Start::Live` join in [`Self::subscription`]. `None`, the
	/// default, leaves each its own.
	///
	/// A reader that holds each snapshot until media reaches its timestamp sets its delay, so a
	/// superseded snapshot it may still need stays deliverable that long and
	/// [`Consumer::poll_next`] yields it.
	pub delay: Option<Duration>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			max_size: Some(crate::MAX_GROUP_BYTES as usize),
			subscription: Subscription::default(),
			delay: None,
		}
	}
}

/// `subscription` with each live join reaching back `delay`, when one is set.
fn delayed(mut subscription: Subscription, delay: Option<Duration>) -> Subscription {
	if delay.is_some() {
		for range in &mut subscription.ranges {
			if let Start::Live { max, .. } = &mut range.start {
				*max = delay;
			}
		}
	}
	subscription
}

/// Consumes a JSON value from a track, reconstructing it from snapshots and deltas.
///
/// A [`Decoder`] that owns its track: it reads groups, routes each frame by its position, and
/// yields each reconstructed state and its frame timestamp, or skips to the newest with `latest`.
/// When something else already owns the track, use the [`Decoder`]
/// directly.
///
/// The consumer subscribes itself. A snapshot is superseded the moment a newer one exists, so by
/// default it asks for [`Start::LATEST`](moq_net::track::Start::LATEST): a group is skipped once a newer one arrives, and a lower group the subscription still
/// owes never holds up a newer one. [`Config::delay`] keeps superseded groups for a reader that
/// applies each snapshot at its timestamp.
///
/// A newest group whose delivery fails is read again by joining the track again, so the reader
/// does not wait for a live publisher's next group: under the track's
/// [`refresh`](moq_net::track::Info::refresh) ratio the group is cheap to repeat, and past it a
/// join may ask for a fresh one. No state is yielded twice.
pub struct Consumer<T> {
	track: Rejoining,
	subscription: Subscription,
	delay: Option<Duration>,
	group: Option<moq_net::group::Consumer>,
	decoder: Decoder<T>,
	frames_read: usize,
	/// The last state yielded, by its group and the frames applied. A group read again passes it
	/// first.
	yielded: Option<(u64, usize)>,
}

impl<T: DeserializeOwned> Consumer<T> {
	/// Create a consumer reading from the given track.
	///
	/// Subscribes right away with [`Config::subscription`], and again when its newest group is lost.
	/// Retune it with [`Self::update`] or [`Self::set_delay`]. A read waits until the subscription
	/// resolves, and fails if it cannot. A [compressed](moq_net::track::Info::compression) track
	/// reads the same: moq-net inflates it.
	pub fn new(track: moq_net::track::Consumer, config: Config) -> Self {
		Self {
			track: Rejoining::new(track, delayed(config.subscription.clone(), config.delay)),
			subscription: config.subscription.clone(),
			delay: config.delay,
			group: None,
			decoder: Decoder::new(config),
			frames_read: 0,
			yielded: None,
		}
	}

	/// Replace what the consumer asks of the track, now and each time it subscribes again. A
	/// [delay](Self::set_delay) set still applies.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		self.track.update(delayed(subscription.clone(), self.delay))?;
		self.subscription = subscription;
		Ok(())
	}

	/// Replace [`Config::delay`]: how long a superseded snapshot stays deliverable, or `None` for
	/// what the subscription asks.
	pub fn set_delay(&mut self, delay: impl Into<Option<Duration>>) -> Result<()> {
		let delay = delay.into();
		self.track.update(delayed(self.subscription.clone(), delay))?;
		self.delay = delay;
		Ok(())
	}

	/// Whether a newer group supersedes the rest at once, as when only the latest was asked for.
	fn supersedes(&self) -> bool {
		(self.subscription.ranges.iter()).all(|range| match range.start {
			Start::Live { max, .. } => self.delay.or(max) == Some(Duration::ZERO),
			_ => false,
		})
	}

	/// Wait for the consumer's own subscription to resolve, returning the track's info.
	///
	/// Fails with the subscription's error, such as a refused or missing track, on that same
	/// subscription a read would use: no second request, and no window between them.
	#[kio::wrapper]
	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::track::Info>> {
		self.track.poll_info(waiter)
	}

	/// Get the next state and its exact frame timestamp, or `None` once the track ends.
	///
	/// Deserializes a whole `T` for each state; [`latest`](Self::poll_latest) does so once per read.
	///
	/// Skips every group a newer one has superseded. Finish the current group's buffered frames
	/// before taking the next. A group that fails, whatever with, or holds a frame that fails to
	/// decode, resynchronizes from a later snapshot (logging a warning); only the track's own error,
	/// or a value that fails to deserialize as `T`, ends the reader.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::Timed<T>>>> {
		self.poll_read(waiter, false)
	}

	/// Get the newest state and its timestamp, discarding superseded groups and intermediate yields.
	///
	/// Frames inside the newest group are still applied in order, each at the cost of its own size
	/// rather than the document's; only the state returned is deserialized as `T`. What this skips is gone;
	/// a subsequent `next` resumes after it. On a scale-less track `at` is the group key. A frame
	/// that fails to decode drops its whole group, frames already applied included, and the read
	/// waits for the next snapshot.
	#[kio::wrapper]
	pub fn poll_latest(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::Timed<T>>>> {
		self.poll_read(waiter, true)
	}

	fn poll_read(&mut self, waiter: &kio::Waiter, skip: bool) -> Poll<Result<Option<crate::Timed<T>>>> {
		if skip {
			// Jump to the newest group the reader already has; a newer one supersedes the rest.
			while let Poll::Ready(Some(group)) = self.track.poll_next_group(waiter)? {
				self.group = Some(group);
				self.frames_read = 0;
			}
		}

		let mut advanced = None;
		let mut finished = false;
		loop {
			let Some(group) = &mut self.group else {
				// Joining again repeats older states, so one already held is yielded first.
				let next = match advanced {
					Some(_) => self.track.poll_next_group(waiter)?,
					None => self.track.poll_newest_group(waiter)?,
				};
				match next {
					Poll::Ready(Some(mut group)) => {
						// The track hands over every group it holds, however old. An error it ends with
						// waits for the read after this group.
						while self.supersedes()
							&& let Poll::Ready(Ok(Some(newer))) = self.track.poll_next_group(waiter)
						{
							group = newer;
						}
						self.group = Some(group);
						self.frames_read = 0;
						continue;
					}
					Poll::Ready(None) => {
						finished = true;
						break;
					}
					Poll::Pending => break,
				}
			};

			match group.poll_read_frame(waiter) {
				Poll::Ready(Ok(Some(frame))) => {
					// A frame that fails to decode leaves no base for the rest of its group: drop
					// it and resync from the next group's snapshot, yielding nothing from this one.
					// Unlike a lost group, the decoder has already discarded the state before it.
					let start = group.start;
					if let Err(err) = self.apply(&frame.payload) {
						tracing::warn!(track = self.track.name(), group = start, error = ?err,
							"snapshot frame refused; waiting for a newer group");
						self.group = None;
						self.frames_read = 0;
						advanced = None;
						continue;
					}
					// A track joined again repeats what was already read.
					let read = (start, self.frames_read);
					if self.yielded.is_some_and(|yielded| read <= yielded) {
						continue;
					}
					self.yielded = Some(read);
					self.track.advance(start);
					self.track.progress();
					if !skip {
						return Poll::Ready(Ok(self.decoder.decode()?.map(|value| crate::Timed {
							value,
							at: frame.timestamp,
						})));
					}
					advanced = Some(frame.timestamp);
				}
				Poll::Ready(Ok(None)) => self.group = None,
				// A failed group is that group's gap, whatever it failed with: a later group starts
				// a fresh snapshot, as this one does read again, and only the track's own error,
				// from the next group read, ends the reader.
				Poll::Ready(Err(err)) => {
					let start = group.start;
					tracing::warn!(track = self.track.name(), group = start, error = ?err, "snapshot group lost");
					self.group = None;
					self.track.lose(start);
				}
				Poll::Pending => break,
			}
		}
		if let Some(at) = advanced {
			Poll::Ready(Ok(self.decoder.decode()?.map(|value| crate::Timed { value, at })))
		} else if finished {
			Poll::Ready(Ok(None))
		} else {
			Poll::Pending
		}
	}

	/// Apply one frame: frame 0 of a group is a snapshot, the rest are merge patches.
	fn apply(&mut self, payload: &[u8]) -> Result<()> {
		match self.frames_read {
			0 => self.decoder.snapshot(payload)?,
			_ => self.decoder.delta(payload)?,
		}
		self.frames_read += 1;
		Ok(())
	}
}

#[cfg(test)]
mod subscription;

#[cfg(test)]
mod timestamps;

#[cfg(test)]
mod rollover;

#[cfg(test)]
mod test;
