//! Subscribe to an encoded H.264, H.265, or AV1 track and emit decoded frames.
#![cfg_attr(
	not(test),
	expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")
)]

use moq_mux::estimate::{Mode, Target};
use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use hang::catalog::VideoConfig;
use kio::clock::Instant;
use moq_mux::container::Read as Encoded;
use sync_wrapper::SyncWrapper;

use super::decoder::Config;
use super::sink::Sink;
use crate::Error;
use crate::Frame;
pub use moq_mux::container::Delay;

/// One item of a [`Consumer`] read, in delivery order: a decoded picture, or a break
/// between them.
///
/// The decoded counterpart of [`moq_mux::container::Read`], and the same shape
/// `moq_audio::decode::Read` has, so a player handles loss and ends alike for
/// every media type.
#[derive(Debug)]
#[non_exhaustive]
pub enum Read {
	/// A decoded picture.
	Frame(Frame),
	/// Media after what was already read was lost: a group was skipped or never arrived.
	/// The decoder was drained first, so every picture from before the loss precedes it.
	///
	/// The span is an upper bound, and `timestamp` is in the scale of the media that follows.
	#[non_exhaustive]
	Gap {
		/// The furthest presentation point already read.
		timestamp: moq_net::Timestamp,
		/// How long until the next picture resumes.
		duration: std::time::Duration,
	},
	/// The publisher stopped its encoder: it paused, switched source, or finished.
	///
	/// The decoder was drained first, so the stopped encoder's last pictures precede it
	/// rather than waiting for the next one. What follows comes from a fresh encoder.
	#[non_exhaustive]
	End {
		/// Where the stopped encoder's media stops.
		end: moq_net::Timestamp,
	},
}

/// Where a consumer starts on a track that already holds groups.
///
/// A track keeps its groups for a while after they are read, so a decoder does
/// not always open on an empty one: a player rebuilding its decoder subscribes
/// while its predecessor still holds groups, and a rendition switched away from
/// and back to stays warm on the origin for the track's idle linger (cached
/// groups, not an upstream subscription). What to do with that
/// backlog depends on the consumer, and the two answers are opposites, so it is
/// asked rather than guessed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Start {
	/// Start as far back as [`Delay::max`] allows. The default zero starts at the newest group.
	/// To decode every cached group, leave [`Delay::min`] unset and set [`Delay::max`] to `None`.
	#[default]
	Oldest,
	/// The group covering the live edge less the playout delay, skipping the older cached
	/// groups.
	///
	/// A live player avoids replaying the older backlog when rebuilding its decoder. Opening
	/// waits for the track's live edge, or its end.
	Latest,
}

/// How a [`Consumer`] subscribes to its track, and the decoder it feeds.
///
/// The subscription half is what a bare [`Decoder`](super::Decoder) has no use
/// for: where to start on a cached track, and how far to fall behind live
/// before skipping. The decoder half is passed through as it is.
///
/// `#[non_exhaustive]`: build via [`Options::new`] (or `default()`) and set the
/// fields, so future knobs don't break callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Options {
	/// The decoder: backend, output representation, scaling hint.
	pub decoder: Config,
	/// The subscription priority, ordering this track against the others on the session under
	/// congestion: higher is sent first. Defaults to hang's `PRIORITY.video`;
	/// [`Consumer::set_priority`] moves it while running.
	pub priority: i8,
	/// Where to start on a track that already holds groups.
	pub start: Start,
	/// Estimate playout delay from encoded arrivals (default true). Catalog jitter,
	/// or one frame when absent, floors the estimate. Disable to hold only the requested minimum.
	pub estimate: bool,
	/// The minimum floors [`Consumer::delay`], which places a [`Start::Latest`] join.
	/// [`Start::Oldest`] states no minimum. The maximum independently controls how
	/// far a group may fall behind before skipping (default zero).
	pub delay: Delay,
}

impl Default for Options {
	fn default() -> Self {
		Self {
			decoder: Config::default(),
			priority: hang::catalog::PRIORITY.video,
			start: Start::default(),
			estimate: true,
			delay: Delay::default(),
		}
	}
}

impl Options {
	/// Defaults: a default [`Config`], hang's video priority, [`Start::Oldest`] with a zero maximum delay.
	pub fn new() -> Self {
		Self::default()
	}
}

/// Shared while a cancelled read holds the reader. Only the caller moves the
/// maximum, and only the reader moves the estimate.
struct Tuning {
	delay: Duration,
	retune: Option<Duration>,
}

/// Subscribe to a moq-mux video track and emit decoded frames.
///
/// The codec/backend are fixed at construction; [`read`](Self::read) returns
/// [`Read`] events carrying pictures in the representation
/// [`Config::output`](super::Config::output) asked for. The direct mirror of
/// `moq_audio::decode::Consumer`.
pub struct Consumer {
	/// Only ever reached through `&mut self`, which is what keeps the consumer `Sync` while the
	/// reader and its in-flight read are not.
	slot: SyncWrapper<Slot>,
	/// The subscription's preferences, reachable while a read holds the reader, until the track
	/// ends: holding them past that would keep the publisher's demand the container released.
	control: Option<moq_net::track::Control>,
	name: String,
	/// When the access unit behind the latest picture returned arrived.
	arrival: Option<Instant>,
	options: Options,
	/// The publisher's max age, which bounds [`Consumer::max_delay`].
	max_age: Option<std::time::Duration>,
	tuning: kio::Lock<Tuning>,
}

/// Access units a [`Reader`] remembers the arrival of while its decoder holds them.
///
/// An entry goes once the decoder returns its picture, or a picture fed after it
/// at a later timestamp, so the queue holds only what the decoder has in flight:
/// one entry without reordering, a few with B-frames. H.264 and H.265 hold at
/// most 16 pictures, and this leaves room for a hardware pipeline beyond that.
/// The cap bounds what a malformed stream strands, such as timestamps that run
/// backwards within a group; the oldest go first.
const ARRIVALS: usize = 32;

/// The decoder, idle between reads or decoding.
///
/// A read in flight is kept across a cancelled [`Consumer::read`] and finished by
/// the next one, since a cancelled [`Sink`] call poisons the sink.
enum Slot {
	Idle(Box<Reader>),
	Busy(Step),
}

/// A [`Reader::read`] in flight, handing the reader back with its result.
type Step = Pin<Box<dyn Future<Output = (Box<Reader>, Result<Option<Item>, Error>)> + Send>>;

/// A read, with when the access unit behind a picture arrived.
type Item = (Read, Option<Instant>);

/// One subscription and the decoder it feeds.
struct Reader {
	/// A [`Sink`] rather than a bare `Decoder`: the read loop below is held
	/// across `.await` by every caller (libmoq's spawned task, moq-transcode),
	/// so the codec would otherwise migrate between executor workers and
	/// unbalance the per-thread COM apartment the Windows backend opens.
	decoder: Sink,
	track: moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>,
	/// Pictures a single access unit or drain decoded to, and the boundary behind
	/// them, that `read` hasn't returned yet. One AU yields one picture in the
	/// low-delay path, but a backend may hand back more, so we buffer to keep
	/// `read` one-item-per-call.
	pending: VecDeque<Item>,
	/// The presentation time, in microseconds, and arrival of each access unit
	/// fed to the decoder that no picture has come back for, in decode order.
	/// Keyed by timestamp, because a decoder returns pictures in presentation
	/// order, which B-frames make differ from decode order. Microseconds, because a backend may hand a picture back
	/// at another scale than its access unit's.
	arrivals: VecDeque<(u128, Instant)>,
	/// Whether the ended track's decoder has already been drained.
	drained: bool,
	/// Whether the container ended or failed, releasing its subscription. A codec error
	/// leaves it reading, so a later read can still resume.
	released: bool,
	/// The first recovery group lacks the preceding GOP's references.
	recover: bool,
	leading_floor: Option<moq_net::Timestamp>,
	target: Target,
	stated: Delay,
	tuning: kio::Lock<Tuning>,
}

impl Consumer {
	/// Subscribe to `name` in `broadcast`, decoding it per the catalog entry.
	/// Errors if the rendition's codec is not supported by a native backend
	/// or if the requested minimum exceeds the track's maximum age.
	pub async fn new(
		broadcast: &moq_net::broadcast::Consumer,
		catalog: &VideoConfig,
		name: impl Into<String>,
		options: Options,
	) -> Result<Self, Error> {
		Self::from_binding(&moq_mux::Binding::new(broadcast.clone()), catalog, name, options).await
	}

	/// [`new`](Self::new), subscribing through `binding`, which follows a cold on-demand claim
	/// onto its job (see [`moq_mux::Binding::subscribe`]).
	pub async fn from_binding(
		binding: &moq_mux::Binding,
		catalog: &VideoConfig,
		name: impl Into<String>,
		options: Options,
	) -> Result<Self, Error> {
		Self::prepare(catalog, options).await?.subscribe(binding, name).await
	}

	/// Open the decoder before requesting the rendition's broadcast.
	pub async fn prepare(catalog: &VideoConfig, options: Options) -> Result<Prepared<'_>, Error> {
		// scan:allow(error-branch, edge): maps a backend's or library's error to ours
		let decoder = Sink::open(catalog, &options.decoder).await.map_err(|err| match err {
			// Only a codec or description this build cannot decode is a refusal of the
			// rendition. Backend and worker faults keep their own variants.
			Error::UnsupportedCodec(reason) => Error::UnsupportedConfig(reason),
			err => err,
		})?;

		Ok(Prepared {
			catalog,
			options,
			decoder,
		})
	}

	/// The decoder backend name in use, e.g. `"videotoolbox"` or `"kodecs-h264"`.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The options this consumer was built with, with any [`set_max_delay`](Self::set_max_delay)
	/// and [`set_priority`](Self::set_priority) applied.
	pub fn options(&self) -> &Options {
		&self.options
	}

	/// Current network playout target from encoded arrivals, excluding the encoder's catalog delay.
	/// Pass this as `Delay::network` and the encoder delay as `Delay::extra` to
	/// [`moq_mux::sync::Track::set_estimated_delay`] for shared playback, which eases video onto it.
	pub fn delay(&self) -> Duration {
		self.tuning.lock().delay
	}

	/// How far a group may fall behind the live edge before it is skipped: [`Delay::max`],
	/// clamped to the track's max age.
	pub fn max_delay(&self) -> std::time::Duration {
		let max = self.options.delay.max.unwrap_or(std::time::Duration::MAX);
		max.min(self.max_age.unwrap_or(std::time::Duration::MAX))
	}

	/// Move [`Delay::max`] mid-stream, updating the subscription in place.
	///
	/// A player whose playout delay moves calls this to keep the subscription reaching as far
	/// behind it. A read cancelled mid-decode picks it up before it next waits on the track.
	///
	/// A history subscription, [`Start::Oldest`] with no [`Delay::max`], reads every group in
	/// order and ignores it: the transport delivers nothing past a missing group, so there is no
	/// budget to skip at.
	pub fn set_max_delay(&mut self, max: std::time::Duration) {
		if self.options.start == Start::Oldest && self.options.delay.max.is_none() {
			return;
		}
		self.options.delay = self.options.delay.with_max(max);
		self.tuning.lock().retune = Some(max);
		if let Slot::Idle(reader) = self.slot.get_mut() {
			reader.retune();
		}
	}

	/// Move the subscription priority mid-stream, updating the subscription in place
	/// rather than resubscribing, so nothing already fetched is dropped or fetched again.
	///
	/// A read in flight is unaffected; an ended track ignores it.
	pub fn set_priority(&mut self, priority: i8) {
		self.options.priority = priority;
		let Some(control) = &self.control else {
			return;
		};
		let mut subscription = control.subscription();
		if subscription.ranges.iter().any(|range| range.priority != priority) {
			for range in &mut subscription.ranges {
				range.priority = priority;
			}
			// Closed only once the track ended, when there is nothing left to prioritize.
			let _ = control.update(subscription);
		}
	}

	/// When the access unit behind the latest picture [`read`](Self::read) returned
	/// landed in this node's cache ([`moq_mux::container::Consumer::arrival`]).
	///
	/// Pair it with when the picture was read to tell network delay from decode
	/// delay: it excludes the time the decoder held or reordered the picture.
	/// A gap or an end leaves it unchanged, as `moq_audio::decode::Consumer::arrival`
	/// does. `None` before the first picture, and for a picture that no access unit,
	/// or more than one, matches by timestamp: one a backend returned at a timestamp
	/// it was never handed, or a stream that repeats a timestamp while the decoder
	/// holds both.
	pub fn arrival(&self) -> Option<Instant> {
		self.arrival
	}

	/// Read the next decoded picture or boundary, or `None` after the track ends and
	/// the decoder's buffered tail has been drained.
	///
	/// Join and delivery-gap recovery trim leading pictures whose previous GOP is absent.
	///
	/// Cancel-safe: a decode in flight when the read is dropped is kept and
	/// finished by the next read. A codec error fails the read.
	pub async fn read(&mut self) -> Result<Option<Read>, Error> {
		std::future::poll_fn(|cx| self.poll_read(cx)).await
	}

	fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Read>, Error>> {
		let slot = self.slot.get_mut();
		if matches!(slot, Slot::Idle(_)) {
			// A pending placeholder holds the slot only while the reader moves into its step.
			let Slot::Idle(mut reader) = std::mem::replace(slot, Slot::Busy(Box::pin(std::future::pending()))) else {
				unreachable!("matched above");
			};
			*slot = Slot::Busy(Box::pin(async move {
				let result = reader.read().await;
				(reader, result)
			}));
		}
		let Slot::Busy(step) = slot else {
			unreachable!("started above");
		};
		let Poll::Ready((reader, result)) = step.as_mut().poll(cx) else {
			return Poll::Pending;
		};
		if reader.released {
			self.control = None;
		}
		let mut reader = reader;
		// A delay moved while the read was decoding, which then returned without polling the track.
		reader.retune();
		// Left idle after an error, so the next read asks it again and gets the same answer.
		*self.slot.get_mut() = Slot::Idle(reader);
		let Some((read, arrival)) = result? else {
			return Poll::Ready(Ok(None));
		};
		// A gap or an end leaves the arrival unchanged.
		if let Read::Frame(_) = read {
			self.arrival = arrival;
		}
		Poll::Ready(Ok(Some(read)))
	}
}

#[cfg(test)]
impl Consumer {
	/// The next picture, skipping gaps and ends.
	async fn next_frame(&mut self) -> Result<Option<Frame>, Error> {
		loop {
			match self.read().await? {
				Some(Read::Frame(frame)) => return Ok(Some(frame)),
				Some(Read::Gap { .. } | Read::End { .. }) => {}
				None => return Ok(None),
			}
		}
	}

	/// The decoder between reads.
	fn reader(&mut self) -> &mut Reader {
		let Slot::Idle(reader) = self.slot.get_mut() else {
			panic!("the decoder is not idle");
		};
		reader
	}
}

/// An open decoder ready to subscribe to its catalog rendition.
pub struct Prepared<'a> {
	catalog: &'a VideoConfig,
	options: Options,
	decoder: Sink,
}

impl Prepared<'_> {
	/// Subscribe through the resolved binding, reusing the open decoder.
	pub async fn subscribe(self, binding: &moq_mux::Binding, name: impl Into<String>) -> Result<Consumer, Error> {
		let Self {
			catalog,
			options,
			decoder,
		} = self;
		let name = name.into();
		// A decoder often opens on a track that is already cached: a replacement decoder
		// subscribes while its predecessor still holds groups, and a rendition switched away from
		// and back to stays warm on the origin for `moq_net::model::track::IDLE_LINGER` (cached
		// groups, not an upstream subscription). A caller that asked for `Start::Latest` wants none
		// of that backlog, which a cursor starting at the oldest group would replay at decode
		// speed before reaching live media: on a thirty-second retention, half a minute of pictures
		// raced through.
		//
		// A live join, the range a stated min delay places, starts that far behind each hop's live
		// edge, never at what an ended feed left cached, so it names no stale group that would ask
		// the publisher to rewind for everyone reading.
		let delay = options.delay.min.unwrap_or_default();
		let mode = if options.estimate {
			Mode::Auto(delay)
		} else {
			Mode::Fixed(delay)
		};
		let target = Target::video(mode, catalog);
		let delay = target.delay();
		let stated = options
			.delay
			.with_min((options.start == Start::Latest).then_some(delay));
		let playout = moq_mux::container::Playout::new(stated, Duration::ZERO);
		// The whole delay from the first request, as the container keeps it, so the publisher
		// never sees a stated zero min before the container's update.
		let subscription = playout.subscription(
			moq_net::track::Subscription::default()
				.with_ranges([moq_net::track::Range::ALL.with_priority(options.priority)]),
		);
		let (_, mut subscriber) = binding
			.subscribe(hang::catalog::Reference::track(catalog, &name), subscription)
			.await
			.map_err(Error::from_mux)?;
		let max_age = subscriber.info().max_age;
		if let (Some(min), Some(age)) = (options.delay.min, max_age)
			&& min > age
		{
			return Err(Error::Unsupported(format!(
				"playout delay {min:?} exceeds the track's max age of {age:?}"
			)));
		}
		// The live edge is known only once the feed is live: a warm copy still waiting on its
		// source reports nothing yet. Opening waits for it, or the track's end, as `Start::Latest`
		// promises.
		if options.start == Start::Latest {
			subscriber.largest().await;
		}
		let control = subscriber.control();
		let track = subscriber;
		// The catalog says how the track is framed, and it is not always the legacy
		// wire: `moq import fmp4` publishes CMAF. Reading a moof+mdat fragment as a
		// varint timestamp plus a payload decodes to garbage rather than failing.
		let container = moq_mux::catalog::hang::Wire::try_from(catalog)?;
		// On a cold network join the live edge's stream often lands first. The container starts
		// at the group covering the live edge less the min delay, waiting for it.
		let track = playout.consumer(track, container);

		let reader = Reader {
			decoder,
			track,
			pending: VecDeque::new(),
			arrivals: VecDeque::new(),
			drained: false,
			released: false,
			recover: true,
			leading_floor: None,
			target,
			stated,
			tuning: kio::Lock::new(Tuning { delay, retune: None }),
		};
		let tuning = reader.tuning.clone();
		Ok(Consumer {
			name: reader.decoder.name().to_owned(),
			control: Some(control),
			max_age,
			slot: SyncWrapper::new(Slot::Idle(Box::new(reader))),
			arrival: None,
			options,
			tuning,
		})
	}
}

impl Reader {
	fn retune(&mut self) {
		let max = self.tuning.lock().retune.take();
		if let Some(max) = max {
			self.stated.max = Some(max);
			self.track.set_delay(self.stated);
		}
	}

	/// The next item this decoder alone produces, with its access unit's arrival
	/// for a picture; see [`Consumer::read`].
	async fn read(&mut self) -> Result<Option<Item>, Error> {
		loop {
			if let Some(item) = self.pending.pop_front() {
				return Ok(Some(item));
			}
			if self.drained {
				return Ok(None);
			}

			let read = kio::wait(|waiter| {
				self.retune();
				self.track.poll_read(waiter)
			})
			.await;
			self.released |= !matches!(read, Ok(Some(_)));
			let read = read?;
			if let Some(item) = &read {
				self.target.read(&self.track, item);
				let delay = self.target.delay();
				self.tuning.lock().delay = delay;
				if self.stated.min.is_some_and(|min| min != delay) {
					self.stated.min = Some(delay);
					self.track.set_delay(self.stated);
				}
			}
			let mux_frame = match read {
				Some(Encoded::Frame { frame, .. }) => Some(frame),
				// Drained so the pictures from before the boundary all come out ahead of it,
				// rather than whenever the media after it pushes them through. The decoder
				// stays usable and restarts on the next group's keyframe.
				// The marker is consumed, so a failed drain still queues it and arms recovery
				// before reporting, or the next read would never see it.
				Some(Encoded::Gap {
					timestamp, duration, ..
				}) => {
					let drained = self.drain().await;
					self.pending.push_back((Read::Gap { timestamp, duration }, None));
					self.recover = true;
					drained?;
					continue;
				}
				// A fresh encoder has no preceding GOP to reference, so no recovery.
				Some(Encoded::End { end, .. }) => {
					let drained = self.drain().await;
					self.pending.push_back((Read::End { end }, None));
					drained?;
					continue;
				}
				// A read kind added later carries nothing this decoder shows.
				Some(_) => continue,
				None => None,
			};

			let Some(mux_frame) = mux_frame else {
				// The flag goes up only once the tail is in hand, so a read
				// dropped before the drain ran retries it rather than reporting
				// an end the stream has not reached. Flushing twice is safe: the
				// second hands back nothing.
				let drained = self.drain().await;
				// Set before the error is returned, not after. A flush that
				// failed once fails the same way every time, and the track has
				// ended either way, so leaving the flag down turns one bad
				// drain into a caller that reads, fails, and reads again with
				// nothing in between to wait on. A caller that treats a codec
				// error as one lost picture and carries on then spins.
				self.drained = true;
				drained?;
				continue;
			};

			if mux_frame.keyframe {
				self.leading_floor = self.recover.then_some(mux_frame.timestamp);
				self.recover = false;
			}
			if self.leading_floor.is_some_and(|floor| mux_frame.timestamp < floor) {
				continue;
			}

			let arrived = self.track.arrival();
			// A frame with no time has no picture to match an arrival to.
			let queued = arrived.zip(mux_frame.timestamp.as_micros().ok());
			if let Some((arrived, micros)) = queued {
				if self.arrivals.len() == ARRIVALS {
					self.arrivals.pop_front();
				}
				self.arrivals.push_back((micros, arrived));
			}
			let decoded = self
				.decoder
				.decode(mux_frame.payload, mux_frame.timestamp, mux_frame.keyframe)
				.await;
			if decoded.is_err() && queued.is_some() {
				// No picture will come back for a refused access unit, and left queued its
				// arrival would be reported for a later one at the same timestamp.
				self.arrivals.pop_back();
			}
			// A failed access unit still readies the pictures that came due before it.
			let received = self.receive();
			decoded.and(received)?;
		}
	}

	/// Queue every picture the decoder has ready, each with its access unit's arrival.
	fn receive(&mut self) -> Result<(), Error> {
		while let Some(picture) = self.decoder.receive()? {
			// A frame with no time has no picture to match an arrival to.
			let arrival = picture.timestamp.as_micros().ok().and_then(|at| {
				// A timestamp queued twice is ambiguous: the picture may belong to either access
				// unit, so it reports none rather than a guess.
				let index = {
					let mut matches = self
						.arrivals
						.iter()
						.enumerate()
						.filter(|(_, (timestamp, _))| *timestamp == at);
					matches
						.next()
						.filter(|_| matches.next().is_none())
						.map(|(index, _)| index)?
				};
				let (_, arrived) = self.arrivals.remove(index)?;
				// An access unit fed before this one at an earlier time is a picture the
				// decoder already returned or dropped, whichever order it returns them in.
				let mut position = 0;
				self.arrivals.retain(|(timestamp, _)| {
					position += 1;
					position > index || *timestamp > at
				});
				Some(arrived)
			});
			self.pending.push_back((Read::Frame(picture), arrival));
		}
		Ok(())
	}

	/// Queue every picture the decoder still holds. A flush that fails still
	/// queues what it readied, so a later read hands those pictures over.
	async fn drain(&mut self) -> Result<(), Error> {
		let flushed = self.decoder.flush().await;
		let received = self.receive();
		// Whatever the flush did not return never comes back.
		self.arrivals.clear();
		flushed.and(received)
	}
}

#[cfg(test)]
mod test;
