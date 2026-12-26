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

impl<E: CatalogExt> History<E> {
	/// Read the catalog track advertised by `format` from the update in force at `span.start`, or
	/// the oldest without one, through the one in force at `span.end`, or the newest without one.
	/// An update that can't be read is left out. When that is the first, reading starts further back.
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
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<E>>>>> {
		loop {
			match &mut self.state {
				State::Failed(err) => return Poll::Ready(Err(err.clone())),
				State::Done => return Poll::Ready(Ok(None)),
				State::Info { track, info, span } => {
					let scale = ready!(info.poll_ok(waiter))?.timescale;
					let at = |time: Option<Timestamp>| Some(time?.convert(scale?).ok()?.value());
					let start = at(span.start).filter(|at| *at > 0);
					let seek = Seek {
						track: track.clone(),
						start,
						end: at(span.end),
						at: start,
						// A second.
						back: scale.map_or(1, u64::from),
					};
					self.state = seek.subscribe();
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
							// A finished track hands over every group it can before saying it lacks some.
							Poll::Ready(Err(err)) => match track.poll_finished(waiter) {
								Poll::Ready(Ok(_)) => {
									tracing::warn!(%err, "reading a catalog's history without the updates that can't be read");
								}
								_ => return Poll::Ready(Err(err.into())),
							},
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
					let update = frame.map_err(crate::Error::from).and_then(|frame| {
						let Some(frame) = frame else {
							return Ok(None);
						};
						let catalog = match self.format {
							CatalogFormat::Hang => Catalog::from_slice(&frame.payload)?,
							CatalogFormat::Msf => super::msf::decode(&frame.payload, &self.base)?.0,
						};
						Ok(Some(moq_json::Timed::new(catalog, frame.timestamp)))
					});
					match update {
						Ok(Some(update)) => {
							if let Some(seek) = seek.take()
								&& seek.is_short(Some(start))
							{
								self.state = seek.step();
								continue;
							}
							return Poll::Ready(Ok(Some(update)));
						}
						Ok(None) => {}
						Err(err) => {
							tracing::warn!(update = start, %err, "skipping a catalog update that can't be read")
						}
					}
				}
			}
		}
	}
}

#[cfg(test)]
mod test;
