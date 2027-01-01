//! Generic JSON tracks over the FFI boundary.
//!
//! Wraps [`moq_json`] so native callers can publish and consume JSON on a track, in one of three
//! modes: `snapshot` (lossy latest-value, RFC 7396 merge-patch deltas), `stream` (lossless
//! append-log), or `window` (a sliding run of records pushed at the back and popped from the
//! front). A producer is constructed from the track it wraps, so a track accepted from a request
//! works as well as one created by name, and a consumer from a broadcast and a track's name, which
//! it subscribes to itself. Values cross the boundary as JSON strings; the caller
//! parses and serializes on its own side.

use std::sync::Arc;
use std::task::{Poll, ready};

use serde_json::Value;

use crate::consumer::{MoqBroadcastConsumer, MoqSubscription};
use crate::demand::MoqTrackDemand;
use crate::error::MoqError;
use crate::ffi::{Poisonable, Polled};
use crate::media::MoqTimestamp;
use crate::producer::{Adopted, Child, Hold, MoqBroadcastProducer, MoqTrackProducer};

/// Options for a JSON snapshot producer (lossy latest-value mode).
///
/// Compression is the track's: set `compression` on the [`MoqTrackInfo`](crate::producer::MoqTrackInfo)
/// the track is created with. A consumer reads either kind with no option of its own.
#[derive(Clone, uniffi::Record)]
pub struct MoqJsonSnapshotConfig {
	/// Encode updates as deltas against the group's snapshot. When off, each update opens a new
	/// group with a full snapshot. How long a group runs is set by the track's `refresh.ratio`
	/// instead.
	#[uniffi(default = true)]
	pub deltas: bool,
}

/// Options for a JSON window producer (a sliding run of records).
///
/// Compression is the track's, as for [`MoqJsonSnapshotConfig`].
#[derive(Clone, uniffi::Record)]
pub struct MoqJsonWindowConfig {
	/// Maximum records retained and restated when a group rolls, or null to restate the whole
	/// window. Bounds the producer's memory for a window that is never popped: a reader that keeps
	/// up still sees every record, while one joining later gets a skip event for the older ones.
	/// Must be at least one.
	#[uniffi(default = None)]
	pub checkpoint_records: Option<u64>,
}

impl TryFrom<MoqJsonWindowConfig> for moq_json::window::Config {
	type Error = MoqError;

	fn try_from(config: MoqJsonWindowConfig) -> Result<Self, MoqError> {
		let mut out = moq_json::window::Config::default();
		if let Some(records) = config.checkpoint_records {
			let records = usize::try_from(records)
				.ok()
				.and_then(std::num::NonZeroUsize::new)
				.ok_or_else(|| MoqError::JsonTrack {
					reason: format!("invalid checkpoint_records: {records}"),
				})?;
			out = out.with_checkpoint_records(records);
		}
		Ok(out)
	}
}

#[cfg(test)]
mod tests {
	// The `#[uniffi(default = ...)]` attributes have to be literals, so they restate moq-json's
	// own defaults. Every binding inherits those literals, so a drift here would silently give
	// each wrapper different behavior than the Rust API.
	#[test]
	fn record_defaults_match_moq_json() {
		let snapshot = moq_json::snapshot::Config::default();
		assert!(snapshot.deltas, "update #[uniffi(default)] on deltas");
		let window = moq_json::window::Config::default();
		assert_eq!(
			window.checkpoint_records, None,
			"update #[uniffi(default)] on MoqJsonWindowConfig::checkpoint_records"
		);
	}
}

// ---- Reading ----

/// A JSON consumer that subscribes itself, and so says when that subscription resolved.
trait Subscribes {
	fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<moq_json::Result<moq_net::track::Info>>;
}

impl Subscribes for moq_json::snapshot::Consumer<Value> {
	fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<moq_json::Result<moq_net::track::Info>> {
		Self::poll_info(self, waiter)
	}
}

impl Subscribes for moq_json::stream::Consumer<Value> {
	fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<moq_json::Result<moq_net::track::Info>> {
		Self::poll_info(self, waiter)
	}
}

impl Subscribes for moq_json::window::Consumer<Value> {
	fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<moq_json::Result<moq_net::track::Info>> {
		Self::poll_info(self, waiter)
	}
}

/// A track's reader, once its subscription answers.
#[expect(
	clippy::large_enum_variant,
	reason = "one per consumer, opening only until its first read answers"
)]
enum Reader<C: Subscribes + 'static> {
	/// Opening through the broadcast's binding, which follows a cold on-demand claim onto its job.
	Opening(moq_mux::binding::Open<Opening<C>>),
	Reading(C),
	/// The subscription failed during construction, surfaced on the first read.
	Failed(moq_mux::Error),
}

impl<C: Subscribes> Reader<C> {
	/// Subscribe to the track `name` on `broadcast`, as `read` turns a track and what to ask of it
	/// into a consumer.
	fn new(
		broadcast: &MoqBroadcastConsumer,
		name: String,
		subscription: Option<MoqSubscription>,
		read: fn(moq_net::track::Consumer, moq_net::track::Subscription) -> C,
	) -> Result<Self, MoqError> {
		let subscription = match subscription {
			// The deprecated min needs a raw reader's own handling of its live joins.
			Some(subscription) if subscription.delay.min.is_some() => return Err(MoqError::Unsupported),
			Some(subscription) => subscription.try_into()?,
			None => moq_net::track::Subscription::default(),
		};
		let Some(binding) = broadcast.routed_binding()? else {
			return Ok(Self::Reading(read(broadcast.inner.track(&name)?, subscription)));
		};
		let mut open = binding
			.open(move |broadcast| Ok(Opening(Some(read(broadcast.track(&name)?, subscription.clone())))))
			.into_inner();
		// Start the subscription now so publisher demand is visible before the first read.
		Ok(match open.poll_ok(&kio::Waiter::noop()) {
			Poll::Ready(Ok((_, consumer))) => Self::Reading(consumer),
			Poll::Ready(Err(err)) => Self::Failed(err),
			Poll::Pending => Self::Opening(open),
		})
	}

	fn poll_reading(&mut self, waiter: &kio::Waiter) -> Poll<Result<&mut C, MoqError>> {
		if let Self::Opening(open) = self {
			match ready!(open.poll_ok(waiter)) {
				Ok((_, consumer)) => *self = Self::Reading(consumer),
				Err(err) => {
					*self = Self::Failed(err.clone());
					return Poll::Ready(Err(err.into()));
				}
			}
		}
		match self {
			Self::Reading(consumer) => Poll::Ready(Ok(consumer)),
			Self::Failed(err) => Poll::Ready(Err(err.clone().into())),
			Self::Opening(..) => unreachable!("opened above"),
		}
	}
}

/// Opens a reader on a track at once, answering when the reader's own subscription resolves, so it
/// subscribes without first waiting for the track's info.
struct Opening<C>(Option<C>);

impl<C: Subscribes> kio::Task for Opening<C> {
	type Output = moq_mux::Result<C>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		ready!(self.0.as_mut().expect("answers once").poll_info(waiter))?;
		Poll::Ready(Ok(self.0.take().expect("answers once")))
	}
}

// ---- Snapshot ----

/// Publishes a JSON value that consumers see as a single latest state.
///
/// A join that finds more deltas than the track's `refresh.ratio` allows gets the value restated in
/// a fresh group, by a task this producer runs until it is finished or dropped. That joiner still
/// reads the cached group first.
///
/// Released before its finish, it ends its track cleanly while nobody wants it; a reader that still
/// does reads `Dropped` (a remote reader sees `Internal`), unless this producer served a track
/// request and a request handler is live: then the broadcast's next request for the track serves
/// it, once per join so a handler failing every time cannot loop. Still open when its broadcast
/// closes, it is released then, and a reader still reading reads `Unroutable`.
#[derive(uniffi::Object)]
pub struct MoqJsonSnapshotProducer {
	inner: Arc<std::sync::Mutex<Option<moq_mux::json::Snapshot<Value>>>>,

	/// Closed on finish or drop, which stops the refresh task.
	alive: kio::Producer<()>,

	hold: Hold,
}

impl MoqJsonSnapshotProducer {
	/// Answer joiners until the producer is finished or dropped, or a refresh fails.
	///
	/// A failed restatement only stops the refreshes: the error that caused it (a closed track, a
	/// rejected write) reaches the caller through its next update.
	async fn refresh(inner: Arc<std::sync::Mutex<Option<moq_mux::json::Snapshot<Value>>>>, alive: kio::Consumer<()>) {
		loop {
			let stop = kio::wait(|waiter| {
				if alive.poll_closed(waiter).is_ready() {
					return std::task::Poll::Ready(true);
				}
				// Nothing safe to restate after a panic mid-edit, which the caller's next edit reports.
				let Ok(guard) = inner.lock() else {
					return std::task::Poll::Ready(true);
				};
				match guard.as_ref() {
					Some(producer) => producer.poll_refresh(waiter).map(|res| res.is_err()),
					None => std::task::Poll::Ready(true),
				}
			})
			.await;
			if stop {
				return;
			}
		}
	}
}

impl Child for MoqJsonSnapshotProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		// Taken out of the slot the refresh task shares, so its clone of the slot holds no
		// producer, then released outside the lock.
		let producer = self.inner.lock().recover().take();
		let _ = self.alive.close();
		drop(producer);
		self.hold.release();
	}
}

impl Drop for MoqJsonSnapshotProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		let _ = self.alive.close();
		drop(self.inner.lock().recover().take());
	}
}

/// Refuse a track another broadcast created, whose catalog entry would advertise a track this
/// broadcast does not carry, or one that finished, which takes no new records.
fn publishable(broadcast: &MoqBroadcastProducer, track: &Adopted<'_>) -> Result<(), MoqError> {
	let reason = match Arc::ptr_eq(&broadcast.owner, track.owner) {
		_ if track.finished => "the track already finished",
		false => "the track belongs to another broadcast",
		true => return Ok(()),
	};
	Err(MoqError::Codec { reason: reason.into() })
}

#[uniffi::export]
impl MoqJsonSnapshotProducer {
	/// Publish `track` as a JSON snapshot track (lossy latest-value), advertised in `broadcast`'s catalog.
	///
	/// `track` must be an unfinished track of `broadcast`: any other is refused, and its handle
	/// stays open.
	///
	/// The catalog carries `json.tracks.<name>` (`mode: snapshot`) for as long as the producer
	/// lives; finishing or dropping it retires the entry. Takes
	/// over `track`, whose handle is closed afterward. Errors if the catalog already carries an
	/// entry under the track's name, or if `track` has no timescale, since every update is timed.
	#[uniffi::constructor]
	pub fn new(
		broadcast: &MoqBroadcastProducer,
		track: &MoqTrackProducer,
		config: MoqJsonSnapshotConfig,
	) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let config = moq_mux::json::Config::default().with_deltas(config.deltas);
		let this = track.adopt(|track| {
			publishable(broadcast, &track)?;
			let producer =
				broadcast.with_state(|state| Ok(state.catalog.json_snapshot::<Value>(track.raw, config)?))?;
			Ok(Self {
				inner: Arc::new(std::sync::Mutex::new(Some(producer))),
				alive: kio::Producer::new(()),
				hold: Hold::new(track.owner),
			})
		})?;
		crate::ffi::spawn(Self::refresh(this.inner.clone(), this.alive.consume()));
		Ok(this)
	}

	/// Publish a new value, encoded as a snapshot or delta automatically. `value` is a JSON
	/// document. A no-op if unchanged from the previous update.
	/// `timestamp` is on the broadcast clock, which
	/// [`MoqMediaCatalogProducer::now`](crate::media::MoqMediaCatalogProducer::now) reads.
	pub fn update(&self, value: String, timestamp: MoqTimestamp) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let value: Value = serde_json::from_str(&value)?;
		let timestamp = timestamp.try_into()?;
		let mut guard = self.inner.lock().checked()?;
		let producer = guard.as_mut().ok_or(MoqError::Closed)?;
		producer.update(&value, timestamp)?;
		Ok(())
	}

	/// A watch-only handle to whether this track has subscribers.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		let guard = self.inner.lock().checked()?;
		Ok(MoqTrackDemand::new(guard.as_ref().ok_or(MoqError::Closed)?.demand()))
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector. Later calls fail with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		Child::close(self);
	}

	/// Finish the track, closing any open group.
	///
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let producer = self.inner.lock().checked()?.take().ok_or(MoqError::Closed)?;
		let _ = self.alive.close();
		let result = producer.finish(None);
		self.hold.release();
		result.map_err(Into::into)
	}
}

/// A JSON value read from a track, with the timestamp of the frame that carried it.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct MoqJsonValue {
	/// The JSON document.
	pub value: String,
	/// The frame's timestamp on the broadcast clock, or its [unscaled](MoqTimestamp::unscaled)
	/// group key on a scale-less track.
	pub timestamp: MoqTimestamp,
}

impl MoqJsonValue {
	fn new(timed: Option<moq_json::Timed<Value>>) -> Result<Option<Self>, MoqError> {
		let Some(timed) = timed else { return Ok(None) };
		Ok(Some(Self {
			value: serde_json::to_string(&timed.value)?,
			timestamp: timed.at.into(),
		}))
	}
}

/// Consumes a JSON snapshot track, yielding each reconstructed state or skipping to the newest.
#[derive(uniffi::Object)]
pub struct MoqJsonSnapshotConsumer {
	reads: Polled<Reader<moq_json::snapshot::Consumer<Value>>>,
}

#[uniffi::export]
impl MoqJsonSnapshotConsumer {
	/// Subscribe to the track `name` on `broadcast` and read it as a JSON snapshot track (lossy
	/// latest-value).
	///
	/// On a cold on-demand path, its first read follows the claim onto the job it started, as
	/// every read of `broadcast` does.
	///
	/// The consumer owns its subscription, asking for `subscription` (null for moq-net's defaults):
	/// a read waits for it to resolve and fails if it cannot. A stated `delay.min` is refused as
	/// unsupported. Reads a compressed track the same as a plain one.
	///
	/// A zero `delay.max` skips a snapshot the moment a newer one arrives. A reader that holds each
	/// snapshot until media reaches its timestamp sets it to its playout delay, so a superseded
	/// snapshot it may still need stays deliverable that long and `next()` yields it.
	#[uniffi::constructor(default(subscription = None))]
	pub fn new(
		broadcast: &MoqBroadcastConsumer,
		name: String,
		subscription: Option<MoqSubscription>,
	) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let reader = Reader::new(broadcast, name, subscription, |track, subscription| {
			let mut config = moq_json::snapshot::consumer::Config::default();
			config.subscription = subscription;
			moq_json::snapshot::Consumer::new(track, config)
		})?;
		Ok(Arc::new(Self {
			reads: Polled::new(reader).supervised(broadcast.driver.clone()),
		}))
	}

	/// Get the next state in order. Returns `None` once the track ends.
	///
	/// Skips every group a newer one supersedes.
	pub async fn next(&self) -> Result<Option<MoqJsonValue>, MoqError> {
		let value = self
			.reads
			.wait(|reader, waiter| {
				let consumer = ready!(reader.poll_reading(waiter))?;
				Poll::Ready(Ok(ready!(consumer.poll_next(waiter))?))
			})
			.await?;
		MoqJsonValue::new(value)
	}

	/// Skip to the newest state, or wait for one. Returns `None` once the track ends.
	///
	/// Skipped states are gone; a later `next()` continues after this one.
	pub async fn latest(&self) -> Result<Option<MoqJsonValue>, MoqError> {
		let value = self
			.reads
			.wait(|reader, waiter| {
				let consumer = ready!(reader.poll_reading(waiter))?;
				Poll::Ready(Ok(ready!(consumer.poll_latest(waiter))?))
			})
			.await?;
		MoqJsonValue::new(value)
	}

	/// Cancel all current and future `next()` and `latest()` calls.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- Stream ----

/// Publishes an ordered log of JSON records, one record per append.
///
/// Released unfinished, it ends its track cleanly while nobody wants it. A reader that still does
/// reads `Dropped` (a remote reader sees `Internal`), unless this producer served a track request
/// and a request handler is live: then the broadcast's next request for the track serves it, once
/// per join so a handler failing every time cannot loop. Still open when its broadcast closes, it
/// is released then, and a reader still reading reads `Unroutable`.
///
/// A log has a single incarnation, since another producer could not continue it. Don't release and
/// recreate one a reader may still want under the same name; keep it while idle, or publish a fresh
/// log under a new name or broadcast.
#[derive(uniffi::Object)]
pub struct MoqJsonStreamProducer {
	inner: std::sync::Mutex<Option<moq_mux::json::Stream<Value>>>,
	hold: Hold,
}

impl Child for MoqJsonStreamProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		let producer = self.inner.lock().recover().take();
		drop(producer);
		self.hold.release();
	}
}

impl Drop for MoqJsonStreamProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		drop(self.inner.get_mut().recover().take());
	}
}

#[uniffi::export]
impl MoqJsonStreamProducer {
	/// Publish `track` as a JSON stream track (lossless append-log), advertised in `broadcast`'s catalog.
	///
	/// `track` must be an unfinished track of `broadcast`: any other is refused, and its handle
	/// stays open.
	///
	/// The catalog carries `json.tracks.<name>` (`mode: stream`) for as long as the producer
	/// lives. Takes over `track`, whose handle is closed afterward. Errors if the catalog already
	/// carries an entry under the track's name, or if `track` has no timescale, since every append
	/// is timed.
	#[uniffi::constructor]
	pub fn new(broadcast: &MoqBroadcastProducer, track: &MoqTrackProducer) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let config = moq_mux::json::Config::default();
		track.adopt(|track| {
			publishable(broadcast, &track)?;
			let producer =
				broadcast.with_state(|state| Ok(state.catalog.json_stream::<Value>(track.raw, config)?))?;
			Ok(Self {
				inner: std::sync::Mutex::new(Some(producer)),
				hold: Hold::new(track.owner),
			})
		})
	}

	/// Append one record to the log. `value` is a JSON document.
	/// `timestamp` is on the broadcast clock, which
	/// [`MoqMediaCatalogProducer::now`](crate::media::MoqMediaCatalogProducer::now) reads.
	pub fn append(&self, value: String, timestamp: MoqTimestamp) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let value: Value = serde_json::from_str(&value)?;
		let timestamp = timestamp.try_into()?;
		let mut guard = self.inner.lock().checked()?;
		let producer = guard.as_mut().ok_or(MoqError::Closed)?;
		producer.append(&value, timestamp)?;
		Ok(())
	}

	/// A watch-only handle to whether this track has subscribers.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		let guard = self.inner.lock().checked()?;
		Ok(MoqTrackDemand::new(guard.as_ref().ok_or(MoqError::Closed)?.demand()))
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector. Later calls fail with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		Child::close(self);
	}

	/// Finish the track, closing the group.
	///
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let producer = self.inner.lock().checked()?.take().ok_or(MoqError::Closed)?;
		let result = producer.finish(None);
		self.hold.release();
		result.map_err(Into::into)
	}
}

/// Consumes an ordered log of JSON records, yielding every record in order.
#[derive(uniffi::Object)]
pub struct MoqJsonStreamConsumer {
	reads: Polled<Reader<moq_json::stream::Consumer<Value>>>,
}

#[uniffi::export]
impl MoqJsonStreamConsumer {
	/// Subscribe to the track `name` on `broadcast` and read it as a JSON stream track (lossless
	/// append-log).
	///
	/// On a cold on-demand path, its first read follows the claim onto the job it started, as
	/// every read of `broadcast` does.
	///
	/// The consumer owns its subscription, asking for `subscription` (null for moq-net's defaults)
	/// oldest first: a read waits for it to resolve and fails if it cannot. A stated `delay.min` is
	/// refused as unsupported. Reads a compressed track the same as a plain one.
	#[uniffi::constructor(default(subscription = None))]
	pub fn new(
		broadcast: &MoqBroadcastConsumer,
		name: String,
		subscription: Option<MoqSubscription>,
	) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let reader = Reader::new(broadcast, name, subscription, |track, subscription| {
			let mut config = moq_json::stream::consumer::Config::default();
			config.subscription = subscription;
			moq_json::stream::Consumer::new(track, config)
		})?;
		Ok(Arc::new(Self {
			reads: Polled::new(reader).supervised(broadcast.driver.clone()),
		}))
	}

	/// Get the next record. Returns `None` once the track ends.
	pub async fn next(&self) -> Result<Option<MoqJsonValue>, MoqError> {
		let value = self
			.reads
			.wait(|reader, waiter| {
				let consumer = ready!(reader.poll_reading(waiter))?;
				Poll::Ready(Ok(ready!(consumer.poll_next(waiter))?))
			})
			.await?;
		MoqJsonValue::new(value)
	}

	/// Cancel all current and future `next()` calls.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- Window ----

/// Publishes a sliding window of JSON records: pushed at the back, popped from the front.
///
/// Unlike a stream, which keeps every record in one group forever, a window rolls to a new group
/// that restates the retained records, so a reader can join at any point and the producer's memory
/// stays bounded by what it pops or by [`MoqJsonWindowConfig::checkpoint_records`].
///
/// A join that finds the open group's edits outweigh the track's `refresh.ratio` gets the window
/// restated in a fresh group, by a task this producer runs until it is finished or dropped.
///
/// Released unfinished, it ends its track cleanly while nobody wants it. A reader that still does
/// reads `Dropped` (a remote reader sees `Internal`), unless this producer served a track request
/// and a request handler is live: then the broadcast's next request for the track serves it, once
/// per join so a handler failing every time cannot loop. Still open when its broadcast closes, it
/// is released then, and a reader still reading reads `Unroutable`.
///
/// A window has a single incarnation, since another producer would number its records afresh.
/// Don't release and recreate one a reader may still want under the same name; keep it while idle,
/// or publish a fresh window under a new name or broadcast.
#[derive(uniffi::Object)]
pub struct MoqJsonWindowProducer {
	inner: Arc<std::sync::Mutex<Option<moq_json::window::Producer<Value>>>>,

	/// Closed on finish or drop, which stops the refresh task.
	alive: kio::Producer<()>,

	hold: Hold,
}

impl MoqJsonWindowProducer {
	/// Answer joiners until the producer is finished or dropped, or a refresh fails.
	///
	/// A failed restatement only stops the refreshes: the error that caused it (a closed track, a
	/// rejected write) reaches the caller through its next edit.
	async fn refresh(
		inner: Arc<std::sync::Mutex<Option<moq_json::window::Producer<Value>>>>,
		alive: kio::Consumer<()>,
	) {
		loop {
			let stop = kio::wait(|waiter| {
				if alive.poll_closed(waiter).is_ready() {
					return std::task::Poll::Ready(true);
				}
				// Nothing safe to restate after a panic mid-edit, which the caller's next edit reports.
				let Ok(guard) = inner.lock() else {
					return std::task::Poll::Ready(true);
				};
				match guard.as_ref() {
					Some(producer) => producer.poll_refresh(waiter).map(|res| res.is_err()),
					None => std::task::Poll::Ready(true),
				}
			})
			.await;
			if stop {
				return;
			}
		}
	}

	fn edit(
		&self,
		f: impl FnOnce(&mut moq_json::window::Producer<Value>) -> moq_json::Result<()>,
	) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock().checked()?;
		Ok(f(guard.as_mut().ok_or(MoqError::Closed)?)?)
	}
}

impl Child for MoqJsonWindowProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		// Taken out of the slot the refresh task shares, so its clone of the slot holds no
		// producer, then released outside the lock.
		let producer = self.inner.lock().recover().take();
		let _ = self.alive.close();
		drop(producer);
		self.hold.release();
	}
}

impl Drop for MoqJsonWindowProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		let _ = self.alive.close();
		drop(self.inner.lock().recover().take());
	}
}

#[uniffi::export]
impl MoqJsonWindowProducer {
	/// Publish `track` as a JSON window track.
	///
	/// Not advertised in the broadcast's catalog, which has no window mode; a reader names the
	/// track itself. Takes over `track`, whose handle is closed afterward. Errors if
	/// [`MoqJsonWindowConfig::checkpoint_records`] is zero, or if `track` has no timescale, since
	/// every edit is timed.
	#[uniffi::constructor]
	pub fn new(track: &MoqTrackProducer, config: MoqJsonWindowConfig) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let config = config.try_into()?;
		let this = track.adopt(|Adopted { raw, owner, .. }| {
			if raw.info().timescale.is_none() {
				return Err(MoqError::Invalid {
					reason: "every window edit is timed, so its track needs a timescale".into(),
				});
			}
			Ok(Self {
				inner: Arc::new(std::sync::Mutex::new(Some(moq_json::window::Producer::new(
					raw, config,
				)))),
				alive: kio::Producer::new(()),
				hold: Hold::new(owner),
			})
		})?;
		crate::ffi::spawn(Self::refresh(this.inner.clone(), this.alive.consume()));
		Ok(this)
	}

	/// Append one record to the back of the window. `value` is a JSON document.
	/// `timestamp` is on the broadcast clock, which
	/// [`MoqMediaCatalogProducer::now`](crate::media::MoqMediaCatalogProducer::now) reads.
	pub fn push(&self, value: String, timestamp: MoqTimestamp) -> Result<(), MoqError> {
		let value: Value = serde_json::from_str(&value)?;
		let at = timestamp.try_into()?;
		self.edit(|producer| producer.push(&value, at))
	}

	/// Drop `count` records from the front of the window, clamped to what it holds.
	/// `timestamp` is on the broadcast clock, which
	/// [`MoqMediaCatalogProducer::now`](crate::media::MoqMediaCatalogProducer::now) reads.
	pub fn pop(&self, count: u64, timestamp: MoqTimestamp) -> Result<(), MoqError> {
		let at = timestamp.try_into()?;
		self.edit(|producer| producer.pop(count, at))
	}

	/// Close the open group, so the next push or pop opens a new one whose header restates the
	/// retained window. A no-op when no group is open.
	///
	/// Cut at a natural boundary (the end of an utterance, say) so every edit so far sits in a
	/// group no later frame extends.
	pub fn cut(&self) -> Result<(), MoqError> {
		self.edit(|producer| producer.cut())
	}

	/// A watch-only handle to whether this track has subscribers.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		let guard = self.inner.lock().checked()?;
		Ok(MoqTrackDemand::new(guard.as_ref().ok_or(MoqError::Closed)?.demand()))
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector. Later calls fail with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		Child::close(self);
	}

	/// Finish the track, closing any open group.
	///
	/// The broadcast keeps the finished window until it ends, so a late subscriber still finds it.
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let owner = self.hold.owner()?;
		let producer = self.inner.lock().checked()?.take().ok_or(MoqError::Closed)?;
		let _ = self.alive.close();
		let finished = producer.finish();
		let finished = match finished {
			Ok(hold) => {
				owner.keep(hold);
				Ok(())
			}
			Err(err) => Err(err),
		};
		self.hold.release();
		finished.map_err(Into::into)
	}
}

/// One change to a JSON window, as the consumer sees it.
///
/// Ranges are half-open spans of absolute record indices, `start` inclusive and `end` exclusive.
#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum MoqJsonWindowEvent {
	/// A record joined the window.
	Push {
		/// The record's absolute index.
		index: u64,
		/// The JSON document.
		value: String,
	},
	/// These records left the window.
	Pop {
		/// The first index popped.
		start: u64,
		/// One past the last index popped.
		end: u64,
	},
	/// These records existed but will never be delivered: they were pushed and dropped while this
	/// consumer was behind, or fell outside the producer's checkpoint when it joined.
	Skip {
		/// The first index skipped.
		start: u64,
		/// One past the last index skipped.
		end: u64,
	},
	/// An event this version of the bindings cannot name yet: read past it.
	Unknown,
}

/// A window event, with the timestamp of the frame that carried it.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct MoqJsonWindowTimed {
	/// The change to the window.
	pub event: MoqJsonWindowEvent,
	/// The frame's timestamp on the broadcast clock, or its [unscaled](MoqTimestamp::unscaled)
	/// group key on a scale-less track.
	/// A record first learned of from a group's restatement (after a join, or while behind)
	/// carries that frame's time, not its original push time.
	pub timestamp: MoqTimestamp,
}

impl MoqJsonWindowTimed {
	fn new(timed: Option<moq_json::Timed<moq_json::window::Event<Value>>>) -> Result<Option<Self>, MoqError> {
		use moq_json::window::Event;

		let Some(timed) = timed else { return Ok(None) };
		let event = match timed.value {
			Event::Push { index, value } => MoqJsonWindowEvent::Push {
				index,
				value: serde_json::to_string(&value)?,
			},
			Event::Pop(range) => MoqJsonWindowEvent::Pop {
				start: range.start,
				end: range.end,
			},
			Event::Skip(range) => MoqJsonWindowEvent::Skip {
				start: range.start,
				end: range.end,
			},
			_ => MoqJsonWindowEvent::Unknown,
		};
		Ok(Some(Self {
			event,
			timestamp: timed.at.into(),
		}))
	}
}

/// Consumes a sliding window of JSON records, yielding each push, pop, and skip in order.
#[derive(uniffi::Object)]
pub struct MoqJsonWindowConsumer {
	reads: Polled<WindowReads>,
}

struct WindowReads {
	reader: Reader<moq_json::window::Consumer<Value>>,
	// The bindings deliver one push per record, all at the header's timestamp.
	checkpoint: Option<WindowCheckpoint>,
}

struct WindowCheckpoint {
	index: u64,
	records: std::vec::IntoIter<Value>,
	at: moq_net::Timestamp,
}

#[uniffi::export]
impl MoqJsonWindowConsumer {
	/// Subscribe to the track `name` on `broadcast` and read it as a JSON window track.
	///
	/// On a cold on-demand path, its first read follows the claim onto the job it started, as
	/// every read of `broadcast` does.
	///
	/// The consumer owns its subscription, asking for `subscription` (null for moq-net's defaults):
	/// a read waits for it to resolve and fails if it cannot. A stated `delay.min` is refused as
	/// unsupported. It subscribes again when its newest group is lost, and never repeats a change.
	/// Reads a compressed track the same as a plain one.
	#[uniffi::constructor(default(subscription = None))]
	pub fn new(
		broadcast: &MoqBroadcastConsumer,
		name: String,
		subscription: Option<MoqSubscription>,
	) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let reader = Reader::new(broadcast, name, subscription, |track, subscription| {
			let mut config = moq_json::window::consumer::Config::default();
			config.subscription = subscription;
			moq_json::window::Consumer::new(track, config)
		})?;
		Ok(Arc::new(Self {
			reads: Polled::new(WindowReads {
				reader,
				checkpoint: None,
			})
			.supervised(broadcast.driver.clone()),
		}))
	}

	/// Get the next change to the window. Returns `None` once the track ends.
	///
	/// Group rolls never surface: a restated record this reader already has yields nothing.
	pub async fn next(&self) -> Result<Option<MoqJsonWindowTimed>, MoqError> {
		use moq_json::{Timed, window::Event};

		let event = self
			.reads
			.wait(|reads, waiter| {
				loop {
					if let Some(batch) = &mut reads.checkpoint {
						let value = batch.records.next().expect("nonempty window checkpoint");
						let push = Timed::new(
							Event::Push {
								index: batch.index,
								value,
							},
							batch.at,
						);
						batch.index += 1;
						if batch.records.len() == 0 {
							reads.checkpoint = None;
						}
						return Poll::Ready(Ok(Some(push)));
					}
					let consumer = ready!(reads.reader.poll_reading(waiter))?;
					let next = ready!(consumer.poll_next(waiter))?;
					let Some(Timed {
						value: Event::Checkpoint { index, records },
						at,
					}) = next
					else {
						return Poll::Ready(Ok(next));
					};
					reads.checkpoint = Some(WindowCheckpoint {
						index,
						records: records.into_iter(),
						at,
					});
				}
			})
			.await?;
		MoqJsonWindowTimed::new(event)
	}

	/// Cancel all current and future `next()` calls.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}
