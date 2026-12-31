//! Every catalog update of a span, for reading recorded media under the config it was published with.

use std::ops::Range;
use std::task::{Poll, ready};

use moq_net::{Timestamp, track};

use super::CatalogFormat;
use super::hang::{Catalog, CatalogExt};

/// Reads the catalog updates in force over a span of the broadcast's timeline, oldest first.
///
/// Where [`Consumer`](super::Consumer) reads only the newest catalog, this starts at the one in
/// force where the span does and yields each update after it, so recorded media can be read under
/// the config it was published with. It ends with the updates published when it subscribed, never
/// waiting for a later one. As there, an update that can't be read or parsed is passed over with a
/// warning, leaving the one before it in force. A track that fails before it ends fails it.
///
/// A scale-less catalog track (`Info::timescale == None`) carries no media timeline to place a span
/// on, so the span is ignored: only the newest snapshot is read, then the history ends. When that
/// one can't be read, it yields none.
pub struct History<E: CatalogExt = ()> {
	base: moq_net::Path,
	format: CatalogFormat,
	state: State,
	_ext: std::marker::PhantomData<E>,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one per history read, and the reading variant is the working state"
)]
enum State {
	Failed(crate::Error),
	/// Waiting for the timescale the span is asked in.
	Info {
		track: track::Consumer,
		info: track::Resolving,
		span: Range<Option<Timestamp>>,
	},
	Subscribing(Seek, track::Subscribing),
	Reading {
		/// Until an update is read.
		seek: Option<Seek>,
		track: track::Ordered,
		/// The newest group when it subscribed.
		largest: Option<u64>,
		/// The newest group read.
		last: Option<u64>,
		group: Option<moq_net::group::Consumer>,
	},
	SubscribingNewest(track::Subscribing),
	/// Reading only the newest update, as a scale-less track has no timeline.
	Newest(Newest),
	Done,
}

/// Looks for the update in force at the span's start, further back when that one can't be read.
struct Seek {
	track: track::Consumer,
	/// The span, whose start is `None` for the oldest update.
	start: Option<u64>,
	end: Option<u64>,
	/// Where to subscribe from, at or before `start`.
	at: Option<u64>,
	/// How much further back the next step goes.
	back: u64,
}

impl Seek {
	fn subscribe(self) -> State {
		let start = self.at.map_or(track::Start::Oldest, track::Start::Time);
		let range = track::Range::from(start)
			.with_end(self.end)
			.with_order(track::Order::Ascending)
			.with_priority(hang::catalog::PRIORITY.catalog);
		let subscription = track::Subscription::default().with_ranges([range]);
		let subscribing = self.track.subscribe(subscription).into_inner();
		State::Subscribing(self, subscribing)
	}

	/// Whether the first update read, or `None` for none, leaves an older one to look for.
	fn is_short(&self, first: Option<u64>) -> bool {
		self.at.is_some() && first.is_none_or(|first| Some(first) > self.start)
	}

	/// Subscribe from further back, doubling so a long recording takes few steps.
	fn step(mut self) -> State {
		self.at = (self.at.and_then(|at| at.checked_sub(self.back))).filter(|at| *at > 0);
		self.back = self.back.saturating_mul(2);
		self.subscribe()
	}
}

/// What reading a group's one frame came to.
type Snapshot = moq_net::Result<Option<moq_net::frame::Frame>>;

/// Reads the newest snapshot of a scale-less track, passing over whatever lies below it.
struct Newest {
	track: track::Ordered,
	/// The newest group when it subscribed.
	largest: Option<u64>,
	/// The newest group handed out or given up on.
	passed: Option<u64>,
	/// The newest group handed out, until it is read.
	group: Option<moq_net::group::Consumer>,
	/// The snapshot was read, leaving only how the track ended.
	read: bool,
}

impl Newest {
	fn subscribe(track: &track::Consumer) -> State {
		let range = track::Range::from(track::Start::LATEST).with_priority(hang::catalog::PRIORITY.catalog);
		let subscription = track::Subscription::default().with_ranges([range]);
		State::SubscribingNewest(track.subscribe(subscription).into_inner())
	}

	fn new(track: track::Ordered) -> Self {
		Self {
			track,
			largest: None,
			passed: None,
			group: None,
			read: false,
		}
	}

	/// The newest group's start and frame, or `None` once it was read or the track holds none.
	fn poll_read(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<(u64, Snapshot)>>> {
		if self.largest.is_none()
			&& let Poll::Ready(Some(position)) = self.track.poll_largest(waiter)
		{
			self.largest = Some(position.group);
		}
		loop {
			match self.track.poll_next_item(waiter) {
				Poll::Ready(Ok(Some(track::Item::Group(group)))) => {
					self.passed = self.passed.max(Some(group.start));
					if !self.read {
						self.group = Some(group);
					}
				}
				Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => {
					self.passed = self.passed.max(range.end.checked_sub(1));
				}
				Poll::Ready(Ok(Some(_))) => {}
				Poll::Ready(Ok(None)) => break,
				// The snapshot held goes out first, and the next read runs into the failure again.
				Poll::Ready(Err(_)) if self.group.is_some() => break,
				Poll::Ready(Err(err)) => {
					check_finished(&mut self.track, err, waiter)?;
					break;
				}
				// Whatever comes next was published since.
				Poll::Pending if self.read || (self.largest.is_some() && self.passed >= self.largest) => break,
				Poll::Pending => return Poll::Pending,
			}
		}
		let Some(group) = &mut self.group else {
			return Poll::Ready(Ok(None));
		};
		let start = group.start;
		let frame = ready!(group.poll_read_frame(waiter));
		self.group = None;
		self.read = true;
		Poll::Ready(Ok(Some((start, frame))))
	}
}

/// Fail with `err` unless the track finished: one that did hands over every group it can before
/// saying it lacks some.
fn check_finished(track: &mut track::Ordered, err: moq_net::Error, waiter: &kio::Waiter) -> crate::Result<()> {
	match track.poll_finished(waiter) {
		Poll::Ready(Ok(_)) => {
			tracing::warn!(%err, "reading a catalog's history without the updates that can't be read");
			Ok(())
		}
		_ => Err(err.into()),
	}
}

/// The snapshot group `start` carries, or `None` with a warning when it can't be read.
fn decode<E: CatalogExt>(
	format: CatalogFormat,
	base: &moq_net::Path,
	start: u64,
	frame: Snapshot,
) -> Option<moq_json::Timed<Catalog<E>>> {
	let update = frame.map_err(crate::Error::from).and_then(|frame| {
		let Some(frame) = frame else {
			return Ok(None);
		};
		let catalog = match format {
			CatalogFormat::Hang => Catalog::from_slice(&frame.payload)?,
			CatalogFormat::Msf => super::msf::decode(&frame.payload, base)?.0,
		};
		Ok(Some(moq_json::Timed::new(catalog, frame.timestamp)))
	});
	update.unwrap_or_else(|err: crate::Error| {
		tracing::warn!(update = start, %err, "skipping a catalog update that can't be read");
		None
	})
}

impl<E: CatalogExt> History<E> {
	/// Read the catalog track advertised by `format` from the update in force at `span.start`, or
	/// the oldest without one, through the one in force at `span.end`, or the newest without one.
	/// An update that can't be read is left out. When that is the first, reading starts further back.
	///
	/// A scale-less catalog track (`Info::timescale == None`) has no timeline, so `span` is ignored
	/// and only its newest update is read.
	pub fn new(
		broadcast: &moq_net::broadcast::Consumer,
		format: CatalogFormat,
		span: Range<Option<Timestamp>>,
	) -> Self {
		let state = match broadcast.track(format.track()) {
			Ok(track) => State::Info {
				info: track.info().into_inner(),
				track,
				span,
			},
			Err(err) => State::Failed(err.into()),
		};
		Self {
			base: broadcast.info().path.clone(),
			format,
			state,
			_ext: std::marker::PhantomData,
		}
	}

	/// The next update and the timestamp it takes effect at, or `None` once the span is read.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<E>>>>> {
		loop {
			match &mut self.state {
				State::Failed(err) => return Poll::Ready(Err(err.clone())),
				State::Done => return Poll::Ready(Ok(None)),
				State::Info { track, info, span } => {
					let Some(scale) = ready!(info.poll_ok(waiter))?.timescale else {
						self.state = Newest::subscribe(track);
						continue;
					};
					let at = |time: Option<Timestamp>| Some(time?.convert(scale).ok()?.value());
					let start = at(span.start).filter(|at| *at > 0);
					let seek = Seek {
						track: track.clone(),
						start,
						end: at(span.end),
						at: start,
						// A second.
						back: u64::from(scale),
					};
					self.state = seek.subscribe();
				}
				State::SubscribingNewest(subscribing) => {
					let track = ready!(subscribing.poll_ok(waiter))?.ordered();
					self.state = State::Newest(Newest::new(track));
				}
				State::Newest(newest) => {
					let Some((start, frame)) = ready!(newest.poll_read(waiter))? else {
						self.state = State::Done;
						continue;
					};
					if let Some(update) = decode(self.format, &self.base, start, frame) {
						return Poll::Ready(Ok(Some(update)));
					}
				}
				State::Subscribing(_, subscribing) => {
					let track = ready!(subscribing.poll_ok(waiter))?.ordered();
					let State::Subscribing(seek, _) = std::mem::replace(&mut self.state, State::Done) else {
						unreachable!("subscribing");
					};
					self.state = State::Reading {
						seek: Some(seek),
						track,
						largest: None,
						last: None,
						group: None,
					};
				}
				State::Reading {
					seek,
					track,
					largest,
					last,
					group,
				} => {
					if largest.is_none()
						&& let Poll::Ready(Some(position)) = track.poll_largest(waiter)
					{
						*largest = Some(position.group);
					}
					let Some(reading) = group else {
						let next = match largest.is_some() && *last >= *largest {
							// Whatever comes next was published since.
							true => Poll::Ready(Ok(None)),
							false => track.poll_next_item(waiter),
						};
						match next {
							Poll::Ready(Ok(Some(track::Item::Group(next)))) => {
								*group = Some(next);
								continue;
							}
							Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => {
								*last = (*last).max(range.end.checked_sub(1));
								continue;
							}
							Poll::Ready(Ok(Some(_))) => continue,
							Poll::Ready(Ok(None)) => {}
							Poll::Ready(Err(err)) => check_finished(track, err, waiter)?,
							Poll::Pending => return Poll::Pending,
						}
						self.state = match seek.take() {
							Some(seek) if seek.is_short(None) => seek.step(),
							_ => State::Done,
						};
						continue;
					};
					// Each group is one snapshot.
					let start = reading.start;
					let frame = ready!(reading.poll_read_frame(waiter));
					*group = None;
					*last = Some(start);
					if let Some(update) = decode(self.format, &self.base, start, frame) {
						if let Some(seek) = seek.take()
							&& seek.is_short(Some(start))
						{
							self.state = seek.step();
							continue;
						}
						return Poll::Ready(Ok(Some(update)));
					}
				}
			}
		}
	}
}

#[cfg(test)]
mod test;
