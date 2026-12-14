//! The consuming half: typed readers over one published stats broadcast.

use std::collections::VecDeque;
use std::task::{Poll, ready};

use moq_net::{Path, broadcast};
use serde::de::DeserializeOwned;

use crate::{PrefixFrame, PresenceFrame, Result, TOTALS_TRACK, TotalsFrame, prefix_track, presence_track};

/// Reads one published stats broadcast (a `<prefix>/node/<node>` announce),
/// yielding typed frames per track.
///
/// Subscribe to the tracks you care about with [`Self::totals`],
/// [`Self::presence`], and [`Self::prefix`]. A label's presence track and a
/// prefix's track are produced only while subscribed.
pub struct Consumer {
	broadcast: broadcast::Consumer,
}

impl Consumer {
	/// Wrap a stats broadcast. The broadcast is whatever the announce at a
	/// stats path resolved to; parse the path with [`crate::parse_node_path`].
	pub fn new(broadcast: broadcast::Consumer) -> Self {
		Self { broadcast }
	}

	/// Subscribe to the totals track. The first read finishes the subscription
	/// handshake, failing with its error.
	pub fn totals(&self) -> Result<TotalsConsumer> {
		Ok(TotalsConsumer {
			inner: self.subscribe(TOTALS_TRACK)?,
		})
	}

	/// Subscribe to the presence track for `label`; see [`Self::totals`].
	pub fn presence(&self, label: impl Into<Path>) -> Result<PresenceConsumer> {
		Ok(PresenceConsumer {
			inner: self.subscribe(&presence_track(label))?,
		})
	}

	/// Subscribe to each outcome for this label, including overflow summaries.
	pub fn outcomes(&self, label: impl Into<Path>) -> Result<OutcomeConsumer> {
		use moq_net::track::{Order, Range, Start, Subscription};
		let range = Range::from(Start::Live {
			min: Some(std::time::Duration::ZERO),
			max: None,
		})
		.with_order(Order::Ascending);
		let track = self.broadcast.track(&crate::outcomes_track(label))?;
		Ok(OutcomeConsumer {
			state: OutcomeState::Joining(
				track
					.subscribe(Subscription::default().with_ranges([range]))
					.into_inner(),
			),
		})
	}

	/// Subscribe to the prefix track for broadcast prefix `path`; see
	/// [`Self::totals`].
	pub fn prefix(&self, path: impl Into<Path>) -> Result<PrefixConsumer> {
		Ok(PrefixConsumer {
			inner: self.subscribe(&prefix_track(path))?,
		})
	}

	/// Follow bucket `bucket` through the broadcast's track listing, across its counter runs; see
	/// [`Self::totals`].
	///
	/// Nothing is read until the first [`BucketConsumer::poll_next`], which waits for the bucket
	/// to be listed rather than failing while it has no traffic.
	pub fn bucket(&self, bucket: impl Into<Path>) -> Result<BucketConsumer> {
		Ok(BucketConsumer {
			broadcast: self.broadcast.clone(),
			bucket: bucket.into(),
			listing: Listing::Live(self.broadcast.tracks()?),
			run: None,
			queued: VecDeque::new(),
		})
	}

	fn subscribe<T: DeserializeOwned>(&self, name: &str) -> Result<Reader<T>> {
		reader(&self.broadcast, name)
	}
}

fn reader<T: DeserializeOwned>(broadcast: &broadcast::Consumer, name: &str) -> Result<Reader<T>> {
	// The reader subscribes itself, so a refused subscription fails its first read.
	let track = broadcast.track(name)?;
	Ok(Reader(Box::new(moq_json::snapshot::Consumer::new(
		track,
		Default::default(),
	))))
}

/// A live reader over one label's outcome groups.
pub struct OutcomeConsumer {
	state: OutcomeState,
}
enum OutcomeState {
	Joining(moq_net::track::Subscribing),
	Reading(Box<moq_net::track::Ordered>, Option<moq_net::group::Consumer>),
}
impl OutcomeConsumer {
	/// Read the next outcome in group and frame order, or none at the end.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::Outcome>>> {
		loop {
			match &mut self.state {
				OutcomeState::Joining(join) => {
					self.state = OutcomeState::Reading(Box::new(ready!(join.poll_ok(waiter))?.ordered()), None)
				}
				OutcomeState::Reading(track, group) => {
					if let Some(current) = group {
						if let Some(frame) = ready!(current.poll_read_frame(waiter))? {
							return Poll::Ready(Ok(Some(
								moq_json::stream::Decoder::new(Default::default()).decode(&frame.payload)?,
							)));
						}
						*group = None;
					}
					*group = ready!(track.poll_next_group(waiter))?;
					if group.is_none() {
						return Poll::Ready(Ok(None));
					}
				}
			}
		}
	}
}

/// A snapshot reader yielding only the latest value.
struct Reader<T>(Box<moq_json::snapshot::Consumer<T>>);

impl<T: DeserializeOwned> Reader<T> {
	fn poll_latest(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<T>>> {
		Poll::Ready(Ok(ready!(self.0.poll_latest(waiter))?.map(|value| value.value)))
	}
}

/// A typed reader over the totals track. Yields the latest [`TotalsFrame`];
/// intermediate frames a slow reader missed are collapsed, which is safe
/// because the counters are cumulative.
pub struct TotalsConsumer {
	inner: Reader<TotalsFrame>,
}

impl TotalsConsumer {
	/// The next frame, or `None` once the track ends (the producer went away).
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<TotalsFrame>>> {
		self.inner.poll_latest(waiter)
	}
}

/// A typed reader over one label's presence track; see [`TotalsConsumer`].
pub struct PresenceConsumer {
	inner: Reader<PresenceFrame>,
}

impl PresenceConsumer {
	/// The next frame, or `None` once the track ends (the producer went away).
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<PresenceFrame>>> {
		self.inner.poll_latest(waiter)
	}
}

/// A typed reader over one broadcast prefix's track; see [`TotalsConsumer`].
pub struct PrefixConsumer {
	inner: Reader<PrefixFrame>,
}

impl PrefixConsumer {
	/// The next frame, or `None` once the track ends (the producer went away).
	/// Fails with
	/// [`FrameTooLarge`](moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge)) once the frame outgrows
	/// the cache.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<PrefixFrame>>> {
		self.inner.poll_latest(waiter)
	}
}

/// A typed reader following one bucket across its counter runs; see [`TotalsConsumer`].
///
/// Each run is its own track, which the broadcast lists while the bucket has traffic. This reads
/// the listed run to its end, then the next one listed, so a frame's [`epoch`](crate::BucketFrame::epoch)
/// changes where a new run starts counting from zero.
pub struct BucketConsumer {
	broadcast: broadcast::Consumer,
	bucket: Path,
	listing: Listing,
	run: Option<Reader<crate::BucketFrame>>,
	queued: VecDeque<std::sync::Arc<str>>,
}

enum Listing {
	Live(broadcast::Tracks),
	Ended,
	Failed(moq_net::Error),
}

impl BucketConsumer {
	/// Read each listed run to its end before returning the listing error or `None` on a clean end.
	/// A run's subscription or decoding error ends just that run. The next call continues with
	/// the next run.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::BucketFrame>>> {
		loop {
			// Every listing change already queued first, so the next run is known when this one ends.
			if let Listing::Live(tracks) = &mut self.listing
				&& let Poll::Ready(event) = tracks.poll_next(waiter)
			{
				match event {
					Ok(Some(event)) => self.listed(event),
					Ok(None) => self.listing = Listing::Ended,
					Err(err) => self.listing = Listing::Failed(err),
				}
				continue;
			}

			if let Some(run) = &mut self.run {
				let read = ready!(run.poll_latest(waiter));
				if let Ok(Some(frame)) = read {
					return Poll::Ready(Ok(Some(frame)));
				}
				self.run = None;
				read?;
			}

			if let Some(name) = self.queued.pop_front() {
				self.run = Some(reader(&self.broadcast, &name)?);
				continue;
			}
			return match &self.listing {
				Listing::Live(_) => Poll::Pending,
				Listing::Ended => Poll::Ready(Ok(None)),
				Listing::Failed(err) => {
					let error = err.clone();
					self.listing = Listing::Ended;
					Poll::Ready(Err(error.into()))
				}
			};
		}
	}

	fn listed(&mut self, event: broadcast::TracksEvent) {
		use broadcast::{Kind, Listed, TracksEvent};
		match event {
			TracksEvent::Added {
				name,
				info: Listed::Track(_),
				..
			} if crate::parse_bucket_track(&name).is_some_and(|(bucket, _)| bucket == self.bucket) => {
				self.queued.push_back(name);
			}
			TracksEvent::Removed {
				kind: Kind::Track,
				name,
				..
			} => self.queued.retain(|queued| queued != &name),
			// Finished tracks can still serve their cache. The active run ends on its own track.
			_ => {}
		}
	}
}

#[cfg(test)]
mod test;
