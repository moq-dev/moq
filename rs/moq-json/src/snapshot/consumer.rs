//! Consuming a JSON value from a track: a [`Decoder`] plus the track it reads from.

use std::task::Poll;

use serde::de::DeserializeOwned;

use super::Decoder;
use crate::Result;

/// Track-owning options for a [`Consumer`].
///
/// Build from [`Default`] and override fields (the struct is `#[non_exhaustive]`, so new options
/// stay additive).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Config {
	/// Maximum bytes in a frame or the compact JSON of the reconstructed value.
	///
	/// Unset, only the transport's own frame limit applies, so a group of deltas can grow the value
	/// without bound. Set it when the publisher isn't trusted, at the cost of re-measuring the value
	/// after every delta. A [`Consumer`] skips a group that exceeds it,
	/// like any frame that fails to decode, logging a warning.
	pub max_size: Option<usize>,

	/// Delivery priority of the consumer's subscription, higher first, as
	/// [`Range::priority`](moq_net::track::Range::priority).
	pub priority: i8,

	/// The reader's playout delay behind the live edge: the subscription's
	/// [`Start::Live`](moq_net::track::Start::Live) join, as both its `min` and its `max`.
	///
	/// Zero (the default) skips a snapshot the moment a newer one arrives. A reader that holds each
	/// snapshot until media reaches its timestamp sets its delay, so a superseded snapshot it may
	/// still need stays deliverable that long and [`Consumer::poll_next`] yields it.
	pub delay: std::time::Duration,
}

/// A live join window for a snapshot reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delay {
	/// How far behind the live edge to join.
	pub min: std::time::Duration,
	/// How long superseded groups remain deliverable.
	pub max: std::time::Duration,
}

/// How many times in a row a reader joins the track again for one group without reading a new frame
/// of it, so a group that is always reset is given up until the next one. Through an origin, which
/// itself asks twice more, that survives 26 resets; a publisher short of stream credit was seen to
/// reset one nine times within an update or two.
const MAX_REJOINS: u32 = 8;

impl Delay {
	fn subscription(self, priority: i8) -> moq_net::track::Subscription {
		let start = moq_net::track::Start::Live {
			min: Some(self.min),
			max: Some(self.max),
		};
		moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(start).with_priority(priority)])
	}
}

/// Consumes a JSON value from a track, reconstructing it from snapshots and deltas.
///
/// A [`Decoder`] that owns its track: it reads groups, routes each frame by its position, and
/// yields each reconstructed state and its frame timestamp, or skips to the newest with `latest`.
/// When something else already owns the track, use the [`Decoder`]
/// directly.
///
/// A snapshot is superseded the moment a newer one exists, so by default the consumer subscribes
/// itself at [`Start::LATEST`](moq_net::track::Start::LATEST) and keeps that subscription to
/// itself: a group is skipped once a newer one arrives, and a lower group the subscription still
/// owes never holds up a newer one. [`Config::delay`] keeps superseded groups for a reader that
/// applies each snapshot at its timestamp.
///
/// A newest group whose delivery fails is read again by joining the track again, so the reader
/// does not wait for a live publisher's next group: under the track's
/// [`refresh`](moq_net::track::Info::refresh) ratio the group is cheap to repeat, and past it a
/// join may ask for a fresh one. No state is yielded twice.
pub struct Consumer<T> {
	source: moq_net::track::Consumer,
	track: Track,
	priority: i8,
	delay: Delay,
	name: String,
	group: Option<moq_net::group::Consumer>,
	decoder: Decoder<T>,
	frames_read: usize,
	/// The last state yielded, by its group and the frames applied. A group read again passes it
	/// first.
	yielded: Option<(u64, usize)>,
	/// The newest group lost, until a newer one is.
	lost: Option<Lost>,
}

/// A group whose delivery failed, or that the track gave up on.
struct Lost {
	group: u64,
	/// How many of its frames were read when it was lost. Reading more restarts [`Self::rejoins`].
	frames: usize,
	/// How many times the track was joined again for it since.
	rejoins: u32,
	/// No group past it was taken, nor the track joined again, since it was last lost.
	waiting: bool,
}

impl<T: DeserializeOwned> Consumer<T> {
	/// Create a consumer reading from the given track.
	///
	/// Takes the track where the stream and window consumers take a subscriber: a superseded value
	/// is worthless unless the reader holds it, so the consumer owns its subscription and starts its
	/// budget at [`Config::delay`]. Subscribes right away at [`Config::priority`] and [`Config::delay`],
	/// with default preferences otherwise. The live budget can be retuned with [`Self::set_delay`]. A read waits until the subscription resolves,
	/// and fails if it cannot. A [compressed](moq_net::track::Info::compression) track reads the
	/// same: moq-net inflates it.
	pub fn new(track: moq_net::track::Consumer, config: Config) -> Self {
		let delay = Delay {
			min: config.delay,
			max: config.delay,
		};
		Self {
			name: track.name().to_string(),
			track: Track::join(&track, delay.subscription(config.priority)),
			source: track,
			priority: config.priority,
			delay,
			group: None,
			decoder: Decoder::new(config),
			frames_read: 0,
			yielded: None,
			lost: None,
		}
	}

	/// Update the live join window used to retain superseded snapshots.
	pub fn set_delay(&mut self, delay: Delay) -> Result<()> {
		self.delay = delay;
		self.track.update(delay.subscription(self.priority))
	}

	/// Wait for the consumer's own subscription to resolve, returning the track's info.
	///
	/// Fails with the subscription's error, such as a refused or missing track, on that same
	/// subscription a read would use: no second request, and no window between them.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::track::Info>> {
		Poll::Ready(Ok(std::task::ready!(self.track.poll_ordered(waiter))?.info().clone()))
	}

	/// Get the next state and its exact frame timestamp, or `None` once the track ends.
	///
	/// Skips every group a newer one has superseded. Finish the current group's buffered frames
	/// before taking the next. A group that fails, whatever with, or holds a frame that fails to
	/// decode, resynchronizes from a later snapshot (logging a warning); only the track's own error,
	/// or a value that fails to deserialize as `T`, ends the reader.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::Timed<T>>>> {
		self.poll_read(waiter, false)
	}

	/// Get the newest state and its timestamp, discarding superseded groups and intermediate yields.
	///
	/// Frames inside the newest group are still decoded in order. What this skips is gone;
	/// a subsequent `next` resumes after it. On a scale-less track `at` is the group key. A frame
	/// that fails to decode drops its whole group, frames already applied included, and the read
	/// waits for the next snapshot.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_latest(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<crate::Timed<T>>>> {
		self.poll_read(waiter, true)
	}

	fn poll_read(&mut self, waiter: &kio::Waiter, skip: bool) -> Poll<Result<Option<crate::Timed<T>>>> {
		if skip {
			// Jump to the newest group the reader already has; a newer one supersedes the rest.
			while let Poll::Ready(Some(group)) = self.poll_next_group(waiter)? {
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
					Some(_) => self.poll_next_group(waiter)?,
					None => self.poll_newest_group(waiter)?,
				};
				match next {
					Poll::Ready(Some(group)) => {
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
						tracing::warn!(track = self.name, group = start, error = ?err,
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
					tracing::warn!(track = self.name, group = start, error = ?err, "snapshot group lost");
					self.group = None;
					self.lose(start);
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

	/// The next group past any already taken, noting each one the track gave up on.
	fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::group::Consumer>>> {
		loop {
			match std::task::ready!(self.track.poll_next_item(waiter)?) {
				Some(moq_net::track::Item::Group(group)) => {
					if let Some(lost) = &mut self.lost {
						lost.waiting = false;
					}
					return Poll::Ready(Ok(Some(group)));
				}
				Some(moq_net::track::Item::Gap { range, .. }) => self.lose(range.end.saturating_sub(1)),
				Some(_) => {}
				None => return Poll::Ready(Ok(None)),
			}
		}
	}

	/// The next group, joining the track again when the newest was lost and nothing newer is here:
	/// its publisher may not open another for a long time. A track that ended is not joined again.
	fn poll_newest_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::group::Consumer>>> {
		loop {
			let next = self.poll_next_group(waiter)?;
			if next.is_ready() {
				return next.map(Ok);
			}
			let Some(lost) = self.lost.as_mut().filter(|lost| lost.waiting) else {
				return next.map(Ok);
			};
			lost.waiting = false;
			if lost.rejoins == MAX_REJOINS {
				return next.map(Ok);
			}
			lost.rejoins += 1;
			let mut track = Track::join(&self.source, self.delay.subscription(self.priority));
			// An ended broadcast takes no subscription, but the track already open reads on.
			if track.refused() {
				return next.map(Ok);
			}
			// The old subscription drops only now, so the track stays wanted throughout.
			self.track = track;
		}
	}

	/// Note that group `start` was lost, or every group up to it.
	fn lose(&mut self, start: u64) {
		let frames = match self.yielded {
			Some((group, frames)) if group == start => frames,
			_ => 0,
		};
		match &mut self.lost {
			Some(lost) if start < lost.group || (start == lost.group && frames <= lost.frames) => {
				lost.waiting = true;
			}
			lost => {
				*lost = Some(Lost {
					group: start,
					frames,
					rejoins: 0,
					waiting: true,
				});
			}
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

/// The consumer's own subscription, resolved by the first read.
enum Track {
	Subscribing(moq_net::track::Subscribing),
	// Boxed: the reader dwarfs the pending subscription.
	Ordered(Box<moq_net::track::Ordered>),
}

impl Track {
	/// Subscribe now when the track already resolves, as an in-process one does, so the publisher
	/// sees the reader before its first read; otherwise the first read resolves it.
	fn join(source: &moq_net::track::Consumer, subscription: moq_net::track::Subscription) -> Self {
		let mut track = Self::Subscribing(source.subscribe(subscription).into_inner());
		track.resolve(&kio::Waiter::noop());
		track
	}

	/// Whether the subscription was already refused.
	fn refused(&mut self) -> bool {
		matches!(self.poll_ordered(&kio::Waiter::noop()), Poll::Ready(Err(_)))
	}

	fn update(&mut self, subscription: moq_net::track::Subscription) -> Result<()> {
		match self {
			Self::Subscribing(track) => Ok(track.update(subscription)?),
			Self::Ordered(track) => Ok(track.update(subscription)?),
		}
	}

	/// Resolve the subscription once it is ready; an error stays for the next read to report.
	fn resolve(&mut self, waiter: &kio::Waiter) {
		if let Self::Subscribing(pending) = self
			&& let Poll::Ready(Ok(subscriber)) = pending.poll_ok(waiter)
		{
			*self = Self::Ordered(Box::new(subscriber.ordered()));
		}
	}

	/// The resolved subscription, waiting for it first.
	fn poll_ordered(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<&mut moq_net::track::Ordered>> {
		if let Self::Subscribing(pending) = self {
			*self = Self::Ordered(Box::new(std::task::ready!(pending.poll_ok(waiter))?.ordered()));
		}
		let Self::Ordered(track) = self else {
			unreachable!("resolved above")
		};
		Poll::Ready(Ok(track))
	}

	fn poll_next_item(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<moq_net::track::Item>>> {
		std::task::ready!(self.poll_ordered(waiter))?.poll_next_item(waiter)
	}
}

#[cfg(test)]
mod subscription {
	use super::*;

	#[test]
	fn subscribes_at_the_configured_priority_and_zero_delay() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("data", moq_net::track::Info::default())
			.unwrap();
		let config = Config {
			priority: 5,
			..Default::default()
		};
		let _consumer = Consumer::<serde_json::Value>::new(track.consume(), config);
		let subscription = track.subscription().expect("the consumer subscribed");
		assert_eq!(
			subscription.ranges,
			[moq_net::track::Range::from(moq_net::track::Start::LATEST).with_priority(5)]
		);
	}

	#[test]
	fn a_holding_reader_subscribes_at_its_delay() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("data", moq_net::track::Info::default())
			.unwrap();
		let delay = std::time::Duration::from_millis(1500);
		let config = Config {
			delay,
			..Default::default()
		};
		let _consumer = Consumer::<serde_json::Value>::new(track.consume(), config);
		let subscription = track.subscription().expect("the consumer subscribed");
		assert_eq!(
			subscription.ranges,
			[moq_net::track::Range::from(moq_net::track::Start::Live {
				min: Some(delay),
				max: Some(delay),
			})]
		);
	}

	#[test]
	fn a_reader_can_update_its_live_delay_window() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("data", moq_net::track::Info::default())
			.unwrap();
		let mut consumer = Consumer::<serde_json::Value>::new(
			track.consume(),
			Config {
				priority: 5,
				delay: std::time::Duration::from_millis(100),
				..Default::default()
			},
		);
		assert_eq!(
			track.subscription().expect("the consumer subscribed").ranges,
			[moq_net::track::Range::from(moq_net::track::Start::Live {
				min: Some(std::time::Duration::from_millis(100)),
				max: Some(std::time::Duration::from_millis(100)),
			})
			.with_priority(5)]
		);
		consumer
			.set_delay(Delay {
				min: std::time::Duration::from_millis(250),
				max: std::time::Duration::from_millis(1000),
			})
			.unwrap();
		assert_eq!(
			track.subscription().expect("the consumer retuned").ranges,
			[moq_net::track::Range::from(moq_net::track::Start::Live {
				min: Some(std::time::Duration::from_millis(250)),
				max: Some(std::time::Duration::from_millis(1000)),
			})
			.with_priority(5)]
		);
		consumer
			.set_delay(Delay {
				min: std::time::Duration::from_millis(25),
				max: std::time::Duration::from_millis(75),
			})
			.unwrap();
		assert_eq!(
			track.subscription().expect("the consumer retuned").ranges,
			[moq_net::track::Range::from(moq_net::track::Start::Live {
				min: Some(std::time::Duration::from_millis(25)),
				max: Some(std::time::Duration::from_millis(75)),
			})
			.with_priority(5)]
		);
	}

	#[test]
	fn info_resolves_on_the_consumers_own_subscription() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let request = broadcast.reserve_track("data").unwrap();
		let mut consumer =
			Consumer::<serde_json::Value>::new(broadcast.consume().track("data").unwrap(), Config::default());
		let waiter = kio::Waiter::noop();
		assert!(consumer.poll_info(&waiter).is_pending());
		let scale = moq_net::Timescale::new(90_000).unwrap();
		let mut producer = crate::snapshot::Producer::new(
			request.accept(moq_net::track::Info::default().with_timescale(scale)),
			crate::snapshot::Config::default(),
		);
		let Poll::Ready(Ok(info)) = consumer.poll_info(&waiter) else {
			panic!("the accepted track resolves")
		};
		assert_eq!(info.timescale, Some(scale));
		producer
			.update(&serde_json::json!({"n": 1}), moq_net::Timestamp::new(0, scale).unwrap())
			.unwrap();
		let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&waiter) else {
			panic!("the resolved subscription reads")
		};
		assert_eq!(value.value["n"], 1);
	}

	#[test]
	fn a_refusal_fails_info_and_every_read() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let request = broadcast.reserve_track("data").unwrap();
		let mut consumer =
			Consumer::<serde_json::Value>::new(broadcast.consume().track("data").unwrap(), Config::default());
		// Refused after the consumer subscribed, so only its own subscription can carry it.
		request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		let waiter = kio::Waiter::noop();
		assert!(matches!(
			consumer.poll_info(&waiter),
			Poll::Ready(Err(crate::Error::Net(moq_net::Error::Stream(
				moq_net::StreamError::NotFound
			))))
		));
		assert!(matches!(
			consumer.poll_next(&waiter),
			Poll::Ready(Err(crate::Error::Net(moq_net::Error::Stream(
				moq_net::StreamError::NotFound
			))))
		));
	}
}

#[cfg(test)]
mod timestamps {
	use super::*;

	#[test]
	fn exact_timestamps_survive_reads() {
		for compression in [moq_net::track::Compression::None, moq_net::track::Compression::Deflate] {
			let scale = moq_net::Timescale::new(90_000).unwrap();
			// Every state is read, superseded groups included, so they must stay fresh.
			let info = moq_net::track::Info::default()
				.with_timescale(scale)
				.with_compression(compression)
				.with_max_age(None);
			let track = moq_net::broadcast::Info::new()
				.produce()
				.create_track("data", info)
				.unwrap();
			let mut consumer = Consumer::<serde_json::Value>::new(track.consume(), Default::default());
			let mut newest = Consumer::<serde_json::Value>::new(track.consume(), Default::default());
			let mut producer = crate::snapshot::Producer::new(track, crate::snapshot::Config::default());
			let times = [0, 810_001, 990_007];
			for (n, ticks) in times.into_iter().enumerate() {
				let at = moq_net::Timestamp::new(ticks, scale).unwrap();
				producer
					.update(
						&serde_json::json!({"n": n, "padding": "large-repeated-value-for-deltas"}),
						at,
					)
					.unwrap();
				if n == 1 {
					producer.cut().unwrap();
				}
				let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&kio::Waiter::noop()) else {
					panic!("missing state {n}")
				};
				assert_eq!(value.value["n"].as_u64().unwrap(), n as u64);
				let at = value.at;
				assert_eq!(at.value(), ticks);
				assert_eq!(at.scale(), Some(scale));
			}
			let _finished = producer.finish().unwrap();
			assert!(matches!(
				consumer.poll_next(&kio::Waiter::noop()),
				Poll::Ready(Ok(None))
			));
			let Poll::Ready(Ok(Some(value))) = newest.poll_latest(&kio::Waiter::noop()) else {
				panic!("missing latest state")
			};
			assert_eq!(value.value["n"].as_u64().unwrap(), 2);
			assert_eq!(value.at.value(), 990_007);
			assert_eq!(value.at.scale(), Some(scale));
		}
	}

	#[test]
	fn latest_advances_the_same_cursor_as_next() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track(
				"data",
				moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate),
			)
			.unwrap();
		let mut consumer = Consumer::<serde_json::Value>::new(track.consume(), Default::default());
		let mut producer = crate::snapshot::Producer::new(track, crate::snapshot::Config::default());
		let waiter = kio::Waiter::noop();
		for n in 0..3 {
			producer
				.update(
					&serde_json::json!({"n": n, "padding": "large-repeated-value-for-deltas"}),
					moq_net::Timestamp::unscaled(n),
				)
				.unwrap();
			if n == 0 {
				let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&waiter) else {
					panic!("missing first state")
				};
				assert_eq!(value.value["n"].as_u64().unwrap(), 0);
				assert_eq!(value.at.scale(), None);
			}
		}
		let Poll::Ready(Ok(Some(value))) = consumer.poll_latest(&waiter) else {
			panic!("missing latest state")
		};
		assert_eq!(value.value["n"].as_u64().unwrap(), 2);
		assert_eq!(value.at.scale(), None);
		assert!(consumer.poll_next(&waiter).is_pending());
		let n = 3;
		producer
			.update(
				&serde_json::json!({"n": n, "padding": "large-repeated-value-for-deltas"}),
				moq_net::Timestamp::unscaled(n),
			)
			.unwrap();
		let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&waiter) else {
			panic!("missing new state")
		};
		assert_eq!(value.value["n"].as_u64().unwrap(), 3);
		let _finished = producer.finish().unwrap();
		assert!(matches!(consumer.poll_latest(&waiter), Poll::Ready(Ok(None))));
	}
}

#[cfg(test)]
mod rollover;
