//! Unified catalog consumer.
//!
//! Subscribes to whichever catalog track ([`hang`] or [`msf`]) the broadcast
//! advertises and yields [`Catalog<E>`](super::hang::Catalog) snapshots, each with the timestamp
//! it takes effect at, so callers and exporters only deal with one shape.

use std::task::{Poll, ready};
use std::time::Duration;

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
	/// Reading MSF because hang was refused, while hang is asked again: see
	/// [`Subscribing::hang_or_msf`].
	Fallback {
		msf: super::msf::Consumer<E>,
		hang: Retry<E>,
	},
	Closed(CatalogFormat),
}

impl<E: CatalogExt> Consumer<E> {
	pub(crate) fn mpeg2ts(&self) -> &[moq_msf::Track] {
		match &self.inner {
			State::Msf(consumer) | State::Fallback { msf: consumer, .. } => consumer.mpeg2ts(),
			_ => &[],
		}
	}

	pub(crate) fn format(&self) -> CatalogFormat {
		match &self.inner {
			State::Hang(_) => CatalogFormat::Hang,
			State::Msf(_) | State::Fallback { .. } => CatalogFormat::Msf,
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

/// How soon a broadcast read from MSF is asked for its hang catalog again, at first and at most.
const HANG_RETRY_MIN: Duration = Duration::from_secs(1);
const HANG_RETRY_MAX: Duration = Duration::from_secs(30);

/// A catalog subscription awaiting its track: [`Consumer::new`] for a caller that polls.
pub struct Subscribing<E: CatalogExt> {
	pending: Pending<E>,
	skip_unsupported_text: bool,
}

enum Pending<E: CatalogExt> {
	/// The hang consumer subscribes itself and resolves on that subscription, so a refused
	/// catalog fails here as it does for MSF.
	Hang(Box<super::hang::Consumer<E>>),
	Msf(moq_net::track::Subscribing),
	/// Both asked at once; see [`Subscribing::hang_or_msf`].
	Either(Box<Either<E>>),
	Failed(crate::Error),
	/// Resolved: the consumer was handed out.
	Done,
}

/// Both catalogs asked at once.
struct Either<E: CatalogExt> {
	broadcast: moq_net::broadcast::Consumer,
	/// `Err` once hang was refused.
	hang: Result<super::hang::Consumer<E>, crate::Error>,
	msf: Answer,
}

/// The MSF subscription of [`Either`].
enum Answer {
	Asking(moq_net::track::Subscribing),
	Ready(Box<moq_net::track::Subscriber>),
	Refused,
}

impl<E: CatalogExt> Subscribing<E> {
	/// Subscribe to the catalog track advertised by `format`.
	pub fn new(broadcast: &moq_net::broadcast::Consumer, format: CatalogFormat) -> Self {
		match broadcast.track(format.track()) {
			Ok(track) => Self::track(track, format),
			Err(err) => Self::failed(err.into()),
		}
	}

	/// Subscribe to the broadcast's hang catalog, or to its MSF catalog when hang is refused.
	///
	/// Both are asked at once, so a broadcast with only MSF costs no extra round trip. Hang wins
	/// whenever it answers. Once it is refused, the subscription resolves to whatever MSF
	/// answers, and fails with hang's refusal if MSF is refused too.
	///
	/// A consumer reading MSF keeps asking for hang, at most every 30 s, and switches to it once
	/// it answers: a refusal may only mean the hang catalog did not exist yet. Its next catalog
	/// is then hang's, with the sections MSF does not carry, such as `sync` and `include`.
	pub fn hang_or_msf(broadcast: &moq_net::broadcast::Consumer) -> Self {
		let hang = broadcast
			.track(CatalogFormat::Hang.track())
			.map(super::hang::Consumer::new)
			.map_err(crate::Error::from);
		let msf = match broadcast.track(CatalogFormat::Msf.track()) {
			Ok(track) => Answer::Asking(track.subscribe(None).into_inner()),
			Err(_) => Answer::Refused,
		};
		Self {
			pending: Pending::Either(Box::new(Either {
				broadcast: broadcast.clone(),
				hang,
				msf,
			})),
			skip_unsupported_text: false,
		}
	}

	fn failed(err: crate::Error) -> Self {
		Self {
			pending: Pending::Failed(err),
			skip_unsupported_text: false,
		}
	}

	/// Whether to leave out a text track of an MSF catalog whose packaging cannot be carried,
	/// with a warning, where the default fails the catalog; as
	/// `msf::Consumer::skip_unsupported_text`.
	pub fn skip_unsupported_text(mut self, skip: bool) -> Self {
		self.skip_unsupported_text = skip;
		self
	}

	/// Subscribe to `track`, the catalog track `format` names.
	fn track(track: moq_net::track::Consumer, format: CatalogFormat) -> Self {
		let pending = match format {
			CatalogFormat::Hang => Pending::Hang(Box::new(super::hang::Consumer::new(track))),
			CatalogFormat::Msf => Pending::Msf(track.subscribe(None).into_inner()),
		};
		Self {
			pending,
			skip_unsupported_text: false,
		}
	}

	fn msf(&self, track: moq_net::track::Subscriber) -> super::msf::Consumer<E> {
		super::msf::Consumer::new(track).skip_unsupported_text(self.skip_unsupported_text)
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
				let inner = State::Msf(self.msf(track));
				return Poll::Ready(Ok(Consumer { inner }));
			}
			Pending::Either(_) => return self.poll_either(waiter),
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

	fn poll_either(&mut self, waiter: &kio::Waiter) -> Poll<Result<Consumer<E>, crate::Error>> {
		let Pending::Either(either) = &mut self.pending else {
			unreachable!("polled as both");
		};
		if let Answer::Asking(asking) = &mut either.msf
			&& let Poll::Ready(answer) = asking.poll_ok(waiter)
		{
			either.msf = answer.map_or(Answer::Refused, |track| Answer::Ready(Box::new(track)));
		}
		if let Ok(consumer) = &mut either.hang {
			match ready!(consumer.poll_info(waiter)) {
				Ok(_) => {}
				Err(refused) => either.hang = Err(refused),
			}
		}
		if matches!(either.msf, Answer::Asking(_)) && either.hang.is_err() {
			return Poll::Pending;
		}
		let Pending::Either(either) = std::mem::replace(&mut self.pending, Pending::Done) else {
			unreachable!("polled as both");
		};
		let Either { broadcast, hang, msf } = *either;
		let inner = match (hang, msf) {
			(Ok(consumer), _) => State::Hang(consumer),
			(Err(refused), Answer::Refused) => return Poll::Ready(Err(refused)),
			(Err(_), Answer::Ready(track)) => State::Fallback {
				msf: self.msf(*track),
				hang: Retry::new(broadcast),
			},
			(Err(_), Answer::Asking(_)) => unreachable!("waits for MSF above"),
		};
		Poll::Ready(Ok(Consumer { inner }))
	}
}

/// The hang catalog asked again while a broadcast is read from MSF, with a backoff between
/// refusals.
struct Retry<E: CatalogExt> {
	broadcast: moq_net::broadcast::Consumer,
	delay: Duration,
	state: Retrying<E>,
}

enum Retrying<E: CatalogExt> {
	Waiting(Box<kio::clock::Sleep>),
	Asking(Box<super::hang::Consumer<E>>),
}

impl<E: CatalogExt> Retry<E> {
	/// Hang was just refused: ask again after the first delay.
	fn new(broadcast: moq_net::broadcast::Consumer) -> Self {
		Self {
			broadcast,
			delay: HANG_RETRY_MIN,
			state: Retrying::Waiting(Box::new(kio::clock::sleep(HANG_RETRY_MIN))),
		}
	}

	/// The hang consumer, once hang answers.
	fn poll_ready(&mut self, waiter: &kio::Waiter) -> Poll<super::hang::Consumer<E>> {
		loop {
			match &mut self.state {
				Retrying::Waiting(sleep) => {
					ready!(waiter.poll_future(std::pin::Pin::new(&mut **sleep)));
					self.state = match self.broadcast.track(CatalogFormat::Hang.track()) {
						Ok(track) => Retrying::Asking(Box::new(super::hang::Consumer::new(track))),
						Err(_) => self.wait(),
					};
				}
				Retrying::Asking(consumer) => match ready!(consumer.poll_info(waiter)) {
					Ok(_) => {
						let next = self.wait();
						let Retrying::Asking(consumer) = std::mem::replace(&mut self.state, next) else {
							unreachable!("asking above");
						};
						return Poll::Ready(*consumer);
					}
					Err(_) => self.state = self.wait(),
				},
			}
		}
	}

	/// Wait the next delay, doubled after each refusal up to [`HANG_RETRY_MAX`].
	fn wait(&mut self) -> Retrying<E> {
		self.delay = (self.delay * 2).min(HANG_RETRY_MAX);
		Retrying::Waiting(Box::new(kio::clock::sleep(self.delay)))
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
		if let State::Fallback { hang, .. } = &mut self.inner
			&& let Poll::Ready(consumer) = hang.poll_ready(waiter)
		{
			tracing::info!("hang catalog answered; reading it instead of MSF");
			self.inner = State::Hang(consumer);
		}
		let next = match &mut self.inner {
			State::Hang(consumer) => consumer.poll_next(waiter),
			State::Msf(consumer) | State::Fallback { msf: consumer, .. } => consumer.poll_next(waiter),
			State::Closed(_) => return Poll::Ready(Ok(None)),
		};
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
	/// A broadcast with only MSF is read from MSF for as long as hang stays refused, however
	/// often hang is asked again.
	#[tokio::test(start_paused = true)]
	async fn hang_or_msf_keeps_reading_msf_while_hang_is_refused() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(moq_msf::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		let catalog = |name: &str, at: u64| {
			let json = format!(
				r#"{{"version":"draft-01","tracks":[{{"name":"{name}","packaging":"loc","role":"audio","codec":"opus","samplerate":48000,"channelConfig":"2"}}]}}"#
			);
			moq_net::frame::Frame::new(moq_net::Timestamp::from_millis(at).unwrap(), bytes::Bytes::from(json))
		};
		let _first = track.append_group(catalog("a", 0)).unwrap();
		let subscribing = Subscribing::<()>::hang_or_msf(&broadcast.consume());
		let mut consumer = kio::wait({
			let mut subscribing = subscribing;
			move |waiter| subscribing.poll_ok(waiter)
		})
		.await
		.unwrap();
		assert_eq!(consumer.format(), CatalogFormat::Msf);
		assert!(
			consumer
				.next()
				.await
				.unwrap()
				.unwrap()
				.value
				.audio
				.renditions
				.contains_key("a")
		);

		// Several refused retries later, MSF is still what is read.
		kio::clock::sleep(std::time::Duration::from_secs(120)).await;
		let _second = track.append_group(catalog("b", 120_000)).unwrap();
		let next = consumer.next().await.unwrap().unwrap();
		assert!(next.value.audio.renditions.contains_key("b"));
		assert_eq!(consumer.format(), CatalogFormat::Msf);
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
