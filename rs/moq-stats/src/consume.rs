//! The consuming half: typed readers over one published stats broadcast.

use std::task::{Poll, ready};

use moq_net::{Path, broadcast};
use serde::de::DeserializeOwned;

use crate::{PrefixFrame, Result, TOTALS_TRACK, TotalsFrame, prefix_track};

/// Reads one published stats broadcast (a `<prefix>/node/<node>` announce),
/// yielding typed frames per track.
///
/// Subscribe to the tracks you care about with [`Self::totals`], [`Self::bucket`],
/// and [`Self::prefix`]. Prefix tracks are produced only while subscribed.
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
			bucket: bucket.into(),
			state: BucketState::Live {
				tracks: self.broadcast.tracks()?,
				run: None,
			},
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
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<TotalsFrame>>> {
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
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<PrefixFrame>>> {
		self.inner.poll_latest(waiter)
	}
}

/// A typed reader following one bucket across its counter runs; see [`TotalsConsumer`].
///
/// Each run is its own track, which the broadcast lists while the bucket has traffic. This reads
/// the listed run to its end, then the next one listed, so a frame's [`epoch`](crate::BucketFrame::epoch)
/// changes where a new run starts counting from zero.
/// Runs that start and finish while the active run drains may disappear from the listing.
pub struct BucketConsumer {
	bucket: Path,
	state: BucketState,
}

enum BucketState {
	Live {
		tracks: broadcast::Tracks,
		run: Option<Reader<crate::BucketFrame>>,
	},
	Ended,
}

impl BucketConsumer {
	/// Drain the active run before following the next listing or reporting a listing error once.
	/// A subscription or decoding error ends just that run. Returns `None` after the listing ends.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::BucketFrame>>> {
		use broadcast::{Listed, TracksEvent};

		let BucketState::Live { tracks, run } = &mut self.state else {
			return Poll::Ready(Ok(None));
		};
		loop {
			if let Some(active) = run {
				let read = ready!(active.poll_latest(waiter));
				if let Ok(Some(frame)) = read {
					return Poll::Ready(Ok(Some(frame)));
				}
				*run = None;
				read?;
			}

			// Leave unseen runs on the listing, where an add and finish can cancel.
			let listed = ready!(tracks.poll_next(waiter));
			let Ok(Some(event)) = listed else {
				self.state = BucketState::Ended;
				listed?;
				return Poll::Ready(Ok(None));
			};
			if let TracksEvent::Added {
				name,
				info: Listed::Track(_),
				..
			} = event && crate::parse_bucket_track(&name).is_some_and(|(bucket, _)| bucket == self.bucket)
			{
				*run = Some(reader(tracks.broadcast(), &name)?);
			}
		}
	}
}

#[cfg(test)]
mod test;
