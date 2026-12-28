//! Generic JSON tracks over the FFI boundary.
//!
//! Wraps [`moq_json`] so native callers can publish and consume JSON on a track, in one of three
//! modes: `snapshot` (lossy latest-value, RFC 7396 merge-patch deltas), `stream` (lossless
//! append-log), or `window` (a sliding run of records pushed at the back and popped from the
//! front). Each type is constructed from the track it wraps, so a track accepted from a request
//! works as well as one created by name. Values cross the boundary as JSON strings; the caller
//! parses and serializes on its own side.

use std::sync::Arc;
use std::task::{Poll, ready};

use serde_json::Value;

use crate::consumer::{MoqBroadcastConsumer, MoqTrackConsumer};
use crate::demand::MoqTrackDemand;
use crate::error::MoqError;
use crate::ffi::{Poisonable, Polled};
use crate::join::Join;
use crate::media::MoqTimestamp;
use crate::producer::{Child, Children, MoqBroadcastProducer, MoqTrackProducer};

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

/// Options for a JSON snapshot consumer's subscription, mirroring
/// [`moq_json::snapshot::consumer::Config`].
///
/// A null config means priority 0 and a zero delay. Uniffi can't default a duration, so Kotlin
/// names `delay` in a config it builds, while the Python, Go, and Swift wrappers default it to
/// zero.
#[derive(Clone, Copy, Debug, uniffi::Record)]
pub struct MoqJsonSnapshotConsumerConfig {
	/// Delivery priority of the subscription, higher first, as
	/// [`MoqRange::priority`](crate::consumer::MoqRange::priority).
	#[uniffi(default = 0)]
	pub priority: i8,
	/// The reader's playout delay behind the live edge, the subscription's `delay.min` and
	/// `delay.max`. Zero skips a snapshot the moment a newer one arrives. A reader that holds each
	/// snapshot until media reaches its timestamp sets its delay, so a superseded snapshot it may
	/// still need stays deliverable that long and `next()` yields it.
	pub delay: std::time::Duration,
}

impl From<MoqJsonSnapshotConsumerConfig> for moq_json::snapshot::consumer::Config {
	fn from(config: MoqJsonSnapshotConsumerConfig) -> Self {
		let mut out = Self::default();
		out.priority = config.priority;
		out.delay = config.delay;
		out
	}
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
		let consumer = moq_json::snapshot::consumer::Config::default();
		assert_eq!(consumer.priority, 0, "update #[uniffi(default)] on priority");
		let window = moq_json::window::Config::default();
		assert_eq!(
			window.checkpoint_records, None,
			"update #[uniffi(default)] on MoqJsonWindowConfig::checkpoint_records"
		);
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
/// broadcast does not carry. A finished track has left its family, so its owner cannot be
/// checked, and it takes no new records anyway.
fn same_broadcast(state: &crate::producer::BroadcastProducer, family: Option<&Children>) -> Result<(), MoqError> {
	match family {
		Some(family) if family.same(&state.children) => Ok(()),
		Some(_) => Err(MoqError::Codec {
			reason: "the track belongs to another broadcast".into(),
		}),
		None => Err(MoqError::Codec {
			reason: "the track already finished".into(),
		}),
	}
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
		let this = track.adopt(|track, family| {
			let producer = broadcast.with_state(|state| {
				same_broadcast(state, family)?;
				Ok(state.catalog.json_snapshot::<Value>(track, config)?)
			})?;
			Ok(Self {
				inner: Arc::new(std::sync::Mutex::new(Some(producer))),
				alive: kio::Producer::new(()),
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
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let producer = self.inner.lock().checked()?.take().ok_or(MoqError::Closed)?;
		let _ = self.alive.close();
		producer.finish()?;
		Ok(())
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
	reads: Polled<Snapshot>,
}

/// A snapshot track's reader, once its subscription answers.
#[expect(
	clippy::large_enum_variant,
	reason = "one per consumer, opening only until its first read answers"
)]
enum Snapshot {
	/// Opening through the broadcast's binding, which follows a cold on-demand claim onto its job.
	Opening(moq_mux::binding::Open<SnapshotOpening>),
	Reading(moq_json::snapshot::Consumer<Value>),
	/// The subscription failed during construction, surfaced on the first read.
	Failed(moq_mux::Error),
}

impl Snapshot {
	fn poll_reading(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<&mut moq_json::snapshot::Consumer<Value>, MoqError>> {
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

/// Opens a snapshot reader on a track at once, answering when the reader's own subscription
/// resolves, so it subscribes without first waiting for the track's info.
struct SnapshotOpening(Option<moq_json::snapshot::Consumer<Value>>);

impl kio::Task for SnapshotOpening {
	type Output = moq_mux::Result<moq_json::snapshot::Consumer<Value>>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		ready!(self.0.as_mut().expect("answers once").poll_info(waiter))?;
		Poll::Ready(Ok(self.0.take().expect("answers once")))
	}
}

#[uniffi::export]
impl MoqJsonSnapshotConsumer {
	/// Subscribe to the track `name` on `broadcast` and read it as a JSON snapshot track (lossy
	/// latest-value).
	///
	/// On a cold on-demand path, its first read follows the claim onto the job it started, as
	/// every read of `broadcast` does.
	///
	/// The consumer owns its subscription, at `config`'s priority and delay (null for priority 0 and
	/// a zero delay): a read waits for it to resolve and fails if it cannot. Reads a compressed
	/// track the same as a plain one.
	#[uniffi::constructor(default(config = None))]
	pub fn new(
		broadcast: &MoqBroadcastConsumer,
		name: String,
		config: Option<MoqJsonSnapshotConsumerConfig>,
	) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let config: moq_json::snapshot::consumer::Config = config.map(Into::into).unwrap_or_default();
		let snapshot = match broadcast.routed_binding()? {
			Some(binding) => {
				let mut open = binding
					.open(move |broadcast| {
						Ok(SnapshotOpening(Some(moq_json::snapshot::Consumer::new(
							broadcast.track(&name)?,
							config.clone(),
						))))
					})
					.into_inner();
				// Start the subscription now so publisher demand is visible before the first read.
				match open.poll_ok(&kio::Waiter::noop()) {
					Poll::Ready(Ok((_, consumer))) => Snapshot::Reading(consumer),
					Poll::Ready(Err(err)) => Snapshot::Failed(err),
					Poll::Pending => Snapshot::Opening(open),
				}
			}
			None => Snapshot::Reading(moq_json::snapshot::Consumer::new(broadcast.inner.track(&name)?, config)),
		};
		Ok(Arc::new(Self {
			reads: Polled::new(snapshot).supervised(broadcast.driver.clone()),
		}))
	}

	/// Get the next state in order. Returns `None` once the track ends.
	///
	/// Skips every group a newer one supersedes.
	pub async fn next(&self) -> Result<Option<MoqJsonValue>, MoqError> {
		let value = self
			.reads
			.wait(|snapshot, waiter| {
				let consumer = ready!(snapshot.poll_reading(waiter))?;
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
			.wait(|snapshot, waiter| {
				let consumer = ready!(snapshot.poll_reading(waiter))?;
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
}

impl Child for MoqJsonStreamProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		let producer = self.inner.lock().recover().take();
		drop(producer);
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
		track.adopt(|track, family| {
			let producer = broadcast.with_state(|state| {
				same_broadcast(state, family)?;
				Ok(state.catalog.json_stream::<Value>(track, config)?)
			})?;
			Ok(Self {
				inner: std::sync::Mutex::new(Some(producer)),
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
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let producer = self.inner.lock().checked()?.take().ok_or(MoqError::Closed)?;
		producer.finish()?;
		Ok(())
	}
}

/// Consumes an ordered log of JSON records, yielding every record in order.
#[derive(uniffi::Object)]
pub struct MoqJsonStreamConsumer {
	reads: Polled<(moq_json::stream::Consumer<Value>, Join)>,
}

#[uniffi::export]
impl MoqJsonStreamConsumer {
	/// Read `track` as a JSON stream track (lossless append-log).
	///
	/// Reads a compressed track the same as a plain one. Takes over `track`, whose handle is
	/// closed afterward; errors if it has already read a group.
	#[uniffi::constructor]
	pub fn new(track: &MoqTrackConsumer) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let (track, join, driver) = track.take()?;
		let consumer = moq_json::stream::Consumer::<Value>::new(track, Default::default());
		Ok(Arc::new(Self {
			reads: Polled::new((consumer, join)).supervised(driver),
		}))
	}

	/// Get the next record. Returns `None` once the track ends.
	pub async fn next(&self) -> Result<Option<MoqJsonValue>, MoqError> {
		let value = self
			.reads
			.wait(|(consumer, _), waiter| Poll::Ready(Ok(ready!(consumer.poll_next(waiter))?)))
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

	/// The broadcast's children, which keep the finished window so a late subscriber still finds
	/// it. `None` when the track had already finished before this handle took it.
	family: Option<Children>,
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
		let this = track.adopt(|track, family| {
			if track.info().timescale.is_none() {
				return Err(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch).into());
			}
			Ok(Self {
				inner: Arc::new(std::sync::Mutex::new(Some(moq_json::window::Producer::new(
					track, config,
				)))),
				alive: kio::Producer::new(()),
				family: family.cloned(),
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
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let producer = self.inner.lock().checked()?.take().ok_or(MoqError::Closed)?;
		let _ = self.alive.close();
		let finished = producer.finish()?;
		if let Some(family) = &self.family {
			family.keep(finished);
		}
		Ok(())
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
	consumer: moq_json::window::Consumer<Value>,
	_join: Join,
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
	/// Read `track` as a JSON window track.
	///
	/// Reads a compressed track the same as a plain one. Takes over `track`, whose handle is
	/// closed afterward; errors if it has already read a group.
	#[uniffi::constructor]
	pub fn new(track: &MoqTrackConsumer) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let (track, join, driver) = track.take()?;
		let consumer = moq_json::window::Consumer::<Value>::new(track, Default::default());
		Ok(Arc::new(Self {
			reads: Polled::new(WindowReads {
				consumer,
				_join: join,
				checkpoint: None,
			})
			.supervised(driver),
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
					let next = ready!(reads.consumer.poll_next(waiter))?;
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
