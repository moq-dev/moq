//! Unified catalog consumer.
//!
//! Subscribes to whichever catalog track ([`hang`] or [`msf`]) the broadcast
//! advertises and yields [`Catalog<E>`](super::hang::Catalog) snapshots, each with the timestamp
//! it takes effect at, so callers and exporters only deal with one shape.

use std::task::{Poll, ready};

use super::hang::{Catalog, CatalogExt};
use super::{CatalogFormat, Stream};

/// A catalog stream sourced from a [`moq_net::broadcast::Consumer`].
///
/// Both encodings emit [`Catalog<E>`](super::hang::Catalog), extension included:
/// MSF carries the same root sections as the hang catalog. Wrap with
/// [`Select`](super::Select) to narrow the rendition set before handing the
/// stream to an exporter.
///
/// Reaching EOF releases the subscription and decoder while retaining its format.
///
/// Drive it through the [`Stream`] trait; its encoding and ended state stay private.
///
/// ```compile_fail
/// use moq_mux::catalog::{CatalogFormat, Consumer};
/// let consumer = Consumer::<()>::Closed(CatalogFormat::Hang);
/// ```
pub struct Consumer<E: CatalogExt = ()> {
	inner: State<E>,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one per catalog subscription, and the live variant is the working state; it is only large when a workspace build unifies extra features"
)]
enum State<E: CatalogExt> {
	Hang(super::hang::Consumer<E>),
	Msf(super::msf::Consumer<E>),
	Closed(CatalogFormat),
}

impl<E: CatalogExt> Consumer<E> {
	pub(crate) fn mpeg2ts(&self) -> &[moq_msf::Track] {
		match &self.inner {
			State::Msf(consumer) => consumer.mpeg2ts(),
			_ => &[],
		}
	}

	pub(crate) fn format(&self) -> CatalogFormat {
		match &self.inner {
			State::Hang(_) => CatalogFormat::Hang,
			State::Msf(_) => CatalogFormat::Msf,
			State::Closed(format) => *format,
		}
	}

	/// Subscribe to the catalog track advertised by `format`.
	pub async fn new(broadcast: &moq_net::broadcast::Consumer, format: CatalogFormat) -> Result<Self, crate::Error> {
		let mut subscribing = Subscribing::new(broadcast, format);
		kio::wait(|waiter| subscribing.poll_ok(waiter)).await
	}

	/// Subscribe to the catalog track advertised by `format` from its oldest snapshot, yielding
	/// every one in order rather than only the newest.
	///
	/// For an export without a max delay, which applies each snapshot as its media reaches it. A
	/// scale-less catalog track (`Info::timescale == None`) carries no media timeline, so it applies
	/// snapshots on arrival and reads only the newest one.
	pub async fn history(
		broadcast: &moq_net::broadcast::Consumer,
		format: CatalogFormat,
	) -> Result<Self, crate::Error> {
		let mut subscribing = Subscribing::history(broadcast, format);
		kio::wait(|waiter| subscribing.poll_ok(waiter)).await
	}
}

/// A catalog subscription awaiting its track: [`Consumer::new`] for a caller that polls.
pub struct Subscribing<E: CatalogExt> {
	pending: Pending<E>,
}

/// Which snapshots a catalog subscription reads.
#[derive(Clone, Copy)]
enum Reads {
	/// The newest alone, each superseding the last.
	Newest,
	/// Every one, from the oldest.
	History,
}

enum Pending<E: CatalogExt> {
	/// The hang consumer subscribes itself and resolves on that subscription, so a refused
	/// catalog fails here as it does for MSF.
	Hang(Box<super::hang::Consumer<E>>),
	Msf {
		subscribing: moq_net::track::Subscribing,
		reads: Reads,
	},
	Failed(crate::Error),
	/// Resolved: the consumer was handed out.
	Done,
}

impl<E: CatalogExt> Subscribing<E> {
	/// Subscribe to the catalog track advertised by `format`.
	pub fn new(broadcast: &moq_net::broadcast::Consumer, format: CatalogFormat) -> Self {
		Self::open(broadcast, format, Reads::Newest)
	}

	/// Subscribe to the catalog track advertised by `format` from its oldest snapshot; see
	/// [`Consumer::history`].
	pub fn history(broadcast: &moq_net::broadcast::Consumer, format: CatalogFormat) -> Self {
		Self::open(broadcast, format, Reads::History)
	}

	fn open(broadcast: &moq_net::broadcast::Consumer, format: CatalogFormat, reads: Reads) -> Self {
		match broadcast.track(format.track()) {
			Ok(track) => Self::track(track, format, reads),
			Err(err) => Self {
				pending: Pending::Failed(err.into()),
			},
		}
	}

	/// Subscribe to `track`, the catalog track `format` names.
	fn track(track: moq_net::track::Consumer, format: CatalogFormat, reads: Reads) -> Self {
		let pending = match (format, reads) {
			(CatalogFormat::Hang, Reads::Newest) => Pending::Hang(Box::new(super::hang::Consumer::new(track))),
			(CatalogFormat::Hang, Reads::History) => Pending::Hang(Box::new(super::hang::Consumer::history(track))),
			(CatalogFormat::Msf, reads) => {
				let subscription = match reads {
					Reads::Newest => None,
					Reads::History => Some(super::msf::history_subscription()),
				};
				Pending::Msf {
					subscribing: track.subscribe(subscription).into_inner(),
					reads,
				}
			}
		};
		Self { pending }
	}

	/// The catalog consumer, once the track subscription is confirmed.
	///
	/// Resolves once, like a future: polling again after it returns the consumer panics.
	pub fn poll_ok(&mut self, waiter: &kio::Waiter) -> Poll<Result<Consumer<E>, crate::Error>> {
		match &mut self.pending {
			Pending::Hang(consumer) => ready!(consumer.poll_info(waiter))?,
			Pending::Msf { subscribing, reads } => {
				let track = ready!(subscribing.poll_ok(waiter))?;
				let inner = State::Msf(match reads {
					Reads::Newest => super::msf::Consumer::new(track),
					Reads::History => super::msf::Consumer::history(track),
				});
				self.pending = Pending::Done;
				return Poll::Ready(Ok(Consumer { inner }));
			}
			Pending::Failed(err) => return Poll::Ready(Err(err.clone())),
			#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
			Pending::Done => panic!("catalog subscription polled after it resolved"),
		};
		let Pending::Hang(consumer) = std::mem::replace(&mut self.pending, Pending::Done) else {
			unreachable!("resolved the hang subscription above");
		};
		Poll::Ready(Ok(Consumer {
			inner: State::Hang(*consumer),
		}))
	}
}

impl<E: CatalogExt> kio::Task for Subscribing<E> {
	type Output = Result<Consumer<E>, crate::Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

impl<E: CatalogExt> Consumer<E> {
	/// Read `track` as a hang catalog, without waiting for its subscription: a refused
	/// subscription surfaces on the first read.
	pub fn hang(track: moq_net::track::Consumer) -> Self {
		Self {
			inner: State::Hang(super::hang::Consumer::new(track)),
		}
	}

	/// Read `track` as a hang catalog from its oldest snapshot, as [`Self::hang`] otherwise does.
	pub fn hang_history(track: moq_net::track::Consumer) -> Self {
		Self {
			inner: State::Hang(super::hang::Consumer::history(track)),
		}
	}
}

impl<E: CatalogExt> Stream for Consumer<E> {
	type Ext = E;

	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<E>>>>> {
		let next = match &mut self.inner {
			State::Hang(consumer) => consumer.poll_next(waiter),
			State::Msf(consumer) => consumer.poll_next(waiter),
			State::Closed(_) => return Poll::Ready(Ok(None)),
		};
		if matches!(&next, Poll::Ready(Ok(None))) {
			// A follower still needs the format, but no ended subscription or decoder.
			self.inner = State::Closed(self.format());
		}
		next
	}

	fn poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match &mut self.inner {
			State::Hang(consumer) => consumer.poll_caught_up(waiter),
			State::Msf(consumer) => consumer.poll_caught_up(waiter),
			State::Closed(_) => Poll::Ready(()),
		}
	}
}

#[cfg(test)]
mod test;
