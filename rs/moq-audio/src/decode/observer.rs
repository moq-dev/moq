//! Arrival-order timing beside the player's ordered decoder.
use std::task::{Poll, ready};
use std::time::Duration;

use moq_mux::{
	catalog::hang::Wire,
	container::{Consumer, Container, Subscribing},
	estimate::Target,
};
use moq_net::track::Start;
use moq_net::{group, track};

/// Open both cursors before the broadcast can close or the binding can move.
pub(super) struct Open {
	primary: Primary,
	timing: Option<track::Subscribing>,
}

/// The player's reader, held once open while the timing cursor still waits.
enum Primary {
	Subscribing(Subscribing<Wire>),
	Open(Option<Box<Consumer<Wire>>>),
}

impl Open {
	pub fn new(primary: Subscribing<Wire>, timing: Option<track::Subscribing>) -> Self {
		Self {
			primary: Primary::Subscribing(primary),
			timing,
		}
	}
}

impl kio::Task for Open {
	type Output = Result<(Consumer<Wire>, Option<track::Subscriber>), moq_net::Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		if let Primary::Subscribing(primary) = &mut self.primary {
			let primary = ready!(primary.poll_ok(waiter))?;
			self.primary = Primary::Open(Some(Box::new(primary)));
		}
		let timing = match &self.timing {
			Some(pending) => Some(ready!(pending.poll_ok(waiter))?),
			None => None,
		};
		let Primary::Open(primary) = &mut self.primary else {
			unreachable!("opened above");
		};
		let primary = primary.take().expect("polled after it answered");
		Poll::Ready(Ok((*primary, timing)))
	}
}

pub(super) struct Observer {
	pub track: track::Subscriber,
	wire: Wire,
	groups: Vec<group::Consumer>,
	media: Option<u64>,
	declared: Option<u64>,
	/// How late a group may land and still be timed, no limit when `None`.
	max: Option<Duration>,
	/// The join is narrower than the max, to start near the live edge.
	narrowed: bool,
	/// When playback started, and the latest group it read.
	reading: Option<(kio::clock::Instant, u64)>,
	/// The group the join is held at as history.
	pin: Option<u64>,
}

impl Observer {
	pub fn new(track: track::Subscriber, wire: Wire, max: Option<Duration>, narrowed: bool) -> Self {
		Self {
			max,
			narrowed,
			reading: None,
			pin: None,
			track,
			wire,
			groups: Vec::new(),
			media: None,
			declared: None,
		}
	}

	/// Time groups up to `max` late, `None` for no limit.
	pub fn set_max(&mut self, max: Option<Duration>) {
		self.max = max;
		self.retune();
	}

	/// Note that playback read `group`.
	pub fn read(&mut self, group: u64) {
		match &mut self.reading {
			Some((_, reading)) => *reading = group,
			None => {
				self.reading = Some((kio::clock::now(), group));
				self.retune();
			}
		}
	}

	/// Whether the max has passed since playback started, so where it did may be older than it.
	fn released(&self) -> bool {
		(self.reading.zip(self.max))
			.is_some_and(|((start, _), max)| kio::clock::now().saturating_duration_since(start) > max)
	}

	/// Carry the max on each live join. One narrower than it is held as history where playback
	/// reads, since widening it would ask for the groups below again, and joins live again once the max
	/// has passed: the same rule as the container consumer's.
	fn retune(&mut self) {
		let current = self.track.subscription();
		let released = self.released();
		let max = self.max;
		let mut next = current.clone();
		for range in &mut next.ranges {
			match range.start {
				Start::Live { min, max: held } => {
					let widens = held.is_some_and(|held| max.is_none_or(|max| max > held));
					let started = self.narrowed || self.reading.is_some();
					range.start = match (widens && started && !released, self.reading) {
						(false, _) => Start::Live { min, max },
						(true, Some((_, group))) => {
							self.pin = Some(group);
							Start::Time(group)
						}
						(true, None) => continue,
					};
				}
				Start::Time(start) if released && self.pin == Some(start) => {
					self.pin = None;
					range.start = Start::Live { min: None, max };
				}
				_ => {}
			}
		}
		if next != current {
			// A closed track has nothing left to schedule.
			let _ = self.track.update(next);
		}
	}

	pub fn poll(&mut self, waiter: &kio::Waiter, target: &mut Target, reach: Duration) {
		if self.pin.is_some() && self.released() {
			self.retune();
		}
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
