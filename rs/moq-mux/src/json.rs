//! JSON track publish/subscribe.
//!
//! A JSON track is application data a broadcast publishes alongside its media: a chat log, a
//! telemetry feed, a status document. The catalog entry
//! ([`hang::catalog::JsonConfig`]) says how to read it, so a consumer needs the track name and
//! nothing else about the application.
//!
//! The write and read sides are shaped differently on purpose. A publisher knows its mode at
//! compile time, so [`Snapshot`] and [`Stream`] are distinct types and `append`-on-a-snapshot can't
//! be written. A consumer only learns the mode from the catalog, so there is one [`Consumer`] that
//! reads either; it exposes [`mode`](Consumer::mode) for a reader that needs to know.
//!
//! Mint a producer from the catalog:
//!
//! ```no_run
//! # use serde::{Deserialize, Serialize};
//! # #[derive(Serialize, Deserialize)]
//! # struct Message { text: String }
//! # fn example(
//! #     broadcast: &mut moq_net::broadcast::Producer,
//! #     catalog: &moq_mux::catalog::Producer,
//! # ) -> moq_mux::Result<()> {
//! // A timed track, since every write is stamped. JSON is small and repetitive, so compress it.
//! let info = moq_net::track::Info::default()
//!     .with_timescale(moq_net::Timescale::MILLI)
//!     .with_compression(moq_net::track::Compression::Deflate);
//! let track = broadcast.create_track("chat", info).ok_or(moq_net::Error::Duplicate)?;
//! let mut chat = catalog.json_stream::<Message>(track, moq_mux::json::Config::default())?;
//! chat.append(&Message { text: "hello".to_string() }, catalog.clock().now())?;
//! # Ok(())
//! # }
//! ```
//!
//! The catalog entry is written when the producer is created and removed when it drops, so a track
//! is never advertised without a publisher behind it.
//!
//! Every write takes a timestamp on the broadcast [`Clock`](crate::Clock), the epoch every track
//! in the broadcast shares, so the track must have a timescale. A value is written at that
//! timestamp as given, and the entry advertises how late values reach the transport as its
//! `jitter` and `delay`, the way a media rendition does. A capture
//! [`Instant`](kio::clock::Instant) converts with [`Clock::capture`](crate::Clock::capture) on the
//! catalog's clock:
//!
//! ```no_run
//! # fn example(
//! #     catalog: &moq_mux::catalog::Producer,
//! #     gps: &mut moq_mux::json::Stream<serde_json::Value>,
//! #     fix: serde_json::Value,
//! #     received: kio::clock::Instant,
//! # ) -> moq_mux::Result<()> {
//! let at = catalog.clock().capture(received)?;
//! gps.append(&fix, at)?;
//! # Ok(())
//! # }
//! ```
//!
//! A timestamp carried over from elsewhere, such as a source's own timestamp or the `at` of a
//! consumed [`Timed`] the value was derived from, is published unchanged too. It lines up with
//! media only on a broadcast sharing the source's clock mapping.
//!
//! Read one back off the catalog, naming it once:
//!
//! ```no_run
//! # use serde::{Deserialize, Serialize};
//! # #[derive(Serialize, Deserialize)]
//! # struct Message { text: String }
//! # async fn example(
//! #     source: &moq_mux::Source,
//! #     catalog: &moq_mux::catalog::hang::Catalog,
//! # ) -> moq_mux::Result<()> {
//! let config = catalog.json.tracks.get("chat").expect("no chat track");
//! let entry = moq_mux::catalog::Entry::new("chat", config);
//! let mut chat = entry.subscribe::<Message>(source).await?;
//! while let Some(message) = chat.next().await? {
//!     // ...
//! }
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "async")]
use std::task::{Poll, ready};

use moq_json::Timed;
use serde::Serialize;
use serde::de::DeserializeOwned;

#[cfg(feature = "async")]
use hang::catalog::Reference;
use hang::catalog::{JsonConfig, Mode};

use crate::catalog::hang::CatalogExt;
use crate::catalog::{IntoRendition, Listing, RenditionConfig};

/// A JSON track's settings: what it declares about itself beyond its mode and name, and how a
/// [`Snapshot`] encodes its frames.
///
/// Start from [`default`](Default::default) and chain the setters. The mode is not in here: it is
/// fixed by which producer you create. To list the track in an application's own catalog section
/// instead of `json`, pass that section's entry (see [`IntoRendition`]).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
	/// An optional identifier for the shape of each value, typically a JSON Schema URL.
	pub schema: Option<String>,

	/// Whether a [`Snapshot`]'s changes ride as merge-patch deltas (see
	/// [`moq_json::snapshot::Config::deltas`]). Defaults to `true`. Not written into the catalog
	/// entry: every consumer decodes the frames the same way. Ignored by a [`Stream`].
	pub deltas: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			schema: None,
			deltas: true,
		}
	}
}

impl Config {
	/// Set [`schema`](Self::schema) (a builder, since the struct is `#[non_exhaustive]`).
	pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
		self.schema = Some(schema.into());
		self
	}

	/// Set [`deltas`](Self::deltas) (a builder, since the struct is `#[non_exhaustive]`).
	pub fn with_deltas(mut self, deltas: bool) -> Self {
		self.deltas = deltas;
		self
	}
}

impl<E: CatalogExt> IntoRendition<E, JsonConfig> for Config {
	type Config = JsonConfig;

	fn into_rendition(self) -> JsonConfig {
		// The producer overwrites the mode with the one it publishes in.
		let mut entry = JsonConfig::new(Mode::Snapshot);
		entry.schema = self.schema;
		entry
	}

	fn deltas(&self) -> bool {
		self.deltas
	}
}

/// Fix `config`'s mode.
///
/// Errors on a `broadcast` reference, which would point consumers away from the track this
/// publishes, and with [`moq_net::StreamError::TimestampMismatch`] on a track without a timescale, which
/// would refuse every timestamped write.
fn prepare(track: &moq_net::track::Producer, config: &mut impl AsMut<JsonConfig>, mode: Mode) -> crate::Result<()> {
	if track.info().timescale.is_none() {
		return Err(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch).into());
	}
	let json = config.as_mut();
	if json.broadcast.is_some() {
		return Err(crate::Error::ForeignBroadcast);
	}
	json.mode = mode;
	Ok(())
}

/// Publishes a latest-value JSON track, advertised in the catalog for as long as this handle lives.
///
/// Every [`update`](Self::update) supersedes the last, so a consumer reads only the newest value.
/// For a log where every record survives, use [`Stream`].
pub struct Snapshot<T> {
	// Dropped before the track, so a handler asked for the track again finds the name free.
	listing: Listing,
	inner: moq_json::snapshot::Producer<T>,
}

impl<T: Serialize> Snapshot<T> {
	pub(crate) fn new<E: CatalogExt, C: RenditionConfig<E> + AsMut<JsonConfig>>(
		track: moq_net::track::Producer,
		rendition: crate::catalog::Rendition<E, C>,
		mut config: C,
		deltas: bool,
	) -> crate::Result<Self> {
		prepare(&track, &mut config, Mode::Snapshot)?;
		let json = moq_json::snapshot::Config::default().with_deltas(deltas);
		let inner = moq_json::snapshot::Producer::new(track, json);
		let listing = Listing::new(rendition, config)?;
		Ok(Self { inner, listing })
	}

	/// The track name, which is also the catalog key.
	pub fn name(&self) -> &str {
		self.listing.name()
	}

	/// Create a subscriber for the underlying track.
	pub fn consume(&self) -> moq_net::track::Subscriber {
		self.inner.consume()
	}

	/// A watch-only handle to whether this track has subscribers.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.inner.demand()
	}

	/// Wait for a joiner to want a fresh group, then restate the value in one; see
	/// [`moq_json::snapshot::Producer::poll_refresh`].
	///
	/// A restatement is not a new value, so it measures neither `jitter` nor `delay`.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_refresh(&self, waiter: &kio::Waiter) -> std::task::Poll<crate::Result<()>> {
		self.inner.poll_refresh(waiter).map_err(Into::into)
	}

	/// Publish a new value at `timestamp` on the broadcast clock, superseding the previous one.
	///
	/// The value is written at that timestamp and measures the entry's `jitter` and `delay`; one
	/// ahead of now measures as zero delay. An unchanged value writes nothing and measures nothing.
	pub fn update(&mut self, value: &T, timestamp: moq_net::Timestamp) -> crate::Result<()> {
		match self.inner.update(value, timestamp)? {
			Some(size) => self.listing.record(size, Some(timestamp)),
			None => Ok(()),
		}
	}

	/// Finish the track and retire its catalog entry.
	///
	/// Consumes the handle, so a write after finishing cannot be expressed. Leaving the entry
	/// advertising a closed track would only mislead a consumer that subscribed afterwards, so
	/// dropping the handle without finishing retires the entry too.
	pub fn finish(self) -> crate::Result<()> {
		// Retired along with the entry, as promised.
		drop(self.inner.finish()?);
		Ok(())
	}
}

/// Publishes an append-log JSON track, advertised in the catalog for as long as this handle lives.
///
/// Every [`append`](Self::append) is preserved and delivered in order. For a latest-value document,
/// use [`Snapshot`].
pub struct Stream<T> {
	/// Cleared when a terminal failure ends the track, which retires the catalog entry with it. An
	/// entry advertising a track that can no longer accept records only misleads a consumer that
	/// discovers it afterwards. Dropped before the track, so a handler asked for the track again
	/// finds the name free.
	listing: Option<Listing>,

	inner: moq_json::stream::Producer<T>,
	name: String,
}

impl<T: Serialize> Stream<T> {
	pub(crate) fn new<E: CatalogExt, C: RenditionConfig<E> + AsMut<JsonConfig>>(
		track: moq_net::track::Producer,
		rendition: crate::catalog::Rendition<E, C>,
		mut config: C,
	) -> crate::Result<Self> {
		prepare(&track, &mut config, Mode::Stream)?;
		let inner = moq_json::stream::Producer::new(track, moq_json::stream::Config::default());
		let listing = Listing::new(rendition, config)?;
		Ok(Self {
			inner,
			name: listing.name().to_string(),
			listing: Some(listing),
		})
	}

	/// The track name, which is also the catalog key.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// Create a subscriber for the underlying track.
	///
	/// Still hands one back once a failed write has released the log: the subscriber sees it end on
	/// its first read.
	pub fn consume(&self) -> moq_net::track::Subscriber {
		self.inner.consume()
	}

	/// A watch-only handle to whether this track has subscribers.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.inner.demand()
	}

	/// Append one record to the log at `timestamp` on the broadcast clock.
	///
	/// A record that cannot be written ends the track (see [`moq_json::stream::Producer::append`])
	/// and retires the catalog entry with it. A record refused with
	/// [`moq_net::StreamError::FrameTooLarge`] or [`moq_net::StreamError::TimestampMismatch`]
	/// leaves both intact, since nothing was written. A catalog
	/// error publishing the measured bitrate is returned after the record was written, so the track
	/// stays open and a retry would duplicate it.
	pub fn append(&mut self, value: &T, timestamp: moq_net::Timestamp) -> crate::Result<()> {
		let size = match self.inner.append(value, timestamp) {
			Ok(size) => size,
			// Refused before anything was written, so the log and its entry carry on.
			Err(
				err @ moq_json::Error::Net(
					moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge)
					| moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch),
				),
			) => {
				return Err(err.into());
			}
			Err(err) => {
				// The inner producer has already ended the track. Dropping the listing retires the
				// catalog entry: waiting for the handle to drop would keep advertising a track that
				// can no longer accept records, so a consumer discovering it now would subscribe to
				// an already-ended log.
				self.listing = None;
				return Err(err.into());
			}
		};

		match &mut self.listing {
			Some(listing) => listing.record(size, Some(timestamp)),
			None => Ok(()),
		}
	}

	/// Finish the track and retire its catalog entry.
	///
	/// Consumes the handle, so a write after finishing cannot be expressed. Leaving the entry
	/// advertising a closed track would only mislead a consumer that subscribed afterwards, so
	/// dropping the handle without finishing retires the entry too.
	pub fn finish(self) -> crate::Result<()> {
		// Retired along with the entry, as promised.
		drop(self.inner.finish()?);
		Ok(())
	}
}

/// Reads a JSON track, in whichever mode its catalog entry declares.
///
/// One type rather than one per mode: both modes hand the caller the same thing, a sequence of `T`
/// ending when the track does, so a reader writes one loop either way. What differs is loss
/// semantics, and that is a property to ask about ([`mode`](Self::mode)) rather than a fork every
/// caller pays for. A reader that genuinely requires losslessness checks the mode and bails.
pub struct Consumer<T> {
	inner: Inner<T>,
	mode: Mode,
}

/// Which moq-json consumer is doing the reading. Private: the caller sees one `Consumer`.
enum Inner<T> {
	// Boxed: the two readers differ in size by hundreds of bytes.
	Snapshot(Box<moq_json::snapshot::Consumer<T>>),
	Stream(Box<moq_json::stream::Consumer<T>>),
}

impl<T: DeserializeOwned> Consumer<T> {
	/// Subscribe to a track and read it as its catalog entry declares.
	///
	/// The escape hatch for a caller that resolved the track itself. Prefer
	/// [`Entry::subscribe`](crate::catalog::Entry::subscribe), which resolves the track (including a
	/// cross-broadcast [`broadcast`](JsonConfig::broadcast) reference) from the catalog for you.
	/// A snapshot reader subscribes itself (see [`moq_json::snapshot::Consumer::new`]); a stream
	/// waits for its subscription here.
	///
	/// Errors if the entry declares a mode this build doesn't implement, which is a track a consumer
	/// must skip rather than guess at.
	#[cfg(feature = "async")]
	pub async fn from_track(track: moq_net::track::Consumer, config: &JsonConfig) -> crate::Result<Self> {
		let mode = config.mode.clone();
		let inner = match &mode {
			Mode::Snapshot => Inner::Snapshot(Box::new(moq_json::snapshot::Consumer::new(track, Default::default()))),
			Mode::Stream => {
				let subscriber = track.subscribe(None).await?;
				Inner::Stream(Box::new(moq_json::stream::Consumer::new(
					subscriber,
					Default::default(),
				)))
			}
			other => return Err(crate::Error::UnsupportedMode(other.to_string())),
		};
		Ok(Self { inner, mode })
	}

	/// The mode the publisher chose.
	///
	/// [`Mode::Snapshot`] is lossy: a group is skipped once a newer one supersedes it. [`Mode::Stream`] preserves every record a reader keeps up with; one that falls
	/// behind a group's retained tail sees `Evicted`. Check this when the application can only
	/// work with one of them.
	pub fn mode(&self) -> &Mode {
		&self.mode
	}

	/// Get the next value, or `None` once the track ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> std::task::Poll<crate::Result<Option<Timed<T>>>> {
		let result = match &mut self.inner {
			Inner::Snapshot(consumer) => consumer.poll_next(waiter),
			Inner::Stream(consumer) => consumer.poll_next(waiter),
		};

		match result {
			std::task::Poll::Ready(value) => std::task::Poll::Ready(value.map_err(Into::into)),
			std::task::Poll::Pending => std::task::Poll::Pending,
		}
	}

	/// Skip to the newest snapshot state; stream mode returns `UnsupportedMode` rather than
	/// discard records from a lossless stream.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_latest(&mut self, waiter: &kio::Waiter) -> std::task::Poll<crate::Result<Option<Timed<T>>>> {
		match &mut self.inner {
			Inner::Snapshot(consumer) => consumer.poll_latest(waiter).map(|result| result.map_err(Into::into)),
			Inner::Stream(_) => std::task::Poll::Ready(Err(crate::Error::UnsupportedMode(self.mode.to_string()))),
		}
	}
}

impl crate::catalog::Entry<'_, JsonConfig> {
	/// Subscribe to this track and read it as the entry declares.
	///
	/// Resolves the track through `source`, so an entry whose [`broadcast`](JsonConfig::broadcast)
	/// field names a sibling broadcast is followed rather than silently read from the catalog's own.
	///
	/// Errors if the entry declares a mode this build doesn't implement.
	#[cfg(feature = "async")]
	pub async fn subscribe<T: DeserializeOwned>(&self, source: &crate::Source) -> crate::Result<Consumer<T>> {
		let binding = source.bind(self.config().broadcast.as_ref())?;
		let name = self.config().track(self.name());
		let mode = self.config().mode.clone();
		let inner = match &mode {
			Mode::Snapshot => {
				// Construct the snapshot consumer inside the opener so SUBSCRIBE is pipelined
				// immediately, without an extra TRACK_INFO round trip and without requiring `T: 'static`.
				struct Opening<T>(Option<moq_json::snapshot::Consumer<T>>);
				impl<T: DeserializeOwned> kio::Task for Opening<T> {
					type Output = crate::Result<moq_json::snapshot::Consumer<T>>;

					fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
						ready!(self.0.as_mut().expect("answers once").poll_info(waiter))?;
						Poll::Ready(Ok(self.0.take().expect("answers once")))
					}
				}
				let (_, consumer) = binding
					.open_scoped(|broadcast| {
						Ok(Opening(Some(moq_json::snapshot::Consumer::new(
							broadcast.track(name)?,
							Default::default(),
						))))
					})
					.await?;
				Inner::Snapshot(Box::new(consumer))
			}
			Mode::Stream => {
				let (_, track) = binding.subscribe(name, None).await?;
				Inner::Stream(Box::new(moq_json::stream::Consumer::new(track, Default::default())))
			}
			other => return Err(crate::Error::UnsupportedMode(other.to_string())),
		};
		Ok(Consumer { inner, mode })
	}
}

#[cfg(test)]
mod test {
	use std::task::Poll;

	use futures::FutureExt;
	use serde_json::{Value, json};

	use super::*;

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	fn catalog() -> (moq_net::broadcast::Producer, crate::catalog::Producer) {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		(broadcast, catalog)
	}

	/// Create the moq-net track a data producer publishes on, as a caller does for a media track.
	fn track(broadcast: &mut moq_net::broadcast::Producer, name: &str) -> moq_net::track::Producer {
		broadcast
			.create_track(name, timed().with_compression(moq_net::track::Compression::Deflate))
			.unwrap()
	}

	fn entry(catalog: &crate::catalog::Producer, name: &str) -> JsonConfig {
		catalog
			.snapshot()
			.json
			.tracks
			.get(name)
			.expect("missing catalog entry")
			.clone()
	}

	/// Drain every value a consumer currently has, without blocking.
	///
	/// One loop whichever mode the publisher chose, which is the point of the single `Consumer`.
	/// [`Consumer::from_track`] on an in-process track, whose subscription resolves at once.
	fn read(track: moq_net::track::Consumer, config: &JsonConfig) -> crate::Result<Consumer<Value>> {
		Consumer::from_track(track, config)
			.now_or_never()
			.expect("in-process subscription")
	}

	fn drain(mut consumer: Consumer<Value>) -> Vec<Value> {
		let waiter = kio::Waiter::noop();
		let mut out = Vec::new();
		while let Poll::Ready(Ok(Some(value))) = if consumer.mode() == &Mode::Snapshot {
			consumer.poll_latest(&waiter)
		} else {
			consumer.poll_next(&waiter)
		} {
			out.push(value.value);
		}
		out
	}

	#[test]
	fn a_stream_track_roundtrips() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let mut chat = catalog
			.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();

		// The catalog is the only thing the reader is told; the mode comes from it.
		let entry = entry(&catalog, "chat");
		let track = broadcast.consume().track("chat").unwrap();
		let consumer = read(track, &entry).unwrap();
		let expected: Vec<Value> = (0..3).map(|n| json!({ "n": n })).collect();
		for value in &expected {
			chat.append(value, catalog.clock().now()).unwrap();
		}
		chat.finish().unwrap();

		assert_eq!(consumer.mode(), &Mode::Stream);
		assert_eq!(drain(consumer), expected);
	}

	#[test]
	fn a_snapshot_track_roundtrips() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let mut status = catalog
			.json_snapshot::<Value>(track(&mut broadcast, "status"), Config::default())
			.unwrap();

		let entry = entry(&catalog, "status");
		let track = broadcast.consume().track("status").unwrap();
		let consumer = read(track, &entry).unwrap();
		status.update(&json!({ "live": false }), catalog.clock().now()).unwrap();
		status.update(&json!({ "live": true }), catalog.clock().now()).unwrap();
		status.finish().unwrap();

		// The reader only sees the newest value, which is the point of snapshot mode.
		assert_eq!(consumer.mode(), &Mode::Snapshot);
		assert_eq!(drain(consumer), vec![json!({ "live": true })]);
	}

	/// A track registered before an importer's first frame fixes the clock, so an importer starting
	/// an hour in shifts onto it: the publisher keeps stamping on the clock it started with.
	#[test]
	fn an_importer_joins_the_data_tracks_clock() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let mut status = catalog
			.json_snapshot::<Value>(track(&mut broadcast, "status"), Config::default())
			.unwrap();
		let mut chat = catalog
			.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();
		let mut subscribers = [status.consume(), chat.consume()];

		let published = catalog.snapshot().sync.clock;
		let before = catalog.clock().now();
		// The stream starts an hour in, far from the ten seconds a fresh clock reads.
		let first = catalog
			.timebase()
			.shift(moq_net::Timestamp::from_micros(3_600_000_000).unwrap())
			.unwrap();
		assert_eq!(catalog.snapshot().sync.clock, published, "the clock never moves");
		assert!(before <= first, "the importer lands at now: {before:?} {first:?}");
		status.update(&json!({ "live": true }), catalog.clock().now()).unwrap();
		chat.append(&json!({ "n": 1 }), catalog.clock().now()).unwrap();
		let after = catalog.clock().now();

		let waiter = kio::Waiter::noop();
		for subscriber in &mut subscribers {
			let mut stamps = Vec::new();
			while let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(&waiter) {
				while let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) {
					stamps.push(frame.timestamp.as_millis().unwrap());
				}
			}
			assert_eq!(stamps.len(), 1);
			assert!(
				// The track stores milliseconds.
				first.as_millis().unwrap() <= stamps[0] && stamps[0] <= after.as_millis().unwrap(),
				"{first:?} {stamps:?} {after:?}"
			);
		}
	}

	/// `deltas` reaches the encoder whatever the catalog entry, including one that is not a
	/// [`Config`]. Without deltas each value is its own group; with them the next value joins
	/// that group.
	#[test]
	fn the_deltas_option_reaches_the_encoder() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let mut full = catalog
			.json_snapshot::<Value>(track(&mut broadcast, "full"), Config::default().with_deltas(false))
			.unwrap();
		let mut delta = catalog
			.json_snapshot::<Value>(track(&mut broadcast, "delta"), Config::default())
			.unwrap();

		let mut full_track = full.consume();
		let mut delta_track = delta.consume();
		// A millisecond apart: a group starts at its value's time, and starts strictly increase.
		let now = catalog.clock().now();
		for (ms, value) in [json!({ "n": 1 }), json!({ "n": 2 })].into_iter().enumerate() {
			let at = moq_net::Timestamp::from_micros(now.as_micros().unwrap() as u64 + ms as u64 * 1_000).unwrap();
			full.update(&value, at).unwrap();
			delta.update(&value, at).unwrap();
		}
		full.finish().unwrap();
		delta.finish().unwrap();

		// The default subscription budget keeps only the latest group. Without deltas the second value rolled a new group, so that group holds one
		// frame. With deltas the second value joins the same group.
		assert_eq!(ready_groups(&mut full_track), vec![1]);
		assert_eq!(ready_groups(&mut delta_track), vec![2]);
	}

	fn ready_groups(subscriber: &mut moq_net::track::Subscriber) -> Vec<usize> {
		let waiter = kio::Waiter::noop();
		let mut counts = Vec::new();
		loop {
			match subscriber.poll_recv_group(&waiter) {
				Poll::Ready(Ok(Some(group))) => counts.push(group.frame_count()),
				Poll::Ready(Ok(None)) | Poll::Pending => return counts,
				Poll::Ready(Err(err)) => panic!("group ended in error: {err}"),
			}
		}
	}

	#[test]
	fn the_entry_describes_how_to_read_the_track() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let _chat = catalog
			.json_stream::<Value>(
				track(&mut broadcast, "chat"),
				Config::default().with_schema("https://example.com/chat.schema.json"),
			)
			.unwrap();

		let entry = entry(&catalog, "chat");
		assert_eq!(entry.mode, Mode::Stream);
		assert_eq!(entry.schema.as_deref(), Some("https://example.com/chat.schema.json"));
		assert_eq!(_chat.name(), "chat");
	}

	#[test]
	fn dropping_the_producer_retires_the_entry() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let chat = catalog
			.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();
		assert!(catalog.snapshot().json.tracks.contains_key("chat"));

		drop(chat);
		assert!(
			!catalog.snapshot().json.tracks.contains_key("chat"),
			"a track with no publisher must not stay advertised"
		);
	}

	/// A snapshot dropped while read retires its entry before its track is asked for again, so a
	/// handler serving the renewal can publish it anew under the same name.
	#[test]
	fn dropping_a_read_snapshot_retires_the_entry_before_the_renewal() {
		let _clock = crate::clock::mock();
		struct Listed {
			catalog: crate::catalog::Producer,
			at_wake: std::sync::Mutex<Option<bool>>,
		}
		impl std::task::Wake for Listed {
			fn wake(self: std::sync::Arc<Self>) {
				let listed = self.catalog.snapshot().json.tracks.contains_key("status");
				*self.at_wake.lock().unwrap() = Some(listed);
			}
		}

		let (broadcast, catalog) = catalog();
		let mut requests = broadcast.requests();
		let listed = std::sync::Arc::new(Listed {
			catalog: catalog.clone(),
			at_wake: Default::default(),
		});
		// Served from a request, as only such a track is asked for again once dropped while read.
		let consumer = broadcast.consume();
		let mut reader = std::pin::pin!(consumer.track("status").unwrap().subscribe(None));
		assert!((&mut reader).now_or_never().is_none());
		let Poll::Ready(Ok(request)) = requests.poll_requested_track(&kio::Waiter::noop()) else {
			panic!("the reader asks for the track");
		};
		let net = request.accept(timed().with_compression(moq_net::track::Compression::Deflate));
		let status = catalog.json_snapshot::<Value>(net, Config::default()).unwrap();
		let _reader = reader.now_or_never().unwrap().unwrap();
		let waiter = kio::Waiter::new(std::task::Waker::from(listed.clone()));
		assert!(requests.poll_requested_track(&waiter).is_pending());

		drop(status);
		assert_eq!(
			*listed.at_wake.lock().unwrap(),
			Some(false),
			"the entry outlived the renewal"
		);
		assert!(requests.poll_requested_track(&kio::Waiter::noop()).is_ready());
	}

	/// `finish` consumes the handle, so the entry goes with it: an entry advertising a closed track
	/// only misleads a consumer that subscribes afterwards.
	#[test]
	fn finishing_retires_the_entry_too() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let chat = catalog
			.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();
		assert!(catalog.snapshot().json.tracks.contains_key("chat"));

		chat.finish().unwrap();
		assert!(!catalog.snapshot().json.tracks.contains_key("chat"));
	}

	/// A catalog entry can exist with no local track behind it, e.g. one seeded at construction that
	/// references a sibling broadcast. Publishing over that name would replace what the entry pointed
	/// at and then retire it entirely on drop, so the name counts as taken.
	#[test]
	fn an_existing_catalog_entry_is_not_replaced() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();

		let mut existing = JsonConfig::new(Mode::Snapshot);
		existing.broadcast = Some(moq_net::path::Relative::new("source").unwrap());

		let mut seed = crate::catalog::hang::Catalog::<()>::default();
		seed.json.tracks.insert("chat".to_string(), existing.clone());
		let config = crate::catalog::Config::default().with_catalog(seed);
		let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();

		// Nothing local holds the track name, so `create_track` alone would have let this through.
		assert!(matches!(
			catalog.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default()),
			Err(crate::Error::Hang(hang::Error::Duplicate(_)))
		));
		assert_eq!(catalog.snapshot().json.tracks.get("chat"), Some(&existing));
	}

	/// Writes fill an absent bitrate; one the publisher supplied is left alone.
	#[test]
	fn writes_fill_an_absent_bitrate() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let mut gps = catalog
			.json_stream::<Value>(track(&mut broadcast, "gps"), Config::default())
			.unwrap();
		let mut supplied = JsonConfig::new(Mode::Stream);
		supplied.bitrate = Some(4_200);
		let mut status = catalog
			.json_snapshot::<Value>(track(&mut broadcast, "status"), supplied)
			.unwrap();

		// 40ms records of 500 bytes: 100 kbps, over more than the bitrate window.
		for i in 0..60u64 {
			let now = moq_net::Timestamp::from_micros(i * 40_000).unwrap();
			gps.listing.as_mut().unwrap().record_at(now, 500, None).unwrap();
			status.listing.record_at(now, 500, None).unwrap();
		}

		assert_eq!(entry(&catalog, "gps").bitrate, Some(100_000));
		assert_eq!(entry(&catalog, "status").bitrate, Some(4_200));
		assert_eq!(entry(&catalog, "gps").jitter, None, "write spacing is not jitter");
	}

	/// An unchanged snapshot value writes no frame, so its capture time must not measure a write
	/// that never happened. Delay is measured over a second of writes, so each half runs longer.
	#[tokio::test(start_paused = true)]
	async fn an_unchanged_snapshot_measures_nothing() {
		let (mut broadcast, catalog) = catalog();
		let mut gps = catalog
			.json_stream::<Value>(track(&mut broadcast, "gps"), Config::default())
			.unwrap();
		let mut status = catalog
			.json_snapshot::<Value>(track(&mut broadcast, "status"), Config::default())
			.unwrap();
		let second = moq_net::Timestamp::from_micros(1_000_000).unwrap();
		let value = serde_json::json!({ "armed": true });
		status.update(&value, catalog.clock().now()).unwrap();

		// The same value again, captured a second behind gps: nothing is written.
		for _ in 0..60 {
			tokio::time::advance(std::time::Duration::from_millis(40)).await;
			let now = catalog.clock().now();
			gps.append(&serde_json::json!({ "lat": 0 }), now).unwrap();
			status.update(&value, now.checked_sub(second).unwrap()).unwrap();
		}
		assert_eq!(entry(&catalog, "status").delay, None);

		// The same stale captures on changing values are written behind gps.
		for i in 0..60 {
			tokio::time::advance(std::time::Duration::from_millis(40)).await;
			let now = catalog.clock().now();
			gps.append(&serde_json::json!({ "lat": 0 }), now).unwrap();
			let changed = serde_json::json!({ "armed": i % 2 == 0 });
			status.update(&changed, now.checked_sub(second).unwrap()).unwrap();
		}
		let delay = entry(&catalog, "status").delay.expect("a capture behind gps is delay");
		assert!(delay >= std::time::Duration::from_secs(1), "{delay:?}");
	}

	/// The catalog is the only thing that announces a data track, so walking it is the discovery
	/// path. Each entry carries its own name, so nothing has to be threaded alongside it.
	#[test]
	fn the_catalog_enumerates_its_tracks() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let _chat = catalog
			.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();
		let _status = catalog
			.json_snapshot::<Value>(track(&mut broadcast, "status"), Config::default())
			.unwrap();

		let snapshot = catalog.snapshot();
		let found: Vec<(&str, &Mode)> = snapshot
			.json
			.tracks
			.iter()
			.map(|(name, config)| (name.as_str(), &config.mode))
			.collect();
		assert_eq!(found, vec![("chat", &Mode::Stream), ("status", &Mode::Snapshot)]);

		// A name the catalog doesn't list has no entry, rather than a config to misread.
		assert!(!snapshot.json.tracks.contains_key("nope"));

		// Pairing the map key with its config gives consumers one subscription handle.
		let chat = crate::catalog::Entry::new("chat", snapshot.json.tracks.get("chat").expect("missing entry"));
		assert_eq!(chat.name(), "chat");
		assert_eq!(chat.mode, Mode::Stream);
	}

	/// The whole read path: name the track once, and the entry resolves the subscription (through
	/// `Source`, so a cross-broadcast reference is followed) and says how to decode it.
	#[tokio::test(start_paused = true)]
	async fn an_entry_subscribes_and_reads() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let source = crate::source::announced(&broadcast.consume()).await;

		let mut chat = catalog
			.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();
		chat.append(&json!({ "text": "hello" }), catalog.clock().now()).unwrap();

		let snapshot = catalog.snapshot();
		let entry = crate::catalog::Entry::new("chat", snapshot.json.tracks.get("chat").expect("missing entry"));
		let mut consumer = entry.subscribe::<Value>(&source).await.unwrap();
		chat.finish().unwrap();

		assert!(matches!(
			consumer.poll_latest(&kio::Waiter::noop()),
			Poll::Ready(Err(crate::Error::UnsupportedMode(_)))
		));
		assert_eq!(
			consumer.next().await.unwrap().map(|value| value.value),
			Some(json!({ "text": "hello" }))
		);
		assert_eq!(consumer.next().await.unwrap().map(|value| value.value), None);
	}

	/// A value that fails to serialize never reaches the track, but the log is missing it all the
	/// same, so it is as terminal as a rejected write. The entry and the track have to agree: retiring
	/// the entry while leaving the track writable would let a later valid record land somewhere no
	/// consumer could discover.
	#[test]
	fn an_unserializable_record_ends_the_track_and_the_entry() {
		let _clock = crate::clock::mock();
		struct Record(bool);

		impl Serialize for Record {
			fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
				match self.0 {
					true => Err(serde::ser::Error::custom("cannot serialize")),
					false => serializer.serialize_u8(0),
				}
			}
		}

		let (mut broadcast, catalog) = catalog();
		let mut chat = catalog
			.json_stream::<Record>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();
		let mut track = chat.consume();

		assert!(chat.append(&Record(true), catalog.clock().now()).is_err());
		assert!(!catalog.snapshot().json.tracks.contains_key("chat"));

		assert!(
			chat.append(&Record(false), catalog.clock().now()).is_err(),
			"a record after the failure would land on a track the retired entry no longer advertises"
		);

		// Dropping the failed log ends its reader unfinished.
		drop(chat);
		let waiter = kio::Waiter::noop();
		assert!(matches!(track.poll_recv_group(&waiter), Poll::Ready(Err(_))));
	}

	/// A record past the frame budget is refused before anything is written, so the log stays
	/// advertised and the next record still lands.
	#[test]
	fn an_oversized_record_keeps_the_track_and_the_entry() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let mut chat = catalog
			.json_stream::<Value>(track(&mut broadcast, "chat"), Config::default())
			.unwrap();
		let entry = entry(&catalog, "chat");
		let consumer = read(broadcast.consume().track("chat").unwrap(), &entry).unwrap();

		let oversized = Value::String("x".repeat(crate::jitter::MAX_BYTES));
		assert!(matches!(
			chat.append(&oversized, catalog.clock().now()),
			Err(crate::Error::Json(moq_json::Error::Net(moq_net::Error::Stream(
				moq_net::StreamError::FrameTooLarge
			))))
		));
		assert!(catalog.snapshot().json.tracks.contains_key("chat"));

		chat.append(&json!({ "n": 1 }), catalog.clock().now()).unwrap();
		chat.finish().unwrap();
		assert_eq!(drain(consumer), vec![json!({ "n": 1 })]);
	}

	/// Every write is stamped, so a track without a timescale, which refuses a timestamp, is refused
	/// up front instead of on every write, and nothing is advertised for it.
	#[test]
	fn an_untimed_track_is_refused() {
		let _clock = crate::clock::mock();
		let (mut broadcast, catalog) = catalog();
		let untimed = |broadcast: &mut moq_net::broadcast::Producer, name: &str| {
			broadcast.create_track(name, moq_net::track::Info::default()).unwrap()
		};

		assert!(matches!(
			catalog.json_stream::<Value>(untimed(&mut broadcast, "chat"), Config::default()),
			Err(crate::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::TimestampMismatch
			)))
		));
		assert!(matches!(
			catalog.json_snapshot::<Value>(untimed(&mut broadcast, "status"), Config::default()),
			Err(crate::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::TimestampMismatch
			)))
		));
		assert!(catalog.snapshot().json.tracks.is_empty());
	}

	/// A consumer that can't tell a log from a latest-value document would silently drop records,
	/// so an unreadable entry is an error rather than a guess.
	#[test]
	fn an_unrecognized_mode_is_refused() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("chat", timed())
			.unwrap();

		let config = JsonConfig::new(Mode::Unknown("windowed".to_string()));
		assert!(matches!(
			read(track.consume(), &config),
			Err(crate::Error::UnsupportedMode(_))
		));
	}

	/// `Consumer::from_track` returns immediately for snapshot mode without blocking on track info.
	#[tokio::test(start_paused = true)]
	async fn from_track_snapshot_returns_immediately() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let _requests = broadcast.requests();
		let track = broadcast.consume().track("status").unwrap();
		let config = JsonConfig::new(Mode::Snapshot);
		let consumer = Consumer::<Value>::from_track(track, &config)
			.now_or_never()
			.expect("snapshot from_track must return immediately without waiting for info")
			.expect("snapshot consumer constructs");
		assert_eq!(consumer.mode(), &Mode::Snapshot);
	}

	/// `Entry::subscribe` accepts non-`'static` `DeserializeOwned` types and pipelines snapshot
	/// subscription while following a cold replacement.
	#[tokio::test(start_paused = true)]
	async fn snapshot_entry_subscribe_accepts_non_static_type_and_follows() {
		use std::marker::PhantomData;

		#[derive(serde::Deserialize)]
		struct Scoped<'a> {
			n: u32,
			#[serde(skip)]
			_scope: PhantomData<&'a ()>,
		}

		let origin = crate::source::produce_origin();
		let old = origin.route("live", Default::default()).unwrap();
		let mut requests = old.broadcast().requests();
		tokio::task::yield_now().await;
		let consumer = origin.consume();
		let first = consumer.request("live", None).await.unwrap();

		let new = origin.route("live", Default::default()).unwrap();
		let mut new_broadcast = new.broadcast().clone();
		let new_catalog = crate::catalog::Producer::new(&mut new_broadcast, crate::catalog::Config::default()).unwrap();
		let mut status = new_catalog
			.json_snapshot::<Value>(track(&mut new_broadcast, "status"), Config::default())
			.unwrap();
		status.update(&json!({ "n": 42 }), new_catalog.clock().now()).unwrap();
		let cfg = entry(&new_catalog, "status");
		tokio::task::yield_now().await;

		let source = crate::Source::new(consumer, first);
		let marker = ();
		let subscribe = async {
			let entry = crate::catalog::Entry::new("status", &cfg);
			let mut reader = entry.subscribe::<Scoped<'_>>(&source).await.unwrap();
			let value = reader.next().await.unwrap().unwrap();
			let _ = &marker;
			value.value.n
		};
		let reject_old = async {
			let req = requests.requested_track().await.unwrap();
			req.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
		};
		let (n, ()) = tokio::join!(subscribe, reject_old);
		assert_eq!(n, 42);
	}
}
