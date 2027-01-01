//! Publish broadcasts, tracks, and groups.

use moq_net::frame::Frame;
use std::sync::Arc;
use std::task::{Poll, ready};

use moq_mux::catalog::hang::Extra;

use crate::consumer::{
	MoqBroadcastConsumer, MoqGroupConsumer, MoqOrder, MoqOrderedTrackConsumer, MoqSubscription, MoqTrackConsumer,
};
use crate::demand::MoqTrackDemand;
use crate::error::MoqError;
use crate::ffi::{Background, OneShot, Poisonable, Polled};
use crate::media::MoqFrame;

/// A location within a track, mirroring [`moq_net::track::Position`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqPosition {
	/// The group start.
	pub group: u64,
	/// The frame index within the group, numbered from 0 in write order.
	pub frame: u64,
}

impl From<moq_net::track::Position> for MoqPosition {
	fn from(position: moq_net::track::Position) -> Self {
		Self {
			group: position.group,
			frame: position.frame,
		}
	}
}

/// Publisher-side track properties, mirroring [`moq_net::track::Info`].
///
/// Construct with the fields you care about; the rest use raw-track defaults
/// (priority 0, untimed, uncompressed). A null record uses moq-net's zero `max_age` too.
/// Uniffi can't default a duration, so Kotlin and Swift name `max_age`, the Python and Go
/// wrappers default an omitted one to zero, and a bare C++ record leaves it unset, as
/// [`MoqDelay`](crate::consumer::MoqDelay) does.
#[derive(Clone, uniffi::Record)]
pub struct MoqTrackInfo {
	/// Priority, used only to break ties between subscriptions of equal subscriber priority.
	/// Higher is more urgent; the default 0 is the midpoint.
	#[uniffi(default = 0)]
	pub priority: i8,
	/// How long a superseded group stays fresh, or null for no publisher limit, leaving only
	/// the cache to bound how long one is served. Zero serves only the live edge. The
	/// publisher-side half of [`MoqDelay::max`](crate::consumer::MoqDelay::max), which reads
	/// null the same way.
	pub max_age: Option<std::time::Duration>,
	/// When a subscriber asks for a new group, which the publisher hears through
	/// [`MoqTrackDemand::refresh`](crate::demand::MoqTrackDemand::refresh). The default never
	/// asks.
	#[uniffi(default)]
	pub refresh: MoqTrackRefresh,
	/// Per-frame timescale in ticks per second, or null for an untimed track.
	#[uniffi(default = None)]
	pub timescale: Option<u64>,
	/// How each group is compressed on the wire to peers that support it, or null to send
	/// frames as written. Readers always see the original frames.
	#[uniffi(default = None)]
	pub compression: Option<Arc<MoqCompression>>,
}

/// When a subscriber asks a track's publisher for a new group, mirroring
/// [`moq_net::track::Refresh`]. The default asks for nothing.
///
/// A track opting in starts each group with an independent frame (a keyframe or a snapshot), so
/// a new group is something the publisher can make on request. A live join asks once the newest
/// group outweighs `ratio`, or on any join without one. Either way the request waits out
/// `interval`, which caps how often the publisher makes groups however many subscribers ask.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct MoqTrackRefresh {
	/// How many times its first frame a group's later bytes may grow before a joining subscriber
	/// asks for a new group. Zero asks on any join once a frame follows the first; null leaves
	/// joins to `interval` alone.
	#[uniffi(default = None)]
	pub ratio: Option<u32>,
	/// How long after the newest group arrived a request may ask for another, or null for no
	/// wait. A request made sooner takes effect then. Sent as milliseconds.
	#[uniffi(default = None)]
	pub interval: Option<std::time::Duration>,
}

impl From<MoqTrackRefresh> for moq_net::track::Refresh {
	fn from(refresh: MoqTrackRefresh) -> Self {
		moq_net::track::Refresh::default()
			.with_ratio(refresh.ratio)
			.with_interval(refresh.interval)
	}
}

impl From<moq_net::track::Refresh> for MoqTrackRefresh {
	fn from(refresh: moq_net::track::Refresh) -> Self {
		Self {
			ratio: refresh.ratio,
			interval: refresh.interval.map(crate::ffi::duration),
		}
	}
}

/// How a track's frames are compressed, mirroring [`moq_net::track::Compression`]; an
/// uncompressed track has none.
///
/// An immutable object so adding a compression later does not break callers switching over a
/// closed enum. Compare a received one by [`name`](Self::name).
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqCompression(moq_net::track::Compression);

#[uniffi::export]
impl MoqCompression {
	/// Each group is one DEFLATE stream, which suits small, repetitive frames like JSON.
	#[uniffi::constructor]
	pub fn deflate() -> Arc<Self> {
		Arc::new(Self(moq_net::track::Compression::Deflate))
	}

	/// The compression's lowercase name, such as `deflate`.
	pub fn name(&self) -> String {
		match self.0 {
			moq_net::track::Compression::Deflate => "deflate".into(),
			// A compression added to moq-net before this binding names it.
			other => format!("{other:?}").to_lowercase(),
		}
	}
}

impl TryFrom<MoqTrackInfo> for moq_net::track::Info {
	type Error = MoqError;

	fn try_from(info: MoqTrackInfo) -> Result<Self, MoqError> {
		let mut out = moq_net::track::Info::default()
			.with_priority(info.priority)
			.with_refresh(info.refresh.into())
			.with_max_age(info.max_age);
		if let Some(ticks) = info.timescale {
			let scale = moq_net::Timescale::new(ticks).map_err(|_| MoqError::Codec {
				reason: format!("invalid timescale: {ticks}"),
			})?;
			out = out.with_timescale(scale);
		}
		let compression = info
			.compression
			.map_or(moq_net::track::Compression::None, |compression| compression.0);
		Ok(out.with_compression(compression))
	}
}

fn raw_track_info(info: Option<MoqTrackInfo>) -> Result<moq_net::track::Info, MoqError> {
	info.map(moq_net::track::Info::try_from)
		.transpose()
		.map(|info| info.unwrap_or_default())
}

impl From<&moq_net::track::Info> for MoqTrackInfo {
	fn from(info: &moq_net::track::Info) -> Self {
		Self {
			priority: info.priority,
			max_age: info.max_age.map(crate::ffi::duration),
			refresh: info.refresh.into(),
			timescale: info.timescale.map(|timescale| timescale.as_u64()),
			compression: (info.compression != moq_net::track::Compression::None)
				.then(|| Arc::new(MoqCompression(info.compression))),
		}
	}
}

// ---- UniFFI Objects ----

/// What an open broadcast publishes through, under its [`Owner`]'s lock.
pub(crate) struct BroadcastProducer {
	pub(crate) broadcast: moq_net::broadcast::Producer,
	// Carries the untyped `Extra` extension so callers can attach application catalog
	// sections by name (the only extension shape that crosses the FFI boundary).
	pub(crate) catalog: moq_mux::catalog::Producer<Extra>,
	// Core timebases own catalog outputs, so the broadcast holds them and binding handles stay weak.
	pub(crate) timebases: std::collections::HashMap<usize, moq_mux::catalog::Timebase<Extra>>,
	pub(crate) driver: Background,
	/// Set by [`MoqMediaCatalogProducer::finish`](crate::media::MoqMediaCatalogProducer::finish): the
	/// catalog is final, so a close leaves it alone.
	pub(crate) ended: bool,
}

/// A handle publishing tracks on a broadcast, which its broadcast releases on close.
///
/// `Send + Sync`, since any thread may close a broadcast.
pub(crate) trait Child: Send + Sync {
	/// Release whatever this handle still publishes, as dropping it would, so later calls fail
	/// with `Closed`, then its [`Hold`]. Every clone of its producers must go with it, or the
	/// track stays open.
	///
	/// A track that already finished ends at its declared end.
	fn close(&self);

	/// Whether this only serves a track's fills, which a close ends before releasing any
	/// producer: the release could otherwise end its wait with the track's verdict first.
	fn serves(&self) -> bool {
		false
	}
}

/// What an open broadcast holds of the handles publishing on it.
#[derive(Default)]
struct Children {
	/// Handles that may still publish, ended on close. Weak, since each holds the [`Owner`].
	open: Vec<std::sync::Weak<dyn Child>>,
	/// Finished producers, kept so a late subscriber still finds their tracks.
	kept: Vec<Box<dyn Send>>,
}

/// What keeps one broadcast live: its route, if it has one, and the broadcast itself.
///
/// Every handle publishing on the broadcast shares it, most through a [`Hold`], so a garbage
/// collector taking one of them never takes the broadcast offline under another. Dropping the last
/// retracts the route and releases the broadcast. An explicit end comes sooner: a cancel releases
/// the route alone, and [`close`](Self::close) ends every handle.
///
/// Nothing in here points back at it, so it cannot keep itself alive.
pub(crate) struct Owner {
	/// Shared with the [`MoqRoute`](crate::origin::MoqRoute); `None` for a standalone broadcast.
	route: Option<Arc<Polled<moq_net::origin::Route>>>,
	pub(crate) state: std::sync::Mutex<BroadcastState>,
	closed: std::sync::Condvar,
	/// `None` once the broadcast closed: its children ended and new ones are refused.
	///
	/// A child that drops without finishing releases its track, which ends cleanly while nobody wants
	/// it, and closing the broadcast releases every child still open. Only finished tracks outside catalog history
	/// need a producer here for late subscribers.
	children: std::sync::Mutex<Option<Children>>,
}

pub(crate) enum BroadcastState {
	Open(Box<BroadcastProducer>),
	Closing(std::thread::ThreadId),
	Closed,
}

impl BroadcastState {
	pub(crate) fn open(&mut self) -> Option<&mut BroadcastProducer> {
		match self {
			Self::Open(state) => Some(state),
			Self::Closing(_) | Self::Closed => None,
		}
	}
}

impl Owner {
	#[cfg(test)]
	pub(crate) fn parked(&self) -> usize {
		self.children.lock().unwrap().as_ref().unwrap().kept.len()
	}

	/// Own `broadcast` and the `route` announcing it, attaching the catalog track every FFI
	/// broadcast carries.
	fn new(
		mut broadcast: moq_net::broadcast::Producer,
		route: Option<Arc<Polled<moq_net::origin::Route>>>,
		driver: Background,
	) -> Result<Arc<Self>, MoqError> {
		let config =
			moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<Extra>::default());
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config)?;
		Ok(Arc::new(Self {
			route,
			state: std::sync::Mutex::new(BroadcastState::Open(Box::new(BroadcastProducer {
				broadcast,
				catalog,
				timebases: Default::default(),
				driver,
				ended: false,
			}))),
			closed: std::sync::Condvar::new(),
			children: std::sync::Mutex::new(Some(Children::default())),
		}))
	}

	/// Run `f` against the open broadcast and catalog. Errors with
	/// [`MoqError::Closed`] if `close()` has already run. Used by
	/// sibling modules (e.g. `audio`) that need joint access.
	pub(crate) fn with_state<R>(
		&self,
		f: impl FnOnce(&mut BroadcastProducer) -> Result<R, MoqError>,
	) -> Result<R, MoqError> {
		// Declared before the lock so it drops after: a reader `f` wakes, such as through a catalog
		// edit, may resume inline and call back into this broadcast.
		let _hold = kio::hold();
		let mut guard = self.state.lock().checked()?;
		let state = guard.open().ok_or(MoqError::Closed)?;
		state.driver.check()?;
		let result = f(state);
		state.driver.check()?;
		result
	}

	/// Register a new child so a close releases it. Once the broadcast closed, the child is
	/// released and refused with `Closed`.
	pub(crate) fn adopt<T: Child + 'static>(&self, child: Arc<T>) -> Result<Arc<T>, MoqError> {
		let mut children = self.children.lock().checked()?;
		if let Some(Children { open, .. }) = &mut *children {
			open.retain(|child| child.strong_count() > 0);
			let weak: std::sync::Weak<dyn Child> = Arc::downgrade(&child) as _;
			open.push(weak);
			return Ok(child);
		}
		drop(children);
		child.close();
		Err(MoqError::Closed)
	}

	/// Whether the broadcast closed, ending its children.
	pub(crate) fn is_closed(&self) -> bool {
		self.children.lock().recover().is_none()
	}

	/// Keep a finished producer until the broadcast ends, or drop it now if it already has.
	pub(crate) fn keep(&self, producer: impl Send + 'static) {
		let producer: Box<dyn Send> = Box::new(producer);
		if let Some(Children { kept, .. }) = &mut *self.children.lock().recover() {
			kept.push(producer);
		}
	}

	/// Release every open child, then let go of the finished ones.
	fn close_children(&self) {
		let children = self.children.lock().recover().take();
		let Some(Children { open, kept }) = children else {
			return;
		};
		// Outside the lock: a child's own finish keeps into it while holding the child's lock.
		let (handlers, producers): (Vec<_>, Vec<_>) = open
			.iter()
			.filter_map(std::sync::Weak::upgrade)
			.partition(|child| child.serves());
		for child in handlers.into_iter().chain(producers) {
			child.close();
		}
		drop(kept);
	}

	/// End the broadcast and every child. A no-op once it ended.
	fn close(&self) -> Result<(), MoqError> {
		// An inline reader can call back on this thread. Only other threads can wait
		// for shutdown, which itself needs that reader to return.
		let owner = std::thread::current().id();
		let mut guard = self
			.closed
			.wait_while(
				self.state.lock().recover(),
				|state| matches!(state, BroadcastState::Closing(id) if *id != owner),
			)
			.recover();
		if !matches!(*guard, BroadcastState::Open(_)) {
			return Ok(());
		}

		// Signal after even the last producer drops, including on error or unwind.
		struct Complete<'a>(&'a Owner);
		impl Drop for Complete<'_> {
			fn drop(&mut self) {
				*self.0.state.lock().recover() = BroadcastState::Closed;
				self.0.closed.notify_all();
			}
		}
		let _complete = Complete(self);
		let BroadcastState::Open(mut state) = std::mem::replace(&mut *guard, BroadcastState::Closing(owner)) else {
			unreachable!()
		};
		drop(guard);
		// A call that panicked mid-edit may have torn the catalog, but the broadcast still ends.
		let poisoned = self.state.is_poisoned();

		// The broadcast first, so a track it releases next reads to its readers as the broadcast
		// leaving rather than as a renewal to wait on, then its children, so none outlives it, and
		// both before the catalog so they end even if finalizing the catalog fails.
		state.broadcast.close();
		self.close_children();
		let result = match state.ended {
			_ if poisoned => Err(crate::ffi::panic_error()),
			true => Ok(()),
			false => state.catalog.finish().map_err(Into::into),
		};
		state.driver.check()?;
		result
	}
}

impl Drop for Owner {
	/// The last publishing handle dropped: retract the route, then release the broadcast.
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		if let Some(route) = &self.route {
			route.cancel();
		}
		// No child is left to end, as each held this.
		drop(self.children.get_mut().recover().take());
		drop(std::mem::replace(
			self.state.get_mut().recover(),
			BroadcastState::Closed,
		));
	}
}

/// One handle's share of its broadcast's [`Owner`], which closing the handle lets go of before the
/// host drops it.
///
/// Declare it after the handle's producers, so the track they release ends before the broadcast
/// this may take down. Release it holding no lock, for the same teardown.
pub(crate) struct Hold(std::sync::Mutex<Option<Arc<Owner>>>);

impl Hold {
	pub(crate) fn new(owner: &Arc<Owner>) -> Self {
		Self(std::sync::Mutex::new(Some(owner.clone())))
	}

	/// The broadcast's owner, or `Closed` once released. Taken before a lock it must outlive.
	pub(crate) fn owner(&self) -> Result<Arc<Owner>, MoqError> {
		self.0.lock().recover().clone().ok_or(MoqError::Closed)
	}

	/// Let go of the broadcast, ending it if no other handle publishes on it.
	pub(crate) fn release(&self) {
		let owner = self.0.lock().recover().take();
		drop(owner);
	}
}

/// A broadcast in which tracks can be published.
///
/// It stays live, and announced by the route that owns it, while any handle publishing on it is
/// held: this one, the route, its catalog, or any track producer or request handler. Dropping the
/// last of them takes it offline, as [`close`](Self::close) does at once however many are held.
///
/// Finishing a media, audio, video, JSON, or datagram producer lets go of the broadcast too, even
/// while its handle is held. A finished `MoqTrackProducer` or `MoqMediaCatalogProducer` still
/// keeps it live.
#[derive(uniffi::Object)]
pub struct MoqBroadcastProducer {
	pub(crate) owner: Arc<Owner>,
}

/// A handler for requests for tracks in a broadcast.
#[derive(uniffi::Object)]
pub struct MoqBroadcastRequests {
	reads: Polled<moq_net::broadcast::Requests>,
	driver: Background,
	hold: Hold,
}

/// Serves on-demand fetches of uncached groups for one track.
#[derive(uniffi::Object)]
pub struct MoqTrackRequests {
	// Broadcast close takes the handler. Explicit cancellation ends the Polled itself.
	reads: Polled<Option<FillHandler>>,
	hold: Hold,
}

struct FillHandler {
	requests: moq_net::track::Requests,
	/// Dropping the handler wakes every parked fill call, even on an unaccepted request.
	ended: kio::Producer<()>,
}

impl MoqTrackRequests {
	/// Register even handlers on requests that haven't been accepted yet.
	fn child(inner: moq_net::track::Requests, owner: &Arc<Owner>) -> Result<Arc<Self>, MoqError> {
		owner.adopt(Arc::new(Self {
			reads: Polled::new(Some(FillHandler {
				requests: inner,
				ended: kio::Producer::new(()),
			})),
			hold: Hold::new(owner),
		}))
	}

	fn with_requests<T>(&self, f: impl FnOnce(&moq_net::track::Requests) -> T) -> Result<T, MoqError> {
		self.reads
			.peek(|handler| handler.as_ref().map(|handler| f(&handler.requests)))
			.flatten()
			.ok_or(MoqError::Cancelled)
	}
}

impl Child for MoqTrackRequests {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		drop(self.reads.peek_mut(Option::take));
		self.hold.release();
	}

	fn serves(&self) -> bool {
		true
	}
}

impl MoqBroadcastProducer {
	/// Wrap a standalone `moq_net::broadcast::Producer`.
	pub(crate) fn from_inner(broadcast: moq_net::broadcast::Producer, driver: Background) -> Result<Self, MoqError> {
		let owner = Owner::new(broadcast, None, driver)?;
		Ok(Self { owner })
	}

	/// Wrap the broadcast `route` announces, which stays announced while any handle publishes on it.
	pub(crate) fn routed(
		broadcast: moq_net::broadcast::Producer,
		route: Arc<Polled<moq_net::origin::Route>>,
		driver: Background,
	) -> Result<Self, MoqError> {
		let owner = Owner::new(broadcast, Some(route), driver)?;
		Ok(Self { owner })
	}

	#[cfg(test)]
	pub(crate) fn consume_inner(&self) -> Result<moq_net::broadcast::Consumer, MoqError> {
		self.with_state(|state| Ok(state.broadcast.consume()))
	}

	/// [`Owner::with_state`] on this broadcast.
	pub(crate) fn with_state<R>(
		&self,
		f: impl FnOnce(&mut BroadcastProducer) -> Result<R, MoqError>,
	) -> Result<R, MoqError> {
		self.owner.with_state(f)
	}
}

#[uniffi::export]
impl MoqBroadcastProducer {
	/// Create a consumer that reads from this broadcast's tracks.
	pub fn consume(&self) -> Result<Arc<MoqBroadcastConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		self.with_state(|state| {
			Ok(Arc::new(MoqBroadcastConsumer::standalone(
				state.broadcast.consume(),
				state.driver.clone(),
			)))
		})
	}

	/// Create a dynamic producer that yields tracks requested by subscribers.
	///
	/// Hold the returned object for as long as missing track requests should be
	/// accepted. Dropping it makes future subscriptions to unknown tracks fail.
	pub fn requests(&self) -> Result<Arc<MoqBroadcastRequests>, MoqError> {
		let _guard = crate::ffi::enter();
		self.with_state(|state| {
			Ok(Arc::new(MoqBroadcastRequests {
				reads: Polled::new(state.broadcast.requests()).supervised(state.driver.clone()),
				driver: state.driver.clone(),
				hold: Hold::new(&self.owner),
			}))
		})
	}

	/// Create a standalone broadcast, not attached to any origin.
	///
	/// Use it for local pub/sub via [`consume`](Self::consume). To publish at a path, use
	/// [`MoqOriginProducer::route`](crate::origin::MoqOriginProducer::route) instead.
	///
	/// No origin collects its cache, so it drives its own until it closes: that is what fires a
	/// refresh deferred by its track's interval.
	#[uniffi::constructor]
	pub fn new() -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let driver = Background::driver(PoolDriver(broadcast.info().pool.downgrade()));
		Ok(Arc::new(Self::from_inner(broadcast, driver)?))
	}

	/// Create a track for arbitrary byte payloads, no codec or container.
	///
	/// Same pattern as moq-boy's `status` and `command` tracks: raw UTF-8/JSON
	/// bytes written directly to moq-lite groups with no media framing. `info` sets
	/// track properties (priority, max age, timescale); omit for defaults.
	///
	/// Errors with `Duplicate` while a live track holds the name, including one a request handler
	/// served whose last producer was released while read and whose handler took its renewal. A
	/// renewal still queued is served by this: with another `info`, its readers end with
	/// `MalformedTrack` and the new track takes the name. A track published here is never asked for
	/// again: released unfinished while read, its readers read `Dropped`.
	pub fn publish_track(&self, name: String, info: Option<MoqTrackInfo>) -> Result<Arc<MoqTrackProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		self.with_state(|state| {
			let info = raw_track_info(info)?;
			let track = state
				.broadcast
				.create_track(name, Some(info))
				.ok_or(MoqError::Duplicate)?;
			MoqTrackProducer::child(track, &self.owner)
		})
	}

	/// End the broadcast for good: retract it, serve no new tracks, and finalize the catalog.
	///
	/// Every track handle still open on it is released, as closing it would be, and its later
	/// calls fail with `Closed`. Finish a track first to end it cleanly. Every later call on this producer fails with `Closed`; closing again is a no-op.
	pub fn close(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.owner.close()
	}
}

/// Collects a standalone broadcast's cache pool, which no origin drives, so its wall-clock
/// deadlines fire.
///
/// Runs while anything still caches into the pool: the broadcast or a reader. Holding it weakly, it
/// ends at the first poll after the last of them drops, which the pool's periodic sweep bounds.
struct PoolDriver(moq_net::cache::PoolWeak);

impl moq_net::clock::Driver for PoolDriver {
	fn poll(
		&mut self,
		now: moq_net::clock::Instant,
		waiter: &kio::Waiter,
	) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
		let pool = self.0.upgrade().ok_or(moq_net::Error::Closed)?;
		Ok(pool.poll(now, waiter))
	}
}

// ---- Broadcast Requests ----

#[uniffi::export]
impl MoqBroadcastRequests {
	/// Wait for the next subscriber-requested track.
	///
	/// Returns a [`MoqTrackRequest`]: accept it for raw writes with
	/// [`MoqTrackRequest::accept`], publish media onto it with
	/// [`crate::media::MoqMediaTrackProducer::audio`], or reject it with
	/// [`MoqTrackRequest::reject`]. The requesting subscriber stays pending until then.
	///
	/// Returns `None` once the broadcast closes, and an error if it fails.
	pub async fn requested_track(&self) -> Result<Option<Arc<MoqTrackRequest>>, MoqError> {
		// Hand back the un-accepted request, mirroring `moq_net::broadcast::Requests`: the caller
		// accepts it (raw, at a chosen timescale) or publishes media onto it (importer accepts).
		// The subscriber's subscribe stays pending until then.
		let request = self
			.reads
			.wait(|requests, waiter| {
				Poll::Ready(match ready!(requests.poll_requested_track(waiter)) {
					Ok(request) => Ok(Some(request)),
					Err(moq_net::Error::Closed) => Ok(None),
					Err(err) => Err(err.into()),
				})
			})
			.await?;
		let Some(request) = request else { return Ok(None) };
		// Released by a cancel since, whose call this is.
		let owner = self.hold.owner().map_err(|_| MoqError::Cancelled)?;
		Ok(Some(Arc::new(MoqTrackRequest::new(request, owner))))
	}

	/// Create an on-demand handler for datagram tracks.
	pub fn datagrams(&self) -> Result<Arc<crate::datagram::MoqDatagramRequests>, MoqError> {
		let _guard = crate::ffi::enter();
		let owner = self.hold.owner()?;
		let requests = self
			.reads
			.peek(|requests| requests.datagrams())
			.ok_or(MoqError::Closed)?;
		Ok(Arc::new(crate::datagram::MoqDatagramRequests::new(
			requests,
			&owner,
			self.driver.clone(),
		)))
	}

	/// Cancel all current and future `requested_track()` calls.
	///
	/// Terminal: the dynamic broadcast is released here, not when the handle is, so any pending
	/// request is rejected.
	pub fn cancel(&self) {
		self.reads.cancel();
		self.hold.release();
	}
}

// ---- Track Requests ----

#[uniffi::export]
impl MoqTrackRequests {
	/// Wait for the next run of groups readers miss: a fetch of an uncached group, or
	/// history a subscription reads that the cache no longer holds.
	///
	/// Cached groups are served without reaching this method. A reader's time start that no
	/// cached group places asks for the group starting at that time, as any other.
	///
	/// Returns `None` when the broadcast closes, or when a reader still on the track renews it,
	/// whose next producer's own handler serves it. This handler doesn't keep the track live: once
	/// the track's last producer drops, finished or not, it goes on serving the groups below
	/// where the track ended until then. An abort returns the track's error. Explicit
	/// [cancellation](Self::cancel) returns [`MoqError::Cancelled`].
	pub async fn requested_fill(&self) -> Result<Option<Arc<MoqFill>>, MoqError> {
		let fill = self
			.reads
			.wait(|handler, waiter| {
				let Some(handler) = handler else {
					return Poll::Ready(Ok(None));
				};
				let _ = handler.ended.poll_closed(waiter);
				handler.requests.poll_requested_fill(waiter).map_err(Into::into)
			})
			.await?;
		let Some(fill) = fill else { return Ok(None) };
		// Released since by a cancel, or by the broadcast closing.
		match self.hold.owner() {
			Ok(owner) => Ok(Some(Arc::new(MoqFill::new(fill, &owner)))),
			Err(_) => self.reads.peek(|_| None).ok_or(MoqError::Cancelled),
		}
	}

	/// Create a group whose first frame is `frame`, starting at its timestamp, which names it,
	/// below the newest group or not: for out-of-order or replayed tracks.
	///
	/// A group below it the track never produced stays owed while this handle (or another) lives,
	/// so a reader waits on it; once the last handle is cancelled or released, those groups are
	/// skipped. A group already skipped is refused.
	pub fn create_group(&self, frame: MoqFrame) -> Result<Arc<MoqGroupProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let timestamp: moq_net::Timestamp = frame.timestamp.try_into()?;
		let group = self.with_requests(|requests| requests.create_group(Frame::new(timestamp, frame.payload)))??;
		Ok(Arc::new(MoqGroupProducer::from_inner(group)))
	}

	/// Declare that groups `start` up to the exclusive `end` will never be produced, below the
	/// newest group or not.
	///
	/// Readers waiting on them move past without ending, and a relay forwards the skip. A skip is
	/// protected while fresh by the publisher's finite Max Age, then up to 1,024 retired skip runs
	/// are retained. Once both indexes forget it, creating a group there may succeed again. A group
	/// already finished keeps what it is, and one still being written ends skipped. Keep a
	/// sufficiently long history handler authoritative for retired read verdicts and preserve
	/// skipped keys across replay.
	pub fn skip_groups(&self, start: u64, end: u64) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.with_requests(|requests| requests.skip_groups(start..end))
	}

	/// Declare that groups `start` up to the exclusive `end` will not be produced by this
	/// publisher, below the newest group or not: each drops as not found.
	///
	/// Readers waiting on them move past without ending, and a relay forwards the drop. Unlike a
	/// skip it says nothing of whether a group ever existed, so a relay still caching one keeps
	/// serving it, and a drop is not final: [`create_group`](Self::create_group) may create one
	/// again, though a reader the drop already moved past never sees it. A group already
	/// written keeps what it is. Once the track's end is declared, naming a group at or past
	/// it fails and records nothing.
	pub fn drop_groups(&self, start: u64, end: u64) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.with_requests(|requests| requests.drop_groups(start..end))??;
		Ok(())
	}

	/// Cancel all current and future `requested_fill()` calls.
	///
	/// Terminal: the dynamic track is released here, not when the handle is, so any pending
	/// fetch is rejected.
	pub fn cancel(&self) {
		self.reads.cancel();
		self.hold.release();
	}
}

/// A run of groups readers miss, mirroring [`moq_net::track::FillGroups`].
///
/// Call [`accept`](Self::accept) for each group you have and [`drop_groups`](Self::drop_groups)
/// for the rest, one group at a time as [`wanted_changed`](Self::wanted_changed) yields them;
/// [`wanted`](Self::wanted) names what is still owed, in the fill's order. Releasing
/// it names whatever is left as dropped while a reader still wants it; once nobody does, it is
/// withdrawn, so stop serving it once [`wanted`](Self::wanted) is null. Stop serving a single
/// group when [`unwanted`](Self::unwanted) resolves for it, and move on to the next. Serve the
/// fills you take concurrently: each waits on its own readers.
#[derive(uniffi::Object)]
pub struct MoqFill {
	/// The fill, held only here so [`cancel`](Self::cancel) releases it. `wanted_changed`
	/// advances its cursor; the other calls only read it.
	fill: Polled<moq_net::track::FillGroups>,
	start: moq_net::track::Position,
	floor: u64,
	end: u64,
	hold: Hold,
}

impl MoqFill {
	fn new(fill: moq_net::track::FillGroups, owner: &Arc<Owner>) -> Self {
		Self {
			start: fill.start(),
			floor: fill.floor(),
			end: fill.end(),
			fill: Polled::new(fill),
			hold: Hold::new(owner),
		}
	}
}

#[uniffi::export]
impl MoqFill {
	/// The first group to fill, and the frame within it to start from.
	pub fn start(&self) -> MoqPosition {
		self.start.into()
	}

	/// The oldest group the first group may start at: [`start`](Self::start)'s, unless that is a
	/// reader's time start no cached group places. Then the first group is the one containing
	/// that time, the newest starting at or before it, from the floor up. A handler knowing its
	/// groups only by key serves the start's key as any other; one that can tell which group
	/// holds the time, as from an index, may [`accept`](Self::accept) that group instead, or
	/// [`drop_groups`](Self::drop_groups) the start's key when none from the floor does. A drop
	/// starts the reader at the group just below the floor, at its end once that group ended
	/// whole at or before the time, or past the time when the floor is 0. Readers still want
	/// the start's key, not the group answering it, so watch [`is_wanted`](Self::is_wanted) and
	/// [`unwanted`](Self::unwanted) on the start's key while serving that group.
	pub fn floor(&self) -> u64 {
		self.floor
	}

	/// The exclusive end group.
	pub fn end(&self) -> u64 {
		self.end
	}

	/// The most urgent delivery priority among the readers waiting on it now.
	///
	/// Fails with [`MoqError::Cancelled`] after [`cancel`](Self::cancel).
	pub fn priority(&self) -> Result<i8, MoqError> {
		self.fill.peek(|fill| fill.priority()).ok_or(MoqError::Cancelled)
	}

	/// Which end to fill first now, as the readers waiting on it change.
	///
	/// Fails with [`MoqError::Cancelled`] after [`cancel`](Self::cancel).
	pub fn order(&self) -> Result<MoqOrder, MoqError> {
		self.fill.peek(|fill| fill.order().into()).ok_or(MoqError::Cancelled)
	}

	/// The next group still owed in the fill's order, or null once every group is answered,
	/// no reader waits on the fill, or it was cancelled. It does not wait for the readers;
	/// `wanted_changed` does.
	pub fn wanted(&self) -> Option<u64> {
		self.fill.peek(|fill| fill.wanted()).flatten()
	}

	/// The next group to serve: `wanted` once it changed and every group this fill accepted
	/// reached a reader, which picks it up when it next reads. Null, once the fill is done,
	/// never waits; the first call returns at once unless an accepted group has yet to reach a
	/// reader. Serve one group per call, so the fill writes no faster than its readers read.
	pub async fn wanted_changed(&self) -> Result<Option<u64>, MoqError> {
		// Polled in place: a cancelled call left unfreed must not advance the
		// watcher and swallow the change the next call waits for.
		self.fill
			.wait(|fill, waiter| Poll::Ready(Ok(ready!(fill.poll_wanted_changed(waiter)))))
			.await
	}

	/// Insert group `start` and return a producer for filling it. The first group starts
	/// at [`start`](Self::start)'s frame, so its frames keep their indices. A key from the
	/// [`floor`](Self::floor) up to the start's answers the start with that group, from its
	/// first frame. On a timed track,
	/// frame 0 must be stamped at `start`, the group's name, or its write fails.
	pub fn accept(&self, start: u64) -> Result<Arc<MoqGroupProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let group = self
			.fill
			.peek(|fill| fill.accept(start, None))
			.ok_or(MoqError::Cancelled)??
			.ok_or(moq_net::Error::Duplicate)?;
		Ok(Arc::new(MoqGroupProducer::from_inner(group)))
	}

	/// Name groups `start` up to the exclusive `end` as never to be delivered.
	pub fn drop_groups(&self, start: u64, end: u64) {
		let _guard = crate::ffi::enter();
		self.fill.peek(|fill| fill.drop_groups(start..end));
	}

	/// Whether a reader still waits for group `start` from this fill: false once every
	/// reader took it or narrowed past it, nobody waits on the fill, or it was cancelled.
	pub fn is_wanted(&self, start: u64) -> bool {
		self.fill.peek(|fill| fill.is_wanted(start)).unwrap_or(false)
	}

	/// Wait until no reader waits for group `start` from this fill, so stop serving it.
	pub async fn unwanted(&self, start: u64) -> Result<(), MoqError> {
		self.fill
			.wait(|fill, waiter| fill.poll_unwanted(start, waiter).map(Ok))
			.await
	}

	/// Release the fill here, not when the handle is, naming whatever is left as dropped
	/// while a reader still wants it. Current and future waits fail with
	/// [`MoqError::Cancelled`]; groups already accepted keep filling. Terminal.
	pub fn cancel(&self) {
		self.fill.cancel();
		self.hold.release();
	}
}

// ---- Track Request ----

/// A track requested by a subscriber that hasn't been accepted yet.
///
/// Mirrors [`moq_net::track::Request`]: [`accept`](Self::accept) it to start producing raw
/// frames, hand it to [`crate::media::MoqMediaTrackProducer::audio`] to publish media,
/// or [`reject`](Self::reject) it to fail the waiting subscriber.
#[derive(uniffi::Object)]
pub struct MoqTrackRequest {
	inner: OneShot<moq_net::track::Request>,
	owner: Arc<Owner>,
}

impl MoqTrackRequest {
	fn new(request: moq_net::track::Request, owner: Arc<Owner>) -> Self {
		Self {
			inner: OneShot::new(request),
			owner,
		}
	}

	/// Answer with a producer publishing in `owner`'s broadcast that accepts the request itself
	/// (setting the timescale), as [`crate::media::MoqMediaTrackProducer::audio`] does.
	///
	/// Refuses a request from another broadcast, whose readers would never find that catalog's
	/// rendition and which the producer would not keep live.
	pub(crate) fn answer_in<R>(
		&self,
		owner: &Arc<Owner>,
		f: impl FnOnce(moq_net::track::Request) -> Result<R, MoqError>,
	) -> Result<R, MoqError> {
		let (request, answering) = self.take_in(owner)?;
		answering.settle(f(request))
	}

	/// [`answer_in`](Self::answer_in) for an answer that awaits, settled through the returned guard.
	pub(crate) fn take_in(
		&self,
		owner: &Arc<Owner>,
	) -> Result<
		(
			moq_net::track::Request,
			crate::ffi::Answering<'_, moq_net::track::Request>,
		),
		MoqError,
	> {
		if !Arc::ptr_eq(&self.owner, owner) {
			return Err(MoqError::Codec {
				reason: "the request belongs to another broadcast".into(),
			});
		}
		// Refused rather than accepted and released, so its reader learns the broadcast left.
		if owner.is_closed() {
			self.inner.answer(|request| {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
				Ok(())
			})?;
			return Err(MoqError::Closed);
		}
		self.inner.take()
	}
}

#[uniffi::export]
impl MoqTrackRequest {
	/// The requested track name.
	pub fn name(&self) -> Result<String, MoqError> {
		self.inner.peek(|request| request.name().to_string())
	}

	/// Watch this track's subscribers, including after the request is accepted.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		self.inner.peek(|request| MoqTrackDemand::new(request.demand()))
	}

	/// Create a handler for uncached group fetches before accepting this track.
	///
	/// Obtain and retain this handle before `accept()` when the track itself was
	/// requested by a fetch. This keeps the pending group request serviceable across
	/// the transition from request to producer.
	pub fn requests(&self) -> Result<Arc<MoqTrackRequests>, MoqError> {
		let _guard = crate::ffi::enter();
		let requests = self.inner.peek(|request| request.requests())?;
		MoqTrackRequests::child(requests, &self.owner)
	}

	/// Accept the request as a raw track, fixing its [`MoqTrackInfo`] (timescale, etc.).
	///
	/// Once the broadcast closed, the request is refused with `Unroutable` and this fails with
	/// `Closed`.
	///
	/// A track asked for again, because its producer was released while read, must be accepted
	/// with the info it was published with, which its readers hold: another ends the track with
	/// `MalformedTrack`, and the returned producer's writes fail with it.
	///
	/// For media use [`crate::media::MoqMediaTrackProducer::audio`] instead, which lets
	/// the importer pick the timescale.
	pub fn accept(&self, info: Option<MoqTrackInfo>) -> Result<Arc<MoqTrackProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let info = raw_track_info(info)?;
		self.inner.answer(|request| {
			// Refused rather than accepted and released, so its reader learns the broadcast left.
			if self.owner.is_closed() {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
				return Err(MoqError::Closed);
			}
			let track = request.accept(Some(info));
			MoqTrackProducer::child(track, &self.owner)
		})
	}

	/// Reject the request with an application error code, failing the waiting subscriber.
	pub fn reject(&self, error_code: u16) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.inner.answer(|request| {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::App(error_code)));
			Ok(())
		})
	}
}

// ---- Track Producer ----

/// A stream track to which groups and frames can be published.
///
/// Released before its finish, it ends its track cleanly while nobody wants it; a reader that still
/// does reads `Dropped` (a remote reader sees `Internal`), unless this producer served a track
/// request and a request handler is live: then the broadcast's next request for the track serves
/// it, once per join so a handler failing every time cannot loop. Still open when its broadcast
/// closes, it is released then, and a reader still reading reads `Unroutable`.
#[derive(uniffi::Object)]
pub struct MoqTrackProducer {
	phase: std::sync::Mutex<TrackPhase>,
	hold: Hold,
}

/// A track handed to a typed writer, for [`MoqTrackProducer::adopt`].
pub(crate) struct Adopted<'a> {
	pub(crate) raw: moq_net::track::Producer,
	/// The broadcast the track was created on.
	pub(crate) owner: &'a Arc<Owner>,
	/// Whether the track already finished, so it takes no new content above its end.
	pub(crate) finished: bool,
}

/// How far a track binding got.
#[derive(Default)]
enum TrackPhase {
	/// Publishing.
	Open(moq_net::track::Producer),
	/// Finished, and kept by its broadcast until that closes. It may still take groups below its
	/// end.
	Finished(moq_net::track::Producer),
	/// Being handed to a typed writer, which holds the track meanwhile. A close moves it to
	/// `Closed`, so a writer that fails to build cannot restore the track.
	Adopting,
	/// Closed, handed to a typed writer, or released with its broadcast.
	#[default]
	Closed,
}

impl TrackPhase {
	fn raw(&mut self) -> Result<&mut moq_net::track::Producer, MoqError> {
		match self {
			Self::Open(raw) | Self::Finished(raw) => Ok(raw),
			Self::Adopting | Self::Closed => Err(MoqError::Closed),
		}
	}
}

impl Child for MoqTrackProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		// Taken under the lock, dropped outside it: the release wakes the track's readers.
		let phase = std::mem::take(&mut *self.phase.lock().recover());
		drop(phase);
		self.hold.release();
	}
}

impl Drop for MoqTrackProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		// Released, so a track that served a request is asked for again rather than failing a
		// reader that joined since. A finished track lives on in its broadcast, and may still take
		// groups below its end.
		drop(std::mem::take(self.phase.get_mut().recover()));
	}
}

impl MoqTrackProducer {
	/// Wrap `raw` as a child of `owner`'s broadcast.
	fn child(raw: moq_net::track::Producer, owner: &Arc<Owner>) -> Result<Arc<Self>, MoqError> {
		owner.adopt(Arc::new(Self {
			phase: std::sync::Mutex::new(TrackPhase::Open(raw)),
			hold: Hold::new(owner),
		}))
	}

	pub(crate) fn track_demand(&self) -> Result<moq_net::track::Demand, MoqError> {
		Ok(self.phase.lock().checked()?.raw()?.demand())
	}

	/// Hand the track to a typed writer that `f` builds (a JSON producer, say), closing this
	/// handle once `f` succeeds so the writer is the track's only producer. The writer takes this
	/// handle's place among its broadcast's children, with a [`Hold`] of its own. On failure the
	/// handle stays open.
	pub(crate) fn adopt<T: Child + 'static>(
		&self,
		f: impl FnOnce(Adopted<'_>) -> Result<T, MoqError>,
	) -> Result<Arc<T>, MoqError> {
		let owner = self.hold.owner()?;
		// Taken for the whole construction, so a racing adopt finds the handle closed. `f` runs
		// outside the lock: it may wake readers that call back into this handle.
		let (raw, phase) = {
			let mut guard = self.phase.lock().checked()?;
			let raw = guard.raw()?.clone();
			(raw, std::mem::replace(&mut *guard, TrackPhase::Adopting))
		};
		let result = f(Adopted {
			raw,
			owner: &owner,
			finished: matches!(phase, TrackPhase::Finished(_)),
		});
		let restore = {
			let mut guard = self.phase.lock().checked()?;
			match (&result, &*guard) {
				(Err(_), TrackPhase::Adopting) => {
					*guard = phase;
					None
				}
				// Built, or closed meanwhile: either way this handle is done with the track.
				(_, TrackPhase::Adopting) => {
					*guard = TrackPhase::Closed;
					Some(phase)
				}
				_ => Some(phase),
			}
		};
		// Released outside the lock, which wakes the track's readers.
		drop(restore);
		match result {
			Ok(writer) => {
				self.hold.release();
				owner.adopt(Arc::new(writer))
			}
			Err(err) => {
				// Checked after the restore: a close of the broadcast during `f` found nothing to
				// end, so the restored track ends here, and a close after the restore ends it there.
				if owner.is_closed() {
					Child::close(self);
				}
				Err(err)
			}
		}
	}
}

#[uniffi::export]
impl MoqTrackProducer {
	/// Create a handler for uncached group fetches on this track.
	///
	/// Hold the returned object for as long as cache misses should wait to be
	/// served. Without a live dynamic handler, a missing group fails with `NotFound`.
	pub fn requests(&self) -> Result<Arc<MoqTrackRequests>, MoqError> {
		let _guard = crate::ffi::enter();
		let owner = self.hold.owner()?;
		let requests = self.phase.lock().checked()?.raw()?.requests();
		MoqTrackRequests::child(requests, &owner)
	}

	/// A watch-only handle to this track's name and whether it has subscribers.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		Ok(MoqTrackDemand::new(self.track_demand()?))
	}

	/// Create a consumer that reads from this producer's track.
	///
	/// Useful for local pub/sub without going through an origin/broadcast. `subscription`
	/// tunes delivery priority, group range, and staleness; omit for defaults.
	pub fn consume(&self, subscription: Option<MoqSubscription>) -> Result<Arc<MoqTrackConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		let mut phase = self.phase.lock().checked()?;
		let raw = phase.raw()?;
		let (subscription, delay) = subscription
			.unwrap_or_else(crate::consumer::moq_subscription_defaults)
			.join()?;
		let track = raw.subscribe(subscription);
		Ok(Arc::new(MoqTrackConsumer::new(
			track,
			true,
			delay,
			Background::default(),
		)))
	}

	/// Create an ordered consumer that reads this track in start order.
	pub fn consume_ordered(
		&self,
		subscription: Option<MoqSubscription>,
	) -> Result<Arc<MoqOrderedTrackConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		let mut phase = self.phase.lock().checked()?;
		let raw = phase.raw()?;
		let (subscription, delay) = subscription
			.unwrap_or_else(crate::consumer::moq_subscription_defaults)
			.join()?;
		let track = raw.subscribe(subscription);
		Ok(Arc::new(MoqOrderedTrackConsumer::new(
			track,
			true,
			delay,
			Background::default(),
		)))
	}

	/// Append the next group, whose first frame is `frame`, returning a producer for writing the
	/// rest of its frames.
	///
	/// The group starts at `frame`'s timestamp, converted to the track's timescale as
	/// [`write_frame`](Self::write_frame) does; a scale-less track takes the
	/// [unscaled](crate::media::MoqTimestamp::unscaled) group key. A timestamp at or before a group the track
	/// holds, or one that doesn't match the track, is refused with
	/// `Invalid`, whose reason names the lowest start the track takes.
	pub fn append_group(&self, frame: MoqFrame) -> Result<Arc<MoqGroupProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let timestamp: moq_net::Timestamp = frame.timestamp.try_into()?;
		let mut phase = self.phase.lock().checked()?;
		let raw = phase.raw()?;
		let group = raw.append_group(Frame::new(timestamp, frame.payload))?;
		Ok(Arc::new(MoqGroupProducer::from_inner(group)))
	}

	/// Write `frame` as a single-frame group.
	///
	/// Deprecated: use `append_group` and finish the group with `finish_at`.
	///
	/// A timestamp at another scale than the track's is converted to it, rounding down. The frame must
	/// match its track's timedness, otherwise it is refused with
	/// `Invalid`.
	pub fn write_frame(&self, frame: MoqFrame) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let timestamp: moq_net::Timestamp = frame.timestamp.try_into()?;
		let mut phase = self.phase.lock().checked()?;
		// The group starts at its frame's time, or its unscaled key on a scale-less track.
		#[expect(deprecated, reason = "backs the deprecated binding method")]
		phase.raw()?.write_frame(Frame::new(timestamp, frame.payload))?;
		Ok(())
	}

	/// The newest content this track holds: its newest group, at that group's newest frame
	/// (0 while it is empty), or null before any group was written.
	///
	/// A publisher compares it with [`MoqTrackDemand`]'s wanted group to tell whether a join
	/// is already served by a group it wrote.
	pub fn largest(&self) -> Result<Option<MoqPosition>, MoqError> {
		let _guard = crate::ffi::enter();
		let mut phase = self.phase.lock().checked()?;
		let raw = phase.raw()?;
		Ok(raw.largest().map(MoqPosition::from))
	}

	/// Release this handle's track without finishing it, as dropping the handle does but without
	/// waiting for a garbage collector: a track nobody wants ends cleanly, and a reader that still
	/// does reads `Dropped` unless this track served a request, which the broadcast's next request
	/// for it serves while a request handler is live. A finished track lives on in its broadcast.
	/// Later calls fail with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		Child::close(self);
	}

	/// End the track at the live edge, or past the highest group
	/// [`MoqTrackRequests::drop_groups`] gave up above it.
	///
	/// [`finish_at`](Self::finish_at) declares the boundary ahead of time, so this keeps
	/// that boundary. The handle remains for groups below that boundary, and the broadcast
	/// keeps the finished track until it closes. So the handle still keeps the broadcast live, until
	/// it is closed or dropped.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let owner = self.hold.owner()?;
		let mut phase = self.phase.lock().checked()?;
		*phase = match std::mem::take(&mut *phase) {
			TrackPhase::Open(raw) => {
				// The kept handle stays a producer, whose appends the end refuses.
				if raw.finished().is_none()
					&& let Err(err) = raw.clone().finish()
				{
					*phase = TrackPhase::Open(raw);
					return Err(err.into());
				}
				owner.keep(raw.clone());
				TrackPhase::Finished(raw)
			}
			finished @ TrackPhase::Finished(_) => finished,
			TrackPhase::Adopting => {
				*phase = TrackPhase::Adopting;
				return Err(MoqError::Closed);
			}
			TrackPhase::Closed => return Err(MoqError::Closed),
		};
		Ok(())
	}

	/// Declare the exclusive final group start, possibly ahead of the live edge.
	///
	/// Groups below `final_start` may still be created afterwards. Groups at or
	/// above it are rejected. A boundary at or below a group
	/// [`MoqTrackRequests::drop_groups`] gave up fails with a protocol violation. The producer
	/// remains open for groups below the boundary; call [`finish`](Self::finish) after producing
	/// the remaining groups.
	pub fn finish_at(&self, final_start: u64) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut phase = self.phase.lock().checked()?;
		let raw = phase.raw()?;
		raw.finish_at(moq_net::track::Position::group(final_start))?;
		Ok(())
	}
}

/// A group to which frames can be published.
#[derive(uniffi::Object)]
pub struct MoqGroupProducer {
	start: u64,
	/// The group keeps one writer waker, so every [`ready`](Self::ready) call polls it with the
	/// bridge's, which wakes them all. Every other call locks it through the bridge too, so a
	/// wake it causes reaches a foreign continuation only after the lock is released.
	inner: kio::Bridge<GroupPhase>,
}

/// How far a group binding got: writing, finished but still abortable, or closed.
#[derive(Default)]
enum GroupPhase {
	Writing(moq_net::group::Producer),
	Finished(moq_net::group::Finished),
	#[default]
	Closed,
}

impl Drop for MoqGroupProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		// An unfinished group is given up for now, as an explicit abort does.
		drop(std::mem::take(self.inner.get_mut()));
	}
}

impl MoqGroupProducer {
	/// Wrap `group`, for a track's writer.
	pub(crate) fn from_inner(group: moq_net::group::Producer) -> Self {
		Self {
			start: group.start,
			inner: kio::Bridge::new(GroupPhase::Writing(group)),
		}
	}
}

#[uniffi::export]
impl MoqGroupProducer {
	/// The start of this group, in its track's timescale, which names it within the track.
	pub fn start(&self) -> u64 {
		self.start
	}

	/// Create a consumer that reads frames from this group.
	pub fn consume(&self) -> Result<Arc<MoqGroupConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		let consumer = match &*self.inner.lock() {
			GroupPhase::Writing(group) => group.consume(),
			GroupPhase::Finished(group) => group.consume(),
			GroupPhase::Closed => return Err(MoqError::Closed),
		};
		Ok(Arc::new(MoqGroupConsumer::new(consumer, Background::default())))
	}

	/// Write `frame` into this group.
	///
	/// A timestamp at another scale than the track's is converted to it, rounding down. The frame must
	/// match its track's timedness and not fall below the group's previous frame, otherwise it is
	/// refused with `Invalid`. A
	/// reordered (B-frame) stream publishes through a media container whose payload carries its
	/// presentation time.
	pub fn write_frame(&self, frame: MoqFrame) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let timestamp = frame.timestamp.try_into()?;
		let mut guard = self.inner.lock();
		let GroupPhase::Writing(group) = &mut *guard else {
			return Err(MoqError::Closed);
		};
		group.write_frame(Frame::new(timestamp, frame.payload))?;
		Ok(())
	}

	/// Wait until a frame of `size` bytes fits, so a writer runs no further ahead of its
	/// fastest reader than the group's window.
	///
	/// Await this before each [`write_frame`](Self::write_frame) for backpressure: that reader
	/// paces the writer instead of the group shedding frames it has not taken, which fails it
	/// with `Evicted`; slower readers are not waited on. Writing without waiting never fails; the group
	/// sheds its front instead. Resolves once a reader holds the group and the frame fits, at
	/// once while a reader has taken every frame, and once the group is closed, so the next
	/// write reports why. Fails with `Closed` after [`abort`](Self::abort).
	pub async fn ready(&self, size: u64) -> Result<(), MoqError> {
		let mut park = kio::Park::default();
		crate::ffi::run(kio::wait(|waiter| {
			self.inner.poll(waiter, |group, cx| match group {
				GroupPhase::Writing(group) => {
					// Only the size paces; the timestamp is checked by the write.
					let frame = moq_net::frame::Info {
						size,
						timestamp: moq_net::Timestamp::unscaled(group.start),
					};
					park.poll(cx, |waiter| group.poll_ready(waiter, &frame)).map(Ok)
				}
				// The next write reports why.
				GroupPhase::Finished(_) => Poll::Ready(Ok(())),
				GroupPhase::Closed => Poll::Ready(Err(MoqError::Closed)),
			})
		}))
		.await
	}

	/// Mark the group as complete. No more frames can be written.
	///
	/// Deprecated: use `finish_at`, which declares where the group ends: its key plus one on a
	/// scale-less track, else the next group's start, or its last frame's timestamp if it is the
	/// track's last group. Closing an earlier group there makes later time seeks pass it by.
	///
	/// The handle remains so a later [`abort`](Self::abort) can still run.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock();
		match std::mem::take(&mut *guard) {
			GroupPhase::Writing(group) => {
				#[expect(deprecated, reason = "backs the deprecated binding method")]
				let finished = group.finish()?;
				*guard = GroupPhase::Finished(finished);
			}
			GroupPhase::Finished(group) => *guard = GroupPhase::Finished(group),
			GroupPhase::Closed => return Err(MoqError::Closed),
		}
		Ok(())
	}

	/// Mark the group as complete with its exclusive `end` in its track's timescale.
	///
	/// No other group may start before `end`. An `end` below the group's start or below any of
	/// its frames' timestamps aborts the group and fails with `Invalid`.
	/// The handle remains so a later [`abort`](Self::abort) can still run.
	pub fn finish_at(&self, end: u64) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock();
		match std::mem::take(&mut *guard) {
			GroupPhase::Writing(group) => *guard = GroupPhase::Finished(group.finish_at(end)?),
			GroupPhase::Finished(group) => *guard = GroupPhase::Finished(group),
			GroupPhase::Closed => return Err(MoqError::Closed),
		}
		Ok(())
	}

	/// Give up this copy of the group for now: its readers end with a cancel, and a reader still
	/// owed it asks the track's requests for it again. A finished group only releases this
	/// handle: the cache keeps it as long as its policy does. Use [`skip`](Self::skip) for a
	/// group that will never exist.
	pub fn abort(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		// Taken before ending it, so a call the abort wakes inline can lock the phase.
		let phase = std::mem::take(&mut *self.inner.lock());
		match phase {
			GroupPhase::Writing(group) => drop(group),
			GroupPhase::Finished(_) => {}
			GroupPhase::Closed => return Err(MoqError::Closed),
		}
		Ok(())
	}

	/// Give up the group for good: it will never be produced. Its readers end with a skip, and
	/// creating it again is refused while fresh Max Age and the bounded retired skip history retain
	/// the verdict. Once both indexes forget it, an old group may be admitted again. Keep a
	/// sufficiently long history handler authoritative for retired read verdicts and preserve
	/// skipped keys across replay. A finished group was produced after all, so it is refused with
	/// `Closed`.
	pub fn skip(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		// Taken before ending it, so a call the skip wakes inline can lock the phase.
		let group = {
			let mut guard = self.inner.lock();
			match std::mem::take(&mut *guard) {
				GroupPhase::Writing(group) => group,
				GroupPhase::Finished(group) => {
					*guard = GroupPhase::Finished(group);
					return Err(MoqError::Closed);
				}
				GroupPhase::Closed => return Err(MoqError::Closed),
			}
		};
		group.skip();
		Ok(())
	}
}

#[cfg(test)]
mod metadata_tests {
	use super::*;
	use moq_net::frame::Frame;

	#[test]
	fn dropping_a_group_binding_ends_its_unfinished_group() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("test", moq_net::track::Info::default()).unwrap();
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::unscaled(0), &b"head"[..]))
			.unwrap();
		let mut consumer = group.consume();
		let binding = MoqGroupProducer::from_inner(group);
		drop(binding);
		assert!(matches!(
			consumer.poll_read_frame(&kio::Waiter::noop()),
			std::task::Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::Cancel)))
		));
	}

	/// A close while a typed writer is being built wins over the build failing: the handle stays
	/// closed and the track ends, instead of being restored for the closed handle to write.
	#[test]
	fn a_close_during_a_failed_adoption_keeps_the_handle_closed() {
		struct Writer;
		impl Child for Writer {
			fn close(&self) {}
		}

		let broadcast = MoqBroadcastProducer::new().unwrap();
		let track = broadcast.publish_track("data".into(), None).unwrap();
		let mut reader = None;
		let adopted = track.adopt(|adopted| -> Result<Writer, MoqError> {
			reader = Some(adopted.raw.subscribe(None));
			// Another thread's close, which `adopt` lets run while it builds the writer.
			track.close();
			Err(MoqError::Closed)
		});
		assert!(adopted.is_err());

		let frame = MoqFrame {
			payload: b"late".to_vec(),
			timestamp: crate::media::MoqTimestamp::unscaled(0),
		};
		assert!(matches!(track.write_frame(frame), Err(MoqError::Closed)));
		assert!(matches!(
			reader.unwrap().poll_recv_group(&kio::Waiter::noop()),
			std::task::Poll::Ready(Err(moq_net::Error::Dropped))
		));
	}

	#[test]
	fn repeated_finishes_keep_the_track_once() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let track = broadcast.publish_track("data".into(), None).unwrap();
		for _ in 0..3 {
			track.finish().unwrap();
		}
		let children = broadcast.owner.children.lock().unwrap();
		assert_eq!(children.as_ref().unwrap().kept.len(), 1);
	}

	#[test]
	fn untimed_info_round_trips_through_the_binding() {
		let original = moq_net::track::Info::default();
		let info = MoqTrackInfo::from(&original);
		assert_eq!(moq_net::track::Info::try_from(info).unwrap().timescale, None);
		assert_eq!(raw_track_info(None).unwrap().timescale, None);
	}

	#[test]
	fn max_age_survives_binding_conversion() {
		let info = |max_age| MoqTrackInfo {
			priority: 0,
			max_age,
			refresh: MoqTrackRefresh::default(),
			timescale: None,
			compression: None,
		};
		let zero = Some(std::time::Duration::ZERO);
		assert_eq!(raw_track_info(None).unwrap().max_age, zero);
		// Null is no limit, as `MoqDelay.max` reads it, and zero is the live edge only.
		for max_age in [None, zero, Some(std::time::Duration::from_secs(5))] {
			let model = moq_net::track::Info::try_from(info(max_age)).unwrap();
			assert_eq!(model.max_age, max_age);
			// A received record republishes unchanged.
			let back = MoqTrackInfo::from(&model);
			assert_eq!(back.max_age, max_age);
		}
	}

	#[test]
	fn compression_survives_binding_conversion() {
		let model = moq_net::track::Info::default();
		assert!(MoqTrackInfo::from(&model).compression.is_none());
		let deflate = model.with_compression(moq_net::track::Compression::Deflate);
		let info = MoqTrackInfo::from(&deflate);
		let read = info.compression.clone().unwrap();
		assert_eq!(*read, *MoqCompression::deflate());
		assert_eq!(read.name(), "deflate");
		assert_eq!(
			moq_net::track::Info::try_from(info).unwrap().compression,
			moq_net::track::Compression::Deflate
		);
	}

	/// C and C++ abort on a duration past `i64::MAX` nanoseconds, so a peer's longer age saturates.
	#[test]
	fn oversized_max_age_saturates_for_the_bindings() {
		let model = moq_net::track::Info::default().with_max_age(std::time::Duration::MAX);
		let max_age = MoqTrackInfo::from(&model).max_age.unwrap();
		assert_eq!(max_age, std::time::Duration::from_nanos(i64::MAX as u64));
	}

	#[test]
	fn group_finish_at_records_whole_end() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("test", moq_net::track::Info::default()).unwrap();
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::unscaled(10), &b"x"[..]))
			.unwrap();
		let consumer = group.consume();
		let binding = MoqGroupProducer::from_inner(group);
		binding.finish_at(20).unwrap();
		assert_eq!(consumer.end(), Some(20));

		let bad = track
			.append_group(Frame::new(moq_net::Timestamp::unscaled(30), &b"x"[..]))
			.unwrap();
		let binding = MoqGroupProducer::from_inner(bad);
		assert!(binding.finish_at(25).is_err());
	}
}
