//! Arrival-order timing beside the player's ordered decoder.
use std::task::{Poll, ready};
use std::time::Duration;

use moq_mux::{catalog::hang::Wire, container::Container, estimate::Target};
use moq_net::{group, track};

/// Open both cursors before the broadcast can close or the binding can move.
pub(super) struct Open {
	pub primary: track::Subscribing,
	pub timing: Option<track::Subscribing>,
}

impl kio::Task for Open {
	type Output = Result<(track::Subscriber, Option<track::Subscriber>), moq_net::Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let primary = ready!(self.primary.poll_ok(waiter))?;
		let timing = match &self.timing {
			Some(pending) => Some(ready!(pending.poll_ok(waiter))?),
			None => None,
		};
		Poll::Ready(Ok((primary, timing)))
	}
}

pub(super) struct Observer {
	pub track: track::Subscriber,
	wire: Wire,
	groups: Vec<group::Consumer>,
	media: Option<u64>,
	declared: Option<u64>,
}

impl Observer {
	pub fn new(track: track::Subscriber, wire: Wire) -> Self {
		Self {
			track,
			wire,
			groups: Vec::new(),
			media: None,
			declared: None,
		}
	}

	pub fn poll(&mut self, waiter: &kio::Waiter, target: &mut Target, reach: Duration) {
		// Bound cursor storage by the mux reader's 32 MiB budget even for
		// arbitrarily dense group keys. Payloads stay in the track cache.
		let limit = (32 * 1024 * 1024) / size_of::<group::Consumer>();
		while self.groups.len() < limit {
			let Poll::Ready(Ok(Some(group))) = self.track.poll_recv_group(waiter) else {
				break;
			};
			self.groups.push(group);
		}
		let full = self.groups.len() == limit;
		self.groups.retain_mut(|group| {
			loop {
				let frame = match group.poll_read_frame(waiter) {
					Poll::Pending => {
						// A publisher may leave groups open forever. Retire their
						// cursors once even late arrivals are outside our window.
						let Some(scale) = group.timescale() else { return false };
						let behind = self.media.unwrap_or(group.start).saturating_sub(group.start);
						return (behind as f64 / scale.as_u64() as f64) <= reach.as_secs_f64();
					}
					Poll::Ready(Ok(Some(frame))) => frame,
					// Playback owns all delivery and decoding errors.
					Poll::Ready(_) => return false,
				};
				let arrival = frame.created;
				let Ok(frames) = self.wire.decode(frame) else {
					return false;
				};
				let start = group.start;
				for frame in frames {
					if self.wire.end(&frame).is_some() {
						if self.media.is_none_or(|media| start >= media) {
							self.declared = Some(start.max(self.declared.unwrap_or(start)));
						}
						continue;
					}
					let Ok(media) = Duration::try_from(frame.timestamp) else {
						return false;
					};
					self.media = Some(start.max(self.media.unwrap_or(start)));
					if self.declared.is_some_and(|end| start > end) {
						self.declared = None;
						target.end();
					}
					if let Some(duration) = frame.duration.and_then(|duration| Duration::try_from(duration).ok())
						&& !duration.is_zero()
					{
						target.set_frame(duration);
					}
					target.observe(arrival, media);
				}
			}
		});
		if full && self.groups.len() < limit {
			waiter.context().waker().wake_by_ref();
		}
	}
}
