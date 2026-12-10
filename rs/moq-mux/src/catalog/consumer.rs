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

#[allow(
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
	#[cfg(feature = "async")]
	pub async fn new(broadcast: &moq_net::broadcast::Consumer, format: CatalogFormat) -> Result<Self, crate::Error> {
		let mut subscribing = Subscribing::new(broadcast, format);
		kio::wait(|waiter| subscribing.poll_ok(waiter)).await
	}
}

/// A catalog subscription awaiting its track: [`Consumer::new`] for a caller that polls.
pub struct Subscribing<E: CatalogExt> {
	pending: Pending<E>,
}

enum Pending<E: CatalogExt> {
	/// The hang consumer subscribes itself and resolves on that subscription, so a refused
	/// catalog fails here as it does for MSF.
	Hang(Box<super::hang::Consumer<E>>),
	Msf(moq_net::track::Subscribing),
	Failed(crate::Error),
	/// Resolved: the consumer was handed out.
	Done,
}

impl<E: CatalogExt> Subscribing<E> {
	/// Subscribe to the catalog track advertised by `format`.
	pub fn new(broadcast: &moq_net::broadcast::Consumer, format: CatalogFormat) -> Self {
		match broadcast.track(format.track()) {
			Ok(track) => Self::track(track, format),
			Err(err) => Self {
				pending: Pending::Failed(err.into()),
			},
		}
	}

	/// Subscribe to `track`, the catalog track `format` names.
	fn track(track: moq_net::track::Consumer, format: CatalogFormat) -> Self {
		let pending = match format {
			CatalogFormat::Hang => Pending::Hang(Box::new(super::hang::Consumer::new(track))),
			CatalogFormat::Msf => Pending::Msf(track.subscribe(None).into_inner()),
		};
		Self { pending }
	}

	/// The catalog consumer, once the track subscription is confirmed.
	///
	/// Resolves once, like a future: polling again after it returns the consumer panics.
	pub fn poll_ok(&mut self, waiter: &kio::Waiter) -> Poll<Result<Consumer<E>, crate::Error>> {
		match &mut self.pending {
			Pending::Hang(consumer) => ready!(consumer.poll_info(waiter))?,
			Pending::Msf(subscribing) => {
				let track = ready!(subscribing.poll_ok(waiter))?;
				self.pending = Pending::Done;
				let inner = State::Msf(super::msf::Consumer::new(track));
				return Poll::Ready(Ok(Consumer { inner }));
			}
			Pending::Failed(err) => return Poll::Ready(Err(err.clone())),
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
}

impl<E: CatalogExt> Stream for Consumer<E> {
	type Ext = E;

	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<E>>>>> {
		self.poll_tracks(waiter, false)
	}
}

impl<E: CatalogExt> Consumer<E> {
	/// Read an audio/video snapshot, keeping catalog extensions and includes. MSF
	/// tracks outside these roles need no container conversion. Selected renditions
	/// still undergo the normal validation, including CMAF initialization data.
	pub fn poll_audio_video(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<E>>>>> {
		self.poll_tracks(waiter, true)
	}

	fn poll_tracks(
		&mut self,
		waiter: &kio::Waiter,
		audio_video: bool,
	) -> Poll<crate::Result<Option<moq_json::Timed<Catalog<E>>>>> {
		let mut next = match &mut self.inner {
			State::Hang(consumer) => consumer.poll_next(waiter),
			State::Msf(consumer) => consumer.poll_next_tracks(waiter, audio_video),
			State::Closed(_) => return Poll::Ready(Ok(None)),
		};
		if audio_video && let Poll::Ready(Ok(Some(snapshot))) = &mut next {
			snapshot.value.text.renditions.clear();
		}
		if matches!(&next, Poll::Ready(Ok(None))) {
			// A follower still needs the format, but no ended subscription or decoder.
			self.inner = State::Closed(self.format());
		}
		next
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test(start_paused = true)]
	async fn eof_releases_each_catalog_subscription() {
		for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
			let name = match format {
				CatalogFormat::Hang => hang::Catalog::DEFAULT_NAME,
				CatalogFormat::Msf => moq_msf::DEFAULT_NAME,
			};
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast
				.create_track(name, hang::Catalog::default_track_info())
				.unwrap();
			let mut consumer = Consumer::<()>::new(&broadcast.consume(), format).await.unwrap();
			assert!(track.subscription().is_some(), "{format:?}: subscribed");
			drop(track.clone().finish().unwrap());
			assert!(consumer.next().await.unwrap().is_none());
			assert!(
				track.subscription().is_none(),
				"{format:?}: EOF must release its subscriber"
			);
			assert_eq!(consumer.format(), format);
			assert!(consumer.next().await.unwrap().is_none());
		}
	}
	/// Either encoding yields a snapshot at the timestamp the producer stamped it with.
	#[tokio::test(start_paused = true)]
	async fn each_format_yields_the_publish_timestamp() {
		for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let mut producer = super::super::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
			let mut consumer = Consumer::<()>::new(&broadcast.consume(), format).await.unwrap();

			let at = moq_net::Timestamp::from_millis(60_000).unwrap();
			producer
				.mutate(
					|catalog| {
						let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
						catalog.audio.renditions.insert("a".to_string(), config);
					},
					at,
				)
				.unwrap();

			let next = consumer.next().await.unwrap().expect("a snapshot");
			assert_eq!(next.at, at, "{format:?}");
			assert!(next.value.audio.renditions.contains_key("a"), "{format:?}");
		}
	}
}
