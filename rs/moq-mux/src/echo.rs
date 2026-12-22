//! Viewer `.echo` bandwidth policy shared by Rust publishers.

use std::{collections::HashSet, pin::Pin, task::Poll};

use hang::echo::Snapshot;
use moq_net::{
	Path, Prefix, Prefixes,
	bandwidth::{Allocator, Producer, Rate},
};

/// Errors from the publisher-side `.echo` consumer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The feedback prefix or origin operation was invalid.
	#[error(transparent)]
	Net(#[from] moq_net::Error),
	/// The feedback prefix was not a valid path prefix.
	#[error("invalid echo prefix: {0}")]
	Prefix(String),
}

/// Grade only the receive path. Viewer loss counters describe the reverse direction.
/// Keep the raw rate separate so repeated penalties never compound.
fn estimate(current: &Snapshot, previous: Option<&Snapshot>, base: Rate) -> Rate {
	let thresholds = hang::health::Thresholds::default();
	let mut quarters = 4;
	if let Some(rtt) = current.transport.rtt {
		if rtt >= thresholds.transport.rtt.unhealthy {
			quarters = 2;
		} else if rtt >= thresholds.transport.rtt.degraded {
			quarters = 3;
		}
	}
	let mut grade = |ratio: f64, limits: &hang::health::Limits<f64>| {
		if ratio >= limits.unhealthy {
			quarters = 2;
		} else if ratio >= limits.degraded {
			quarters = quarters.min(3);
		}
	};
	if let Some(previous) = previous {
		for (name, rendition) in &current.renditions {
			let Some(before) = previous.renditions.get(name) else {
				continue;
			};
			if let (Some(now), Some(was)) = (current.transport.uptime, previous.transport.uptime)
				&& now > was
			{
				let stalled = rendition.stalled.saturating_sub(before.stalled);
				grade(
					stalled.as_secs_f64() / (now - was).as_secs_f64(),
					&thresholds.viewer.stalled,
				);
			}
			let frames = rendition.frames.saturating_sub(before.frames);
			if frames > 0 {
				grade(
					rendition.late.saturating_sub(before.late) as f64 / frames as f64,
					&thresholds.viewer.late,
				);
			}
		}
	}
	Rate::from_bps((u128::from(base.as_bps()) * quarters / 4) as u64)
}

enum Viewer {
	Waiting,
	Reading(Box<Reading>),
}

struct Reading {
	reader: moq_json::snapshot::Consumer<Snapshot>,
	previous: Option<Snapshot>,
	sample: Option<Sample>,
}

struct Sample {
	raw: Rate,
	rate: Rate,
	timer: kio::clock::Sleep,
}

impl Viewer {
	fn poll(&mut self, waiter: &kio::Waiter) -> Option<Rate> {
		let Self::Reading(reading) = self else { return None };
		let Reading {
			reader,
			previous,
			sample,
		} = reading.as_mut();
		let stale = hang::health::Thresholds::default().stale;
		loop {
			if sample
				.as_mut()
				.is_some_and(|s| waiter.poll_future(Pin::new(&mut s.timer)).is_ready())
			{
				*sample = None;
				*previous = None;
			}
			let snapshot = match reader.poll_latest(waiter) {
				Poll::Ready(Ok(Some(snapshot))) => snapshot.value,
				Poll::Ready(Ok(None) | Err(_)) => {
					*self = Self::Waiting;
					return None;
				}
				Poll::Pending => return sample.as_ref().map(|s| s.rate),
			};
			let age = snapshot.transport.age.unwrap_or_default();
			if age >= stale {
				*sample = None;
			} else if let Some(rate) = snapshot.transport.rate {
				let raw = Rate::from_bps(rate);
				*sample = Some(Sample {
					raw,
					rate: estimate(&snapshot, previous.as_ref(), raw),
					timer: kio::clock::sleep(stale - age),
				});
			} else if let Some(last) = sample {
				// Playout may still inform the cap, but cannot extend a transport sample's life.
				last.rate = estimate(&snapshot, previous.as_ref(), last.raw);
			}
			*previous = Some(snapshot);
		}
	}
}

/// A publisher-side cap learned from viewer `.echo` reports.
///
/// The handle owns discovery and the cap producer. Clone [`Self::allocator`] into each encoder,
/// then drive [`Self::run`] on the publisher's runtime until the origin closes.
pub struct EchoBandwidth {
	producer: Producer,
	allocator: Allocator,
	origin: moq_net::origin::Consumer,
	announced: moq_net::announce::Consumer,
	present: HashSet<Path>,
	active: Option<(moq_net::origin::Following, Viewer)>,
}

impl EchoBandwidth {
	/// Discover `.echo` broadcasts beneath `prefix` and create a composed cap allocator.
	pub fn new(origin: moq_net::origin::Consumer, prefix: Path) -> Result<Self, Error> {
		let origin = origin.with_hidden(prefix.parts().any(|part| part.starts_with('.')));
		let prefixes = Prefixes::from(Prefix::try_from(prefix.as_str()).map_err(|err| Error::Prefix(err.to_string()))?);
		let announced = origin.scope("", &prefixes)?.announced();
		let producer = Producer::new();
		let allocator = Allocator::new(producer.consume());
		Ok(Self {
			producer,
			allocator,
			origin,
			announced,
			present: HashSet::new(),
			active: None,
		})
	}

	/// The allocator to compose with the publisher's uplink allocator.
	pub fn allocator(&self) -> Allocator {
		self.allocator.clone()
	}

	fn event(&mut self, event: moq_net::announce::Event) {
		match event {
			moq_net::announce::Event::Present(a) if hang::echo::is_echo(&a.prefix) => {
				if !self.present.insert(a.prefix) {
					return;
				}
			}
			moq_net::announce::Event::Absent(a) if self.present.remove(&a.prefix) => {}
			_ => return,
		}
		self.active = None;
		if self.present.len() == 1
			&& let Some(path) = self.present.iter().next()
		{
			match self.origin.follow(path, None) {
				Ok(follow) => self.active = Some((follow, Viewer::Waiting)),
				Err(err) => tracing::debug!(%err, "failed to follow viewer echo"),
			}
		}
	}

	/// Drive discovery and snapshots until the origin closes.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		while let Poll::Ready(event) = self.announced.poll_next(waiter) {
			let Some(event) = event else {
				self.producer.set(None)?;
				return Poll::Ready(Ok(()));
			};
			self.event(event);
		}
		if let Some((follow, viewer)) = &mut self.active {
			while let Poll::Ready(result) = follow.poll_available(waiter) {
				let broadcast = match result {
					Ok(broadcast) => broadcast,
					Err(err) => {
						tracing::debug!(%err, "viewer echo route ended");
						self.active = None;
						break;
					}
				};
				*viewer = match broadcast.and_then(|b| b.track(hang::echo::TRACK).ok()) {
					Some(track) => Viewer::Reading(Box::new(Reading {
						reader: moq_json::snapshot::Consumer::new(track, Default::default()),
						previous: None,
						sample: None,
					})),
					None => Viewer::Waiting,
				};
			}
		}
		self.producer
			.set(self.active.as_mut().and_then(|(_, viewer)| viewer.poll(waiter)))?;
		Poll::Pending
	}
}

#[cfg(test)]
#[path = "echo_test.rs"]
mod test;
