//! Consuming a window from a track: a [`Decoder`] plus the track it reads from.

use std::task::{Poll, ready};

use moq_net::track::Subscription;
use serde::de::DeserializeOwned;

use super::decoder::{Codec, Refused};
use super::{Decoder, Event};
use crate::Result;
use crate::track::Rejoining;

/// Configuration for a [`Consumer`], and so for the [`Decoder`] inside one.
///
/// Build from [`Default`] and override fields (the struct is `#[non_exhaustive]`, so new options
/// stay additive).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Config {
	/// What the consumer asks of the track, each time it subscribes. A [`Decoder`] ignores it.
	///
	/// The default joins at the latest group, whose header restates the retained window. A reader
	/// that falls behind learns which records it missed, so give it a delay budget to miss fewer.
	pub subscription: Subscription,
}

/// Consumes a sliding window of JSON records from a track, yielding one event per change.
///
/// A [`Decoder`] that owns its track: it reads groups and turns each group's header into just the changes this reader has not been told
/// about. When something else already owns the track, use the [`Decoder`] directly.
///
/// Group rolls never surface. A header restating the
/// window yields nothing for records already delivered, so this reads as one continuous stream of
/// [`Event`]s regardless of how the publisher framed them.
///
/// Each event carries the timestamp of the frame that produced it, its group key on a scale-less
/// track. The wire has no per-record time, so a record a reader first learns of from a group header
/// (one it joined after, or missed while behind) gets the header frame's time, not its original
/// push time.
///
/// A newest group whose delivery fails is read again by joining the track again, so the reader
/// does not wait for a live publisher's next group, and reads on from the frame it lost. No event
/// is yielded twice.
pub struct Consumer<T> {
	/// A record refusal replaces the subscription with its permanent error.
	track: Result<Rejoining>,
	/// The open group, and how many of its frames were read.
	group: Option<(moq_net::group::Consumer, usize)>,
	/// The newest group decoded from, until it is read whole or refused.
	reading: Option<Reading>,
	decoder: Decoder<T>,
	/// Timestamp of the frame whose events the decoder is draining, `None` before the first.
	at: Option<moq_net::Timestamp>,
}

/// A group partly decoded. One read again continues past those frames, since the decoder already
/// applied them.
struct Reading {
	group: u64,
	/// How many of its frames were decoded, at least one.
	frames: usize,
	codec: Codec,
}

impl<T: DeserializeOwned> Consumer<T> {
	/// Create a consumer reading from the given track.
	///
	/// Subscribes right away with [`Config::subscription`], and again when its newest group is lost.
	/// Retune it with [`Self::update`]. A read waits until the subscription resolves, and fails if
	/// it cannot. A [compressed](moq_net::track::Info::compression) track reads the same: moq-net
	/// inflates it.
	pub fn new(track: moq_net::track::Consumer, config: Config) -> Self {
		Self {
			track: Ok(Rejoining::new(track, config.subscription.clone())),
			group: None,
			reading: None,
			decoder: Decoder::new(config),
			at: None,
		}
	}

	/// Replace what the consumer asks of the track, now and each time it subscribes again.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		self.track.as_mut().map_err(|err| err.clone())?.update(subscription)
	}

	/// Wait for the consumer's own subscription to resolve, returning the track's info.
	///
	/// Fails with the subscription's error, such as a refused or missing track, on that same
	/// subscription a read would use: no second request, and no window between them.
	#[kio::wrapper]
	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::track::Info>> {
		self.track.as_mut().map_err(|err| err.clone())?.poll_info(waiter)
	}

	/// Absolute index of the oldest record in the window, and of the next to arrive.
	pub fn range(&self) -> std::ops::Range<u64> {
		self.decoder.range()
	}

	/// Get the next event and its frame's timestamp, or `None` once the track ends.
	///
	/// A group that fails, whatever with, is read again or read past from the next group's
	/// checkpoint. One holding a frame that fails to decode (logging a warning) is only read past.
	/// Only the track's own error, or a record that fails to deserialize as `T`, ends the reader.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::Timed<Event<T>>>>> {
		let track = self.track.as_mut().map_err(|err| err.clone())?;
		loop {
			// Drain what the last frame produced before reading more, so every queued event is that
			// frame's and shares its timestamp.
			if let Some(value) = self.decoder.next_event() {
				let at = self.at.expect("an event follows the frame that produced it");
				return Poll::Ready(Ok(Some(crate::Timed { value, at })));
			}

			let Some((group, read)) = &mut self.group else {
				// The window advances by index, so a group given up on is read past.
				match ready!(track.poll_newest_group(waiter)?) {
					Some(group) => {
						self.group = Some((group, 0));
						continue;
					}
					None => return Poll::Ready(Ok(None)),
				}
			};

			let start = group.start;
			match ready!(group.poll_read_frame(waiter)) {
				// A failed group is that group's gap, whatever it failed with: the next one starts
				// with a checkpoint that accounts for everything this reader missed, as this one
				// does read again, and only the track's own error, from the next group read, ends
				// the reader.
				Err(err) => {
					tracing::warn!(track = track.name(), group = start, error = ?err, "window group lost");
					self.group = None;
					track.lose(start);
					continue;
				}
				Ok(Some(frame)) => {
					*read += 1;
					let reading = match &mut self.reading {
						// Decoded before the group was lost.
						Some(reading) if reading.group == start && *read <= reading.frames => continue,
						Some(reading) if reading.group == start => reading,
						reading => reading.insert(Reading {
							group: start,
							frames: 0,
							codec: Codec::new(),
						}),
					};
					match self.decoder.decode(&mut reading.codec, &frame.payload) {
						Ok(()) => {
							reading.frames = *read;
							self.at = Some(frame.timestamp);
							track.advance(start);
							track.progress();
							continue;
						}
						Err(Refused::Frame(err)) => {
							tracing::warn!(track = track.name(), group = start, error = ?err,
								"window frame refused; waiting for a newer group");
						}
						Err(Refused::Record(err)) => {
							self.group = None;
							self.reading = None;
							self.track = Err(err.clone());
							return Poll::Ready(Err(err));
						}
					}
				}
				Ok(None) => {}
			}

			// A refused frame leaves the rest of its group misnumbered. Like an exhausted
			// group, read past it to the next header, which restates what this reader missed.
			self.group = None;
			self.reading = None;
			track.advance(start.saturating_add(1));
		}
	}
}
