//! Reading a broadcast's latest thumbnail still on demand.

use std::task::{Poll, ready};

use crate::Result;

/// Reads the newest stills from one thumbnail track, without subscribing to any video or audio.
///
/// Pick a rendition with [`Thumbnail::select`](crate::catalog::Thumbnail::select) and open its
/// track through [`Reference`](crate::catalog::Reference). The subscription joins at the latest
/// group, whose first frame is one complete image in the entry's `mime` without a container
/// prefix. Drop the consumer once read: a held subscription asks the publisher to keep sampling.
pub struct Consumer {
	state: State,
}

enum State {
	Subscribing(moq_net::track::Subscribing),
	Subscribed {
		subscriber: Box<moq_net::track::Subscriber>,
		group: Option<moq_net::group::Consumer>,
	},
}

impl Consumer {
	/// Subscribe to a thumbnail track at its latest group.
	pub fn new(track: moq_net::track::Consumer) -> Self {
		Self {
			state: State::Subscribing(track.subscribe(None).into_inner()),
		}
	}

	/// Get the newest still not yet returned, or `None` once the track ends.
	///
	/// The first read returns the image the subscription joined at. A later read waits for a newer
	/// group, which the publisher samples when another reader joins or asks for a refresh. A group
	/// that fails or holds no frame is skipped.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_latest(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::frame::Frame>>> {
		loop {
			match &mut self.state {
				State::Subscribing(subscribing) => {
					let subscriber = ready!(subscribing.poll_ok(waiter))?;
					self.state = State::Subscribed {
						subscriber: Box::new(subscriber),
						group: None,
					};
				}
				State::Subscribed { subscriber, group } => {
					let Some(current) = group else {
						let Some(next) = ready!(subscriber.poll_recv_group(waiter))? else {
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
}

#[cfg(test)]
mod test;
