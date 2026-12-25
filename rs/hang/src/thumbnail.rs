//! Reading a broadcast's thumbnail stills, live or from its history.

use std::task::{Poll, ready};

use moq_net::{Timestamp, track};

use crate::Result;

/// Reads stills from one thumbnail track, without subscribing to any video or audio.
///
/// Pick a rendition with [`Thumbnail::select`](crate::catalog::Thumbnail::select) and open its
/// track through [`Reference`](crate::catalog::Reference). Each group's first frame is one
/// complete image in the entry's `mime` without a container prefix.
pub struct Consumer {
	state: State,
}

enum State {
	/// Waiting for the timescale a range is expressed in.
	Resolving(Box<Seek>),
	Subscribing(track::Subscribing),
	Subscribed {
		track: Box<track::Ordered>,
		group: Option<moq_net::group::Consumer>,
	},
}

struct Seek {
	track: track::Consumer,
	info: kio::Pending<track::Resolving>,
	start: Timestamp,
	end: Option<Timestamp>,
}

impl Consumer {
	/// Subscribe to a thumbnail track at its latest still.
	pub fn new(track: track::Consumer) -> Self {
		Self {
			state: State::Subscribing(track.subscribe(None).into_inner()),
		}
	}

	/// Read a thumbnail track's history oldest first, from the still showing at `start` (or else
	/// the first one after it) through the one showing at `end`, or onward live when `None`.
	///
	/// Both are on the catalog's media clock. Only the stills the publisher still keeps are read,
	/// and a track without a timescale fails with a timestamp mismatch.
	pub fn range(track: track::Consumer, start: Timestamp, end: impl Into<Option<Timestamp>>) -> Self {
		Self {
			state: State::Resolving(Box::new(Seek {
				info: track.info(),
				track,
				start,
				end: end.into(),
			})),
		}
	}

	/// Get the next still, or `None` once the range or track ends.
	///
	/// A live read first returns the image the subscription joined at, which may be a cached one,
	/// then waits for each newer one: a join asks the publisher for a fresh sample. A group that
	/// fails or holds no frame is skipped.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::frame::Frame>>> {
		loop {
			match &mut self.state {
				State::Resolving(seek) => {
					let scale = ready!(seek.info.poll_ok(waiter))?
						.timescale
						.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
					let end = seek.end.map(|end| end.convert(scale)).transpose()?;
					let range = track::Range::from(track::Start::Time(seek.start.convert(scale)?.value()))
						.with_end(end.map(Timestamp::value))
						.with_order(track::Order::Ascending);
					let subscription = track::Subscription::default().with_ranges([range]);
					self.state = State::Subscribing(seek.track.subscribe(subscription).into_inner());
				}
				State::Subscribing(subscribing) => {
					let subscriber = ready!(subscribing.poll_ok(waiter))?;
					self.state = State::Subscribed {
						track: Box::new(subscriber.ordered()),
						group: None,
					};
				}
				State::Subscribed { track, group } => {
					let Some(current) = group else {
						let Some(next) = ready!(track.poll_next_group(waiter))? else {
							return Poll::Ready(Ok(None));
						};
						*group = Some(next);
						continue;
					};
					let read = ready!(current.poll_read_frame(waiter));
					*group = None;
					// A group that fails, such as one a newer still superseded mid-transfer, is a
					// gap: read on from the next. Only the track's own end or abort stops the read.
					if let Ok(Some(frame)) = read {
						return Poll::Ready(Ok(Some(frame)));
					}
				}
			}
		}
	}

	/// Get the newest still not yet returned, or `None` once the track ends.
	#[deprecated(note = "use `poll_next`")]
	pub fn poll_latest(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::frame::Frame>>> {
		let mut newest = ready!(self.poll_next(waiter))?;
		// The track hands over every still it holds. An error it ends with waits for the next read.
		while let Poll::Ready(Ok(Some(still))) = self.poll_next(waiter) {
			newest = Some(still);
		}
		Poll::Ready(Ok(newest))
	}

	/// Get the newest still not yet returned, or `None` once the track ends.
	#[cfg(feature = "async")]
	#[deprecated(note = "use `next`")]
	pub async fn latest(&mut self) -> Result<Option<moq_net::frame::Frame>> {
		#[expect(deprecated, reason = "the poll half of this deprecated read")]
		kio::wait(|waiter| self.poll_latest(waiter)).await
	}
}

#[cfg(test)]
mod test;
