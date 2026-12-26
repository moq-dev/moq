//! Read broadcasts, tracks, and groups.

use std::sync::Arc;
use std::task::{Poll, ready};
use std::time::Duration;

use crate::error::MoqError;
use crate::ffi::{Background, Polled};
use crate::join::{self, Join};
use crate::media::*;
use crate::producer::MoqTrackInfo;

fn raw_frame(frame: moq_net::frame::Frame) -> MoqFrame {
	MoqFrame {
		payload: frame.payload.to_vec(),
		timestamp: frame.timestamp.into(),
	}
}

/// How far behind the live edge a subscriber plays, mirroring [`moq_mux::container::Delay`]:
/// where it starts, and how late it may fall.
///
/// [`moq_subscription_defaults`] carries moq-net's default: no `min` and a zero `max`. Uniffi
/// can't default a duration, so Kotlin and Swift name both fields, the Python and Go wrappers
/// leave an omitted `min` unstated and default an omitted `max` to zero, and a bare C or C++
/// record leaves both unset.
#[derive(Clone, Copy, Debug, uniffi::Record)]
pub struct MoqDelay {
	/// Deprecated: state only `max`. `Delivery { max_delay, order }` replaces this record in 0.23.
	///
	/// The playout or jitter-buffer delay held behind the live edge, or null to leave it
	/// unstated. No subscription carries it, but a range with no start still joins live by it, zero
	/// included: it starts at the group containing the live edge minus `min`, then keeps later groups
	/// as `max` says. A `min` past `max` starts no further back than `max`. Unstated, such a
	/// range joins `max` behind the live edge, and is history from the oldest group when `max` is
	/// null too. A range with a start ignores it, and a missing group is given up by `max` alone. An
	/// audio decoder refuses a `min` beyond the track's max age.
	pub min: Option<Duration>,
	/// How far a non-latest group may fall behind the live edge before a read stops waiting for it
	/// (one already here is still returned, though a media reader passes over it too), and how
	/// far newer media may run past a missing group before it is given up, or null for no
	/// subscriber limit, leaving the publisher's max age alone to bound it. `0` never waits;
	/// a larger value tolerates that much reordering. With no range start and no `min`,
	/// the subscription starts this far behind live, or at the oldest cached group if `max`
	/// is also null.
	///
	/// Each live join carries it as its [`Start::Live`](moq_net::track::Start::Live) `max`, and
	/// any local buffering, such as [`MoqMediaTrackConsumer`]'s jitter buffer, applies it too. A
	/// range with a start is history, delivered in full whatever this is.
	pub max: Option<Duration>,
}

#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
impl From<MoqDelay> for moq_mux::container::Delay {
	fn from(delay: MoqDelay) -> Self {
		Self::default().with_min(delay.min).with_max(delay.max)
	}
}

#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
impl From<moq_mux::container::Delay> for MoqDelay {
	fn from(delay: moq_mux::container::Delay) -> Self {
		Self {
			min: delay.min,
			max: delay.max,
		}
	}
}

/// Subscriber-side delivery preferences, mirroring [`moq_net::track::Subscription`] with its
/// live joins stated as `delay.min`.
///
/// Start from [`moq_subscription_defaults`] for moq-net's defaults (no `delay.min` and a zero
/// `delay.max`, everything still fresh, one range at priority 0, newest first) and change the
/// fields you care about.
#[derive(Clone, uniffi::Record)]
pub struct MoqSubscription {
	/// How far behind the live edge this subscriber plays: where a range with no start begins,
	/// and how late a non-latest group may fall before a read stops waiting for it.
	pub delay: MoqDelay,
	/// The spans of the track to deliver, or null for one range with no start, which `delay`
	/// places: a live join `delay.min` behind the live edge, or everything `delay.max` still
	/// considers fresh when `delay.min` is unstated. An empty list asks for nothing.
	/// With null ranges, media readers request history oldest first, and so the buffer a stated
	/// `delay.min` plays from. Live joins and ordinary tracks default to newest first.
	///
	/// A request to the publisher, aggregated across every subscriber, and this
	/// subscription's read filter: it reads only the groups its own ranges cover.
	#[uniffi(default = None)]
	pub ranges: Option<Vec<MoqRange>>,
}

/// A subscription with moq-net's defaults, which starts at the newest group and never waits on a
/// superseded one.
///
/// A null subscription argument means the same; build from this one to change a field.
#[uniffi::export]
pub fn moq_subscription_defaults() -> MoqSubscription {
	MoqSubscription {
		delay: moq_mux::container::Delay::default().into(),
		ranges: None,
	}
}

/// A span of a track to deliver, mirroring [`moq_net::track::Range`]: from the group containing
/// `start` through the group containing `end`.
///
/// Every start is the first frame of its group, and every end includes its whole group. A time
/// names the group containing it, the newest one starting at or before it unless that group ended
/// whole at or before the time, so a group's start names exactly it. A start in the pause past a
/// whole group's end begins at the next group. Both are given [unscaled](MoqTimestamp::unscaled), in the track's
/// timescale; a scaled one is refused with a timestamp mismatch until the bindings convert it.
///
/// Over a session older than moq-lite-07, a start between two groups reaches the publisher as
/// the first group at or after it, missing the one containing it.
#[derive(Clone, Copy, Default, uniffi::Record)]
pub struct MoqRange {
	/// Where delivery starts, or null for no start, which the subscription's [`MoqDelay`]
	/// places: a stated `min` is a live join that far behind the live edge (zero is the latest
	/// group), and an unstated one joins `max` behind it. A start is history: every group from it
	/// on is delivered, bounded only by the publisher's max age.
	#[uniffi(default = None)]
	pub start: Option<MoqTimestamp>,
	/// Where delivery stops, including the group containing it, or null to keep following the
	/// live edge.
	#[uniffi(default = None)]
	pub end: Option<MoqTimestamp>,
	/// Delivery priority of this range's groups; higher values preempt lower ones under
	/// bandwidth contention. The default 0 is the midpoint. Before moq-lite-07 the publisher
	/// sends every range at the highest priority any range asks.
	#[uniffi(default = 0)]
	pub priority: i8,
	/// Which of this range's groups comes first, as the publisher sends them and `recv_group`
	/// returns those held, or null for newest first. Before moq-lite-07 the publisher sends
	/// newest first whatever this asks, and `recv_group` returns those held in the order of the
	/// subscription's highest-priority ranges.
	#[uniffi(default = None)]
	pub order: Option<MoqOrder>,
}

/// Which of a range's groups comes first, as the publisher sends them and `recv_group` returns
/// those held, mirroring [`moq_net::track::Order`]. Before moq-lite-07 the publisher
/// sends newest first whatever this asks.
#[derive(Clone, Copy, uniffi::Enum)]
pub enum MoqOrder {
	/// Oldest first, draining a backlog in start order.
	Ascending,
	/// Newest first, so congestion sheds the backlog rather than the live edge.
	Descending,
}

/// A range's time as moq-net reads it. It must be unscaled, in the track's timescale: the
/// timescale is unknown here, so a scaled one is refused rather than read in the wrong units.
fn range_time(timestamp: MoqTimestamp) -> Result<u64, MoqError> {
	match timestamp.scale {
		None => Ok(timestamp.value),
		Some(_) => Err(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch).into()),
	}
}

impl MoqRange {
	/// This range as moq-net reads it.
	pub(crate) fn resolve(self) -> Result<moq_net::track::Range, MoqError> {
		Ok(moq_net::track::Range::from(match self.start {
			Some(start) => moq_net::track::Start::Time(range_time(start)?),
			None => moq_net::track::Start::Oldest,
		})
		.with_end(self.end.map(range_time).transpose()?)
		.with_priority(self.priority)
		.with_order(self.order.map_or_else(Default::default, Into::into)))
	}
}

impl From<MoqOrder> for moq_net::track::Order {
	fn from(order: MoqOrder) -> Self {
		match order {
			MoqOrder::Ascending => Self::Ascending,
			MoqOrder::Descending => Self::Descending,
		}
	}
}

impl From<moq_net::track::Order> for MoqOrder {
	fn from(order: moq_net::track::Order) -> Self {
		match order {
			moq_net::track::Order::Ascending => Self::Ascending,
			moq_net::track::Order::Descending => Self::Descending,
		}
	}
}

/// Options for fetching one past group by start.
#[derive(Clone, uniffi::Record)]
pub struct MoqFetchGroupOptions {
	/// Delivery priority for the fetch stream; higher values preempt lower ones.
	/// The default 0 is the midpoint.
	#[uniffi(default = 0)]
	pub priority: i8,
}

impl From<MoqFetchGroupOptions> for moq_net::group::Fetch {
	fn from(options: MoqFetchGroupOptions) -> Self {
		moq_net::group::Fetch::default().with_priority(options.priority)
	}
}

impl MoqSubscription {
	/// The subscription without its delay, each range with no start still from the oldest group,
	/// and that delay, for a caller widening it before it subscribes.
	pub(crate) fn resolve(self) -> Result<(moq_net::track::Subscription, moq_mux::container::Delay), MoqError> {
		let mut subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
		if let Some(ranges) = self.ranges {
			let ranges = ranges
				.into_iter()
				.map(MoqRange::resolve)
				.collect::<Result<Vec<_>, _>>()?;
			subscription = subscription.with_ranges(ranges);
		}
		Ok((subscription, self.delay.into()))
	}

	/// The subscription a raw reader first asks for, and the delay its [`Join`] then keeps.
	pub(crate) fn join(self) -> Result<(moq_net::track::Subscription, moq_mux::container::Delay), MoqError> {
		let (subscription, delay) = self.resolve()?;
		Ok((join::subscription(delay, subscription), delay))
	}
}

/// A stated `delay.min` or `delay.max` joins each range with no start live, reaching back as far as
/// `delay.max` allows.
impl TryFrom<MoqSubscription> for moq_net::track::Subscription {
	type Error = MoqError;

	fn try_from(s: MoqSubscription) -> Result<Self, MoqError> {
		let (subscription, delay) = s.resolve()?;
		Ok(delay.subscription(subscription))
	}
}

/// A broadcast from which tracks and groups can be read.
#[derive(Clone, uniffi::Object)]
pub struct MoqBroadcastConsumer {
	pub(crate) inner: moq_net::broadcast::Consumer,
	/// The origin this broadcast was resolved through, if any. A catalog rendition may name a
	/// sibling broadcast, and only an origin can fetch one; a standalone broadcast (a local
	/// producer's `consume`) has none, so such a rendition is unresolvable rather than wrong.
	pub(crate) origin: Option<moq_net::origin::Consumer>,
	/// Every read of this broadcast shares one pin for its own path: a cold on-demand claim is
	/// followed onto its job until a track answers, and never after. Sibling references resolve
	/// per call so rotating catalog siblings are not retained on this handle. `None` for a
	/// standalone broadcast.
	source: Option<moq_mux::Source>,
	pub(crate) driver: Background,
}

impl MoqBroadcastConsumer {
	/// Wrap a standalone broadcast, with no origin to resolve cross-broadcast references against.
	#[cfg(test)]
	pub(crate) fn new(inner: moq_net::broadcast::Consumer) -> Self {
		Self::standalone(inner, Background::default())
	}

	/// Wrap a broadcast read without an origin, such as a local producer's.
	pub(crate) fn standalone(inner: moq_net::broadcast::Consumer, driver: Background) -> Self {
		Self {
			inner,
			origin: None,
			source: None,
			driver,
		}
	}

	/// Wrap a broadcast the origin handed out, so a rendition referencing a sibling broadcast
	/// resolves through the same origin (which deduplicates the shared subscription).
	///
	/// `origin` must be the cursor that named `inner`: the broadcast's path is stamped per
	/// cursor, and a reference resolves against that path, so an origin rooted elsewhere would
	/// read a legal reference as escaping (or worse, resolve it to the wrong broadcast).
	///
	/// A broadcast requested without an identity may be a cold on-demand claim's, so reads follow
	/// it onto the job the claim starts until a track answers.
	pub(crate) fn routed(
		inner: moq_net::broadcast::Consumer,
		origin: moq_net::origin::Consumer,
		driver: Background,
	) -> Self {
		let source = moq_mux::Source::new(origin.clone(), inner.clone());
		Self::sourced(inner, origin, source, driver)
	}

	/// [`routed`](Self::routed), for a broadcast whose identity was asked for or handed out by a
	/// follower: reads of its own path never move onto another identity.
	pub(crate) fn pinned(
		inner: moq_net::broadcast::Consumer,
		origin: moq_net::origin::Consumer,
		driver: Background,
	) -> Self {
		let source = moq_mux::Source::pinned(origin.clone(), inner.clone());
		Self::sourced(inner, origin, source, driver)
	}

	fn sourced(
		inner: moq_net::broadcast::Consumer,
		origin: moq_net::origin::Consumer,
		source: moq_mux::Source,
		driver: Background,
	) -> Self {
		Self {
			inner,
			origin: Some(origin),
			source: Some(source),
			driver,
		}
	}

	#[cfg(test)]
	pub(crate) fn inner(&self) -> &moq_net::broadcast::Consumer {
		&self.inner
	}

	/// The broadcast this handle currently points at, without settling a provisional cold claim.
	pub(crate) fn current(&self) -> moq_net::broadcast::Consumer {
		match &self.source {
			Some(source) => source.broadcast(),
			None => self.inner.clone(),
		}
	}

	/// Resolve a catalog rendition's `broadcast` reference to the broadcast it names, without
	/// waiting for any of its tracks.
	async fn resolve_broadcast(&self, reference: Option<&str>) -> Result<moq_net::broadcast::Consumer, MoqError> {
		self.driver
			.watch(async { Ok(self.binding(reference)?.broadcast().await?) })
			.await
	}

	/// Whether a catalog rendition's `broadcast` reference names this broadcast's own path.
	fn names_own(&self, reference: Option<&str>) -> Result<bool, MoqError> {
		let reference = Self::reference(reference)?;
		Ok(match &self.source {
			Some(source) => source.resolve_reference(reference.as_ref()) == source.resolve_reference(None),
			None => reference.is_none_or(|reference| reference.is_empty()),
		})
	}

	/// A caller-supplied reference, refused unless it is spelled as a catalog's must be.
	fn reference(reference: Option<&str>) -> Result<Option<moq_net::path::Relative>, MoqError> {
		Ok(reference
			.map(moq_net::path::Relative::new)
			.transpose()
			.map_err(moq_net::Error::from)?)
	}

	/// The binding of its own path when it was resolved through an origin, whose opens follow a
	/// cold on-demand claim onto its job.
	pub(crate) fn routed_binding(&self) -> Result<Option<moq_mux::Binding>, MoqError> {
		Ok(match &self.source {
			Some(source) => Some(source.bind(None)?),
			None => None,
		})
	}

	/// The binding a catalog rendition's `broadcast` reference names.
	///
	/// References to this broadcast's own path share its source pin; sibling references bind
	/// through a fresh source rooted at the current broadcast so rotating siblings are not
	/// retained on this handle and still follow a cold sibling claim onto its job.
	pub(crate) fn binding(&self, reference: Option<&str>) -> Result<moq_mux::Binding, MoqError> {
		let reference = Self::reference(reference)?;
		Ok(match (&self.source, &self.origin) {
			(Some(source), Some(origin)) => {
				if source.resolve_reference(reference.as_ref()) == source.resolve_reference(None) {
					source.bind(None)?
				} else {
					moq_mux::Source::pinned(origin.clone(), source.broadcast()).bind(reference.as_ref())?
				}
			}
			// A standalone broadcast has no sibling to name: only its own broadcast resolves.
			_ => match reference.filter(|reference| !reference.is_empty()) {
				None => moq_mux::Binding::new(self.inner.clone()),
				Some(reference) => {
					return Err(MoqError::UnresolvableBroadcast {
						reason: reference.as_str().to_string(),
					});
				}
			},
		})
	}

	/// Fetch group `start` of track `name` through `binding`, which follows a cold on-demand claim
	/// onto its job.
	pub(crate) async fn fetch(
		&self,
		binding: moq_mux::Binding,
		name: &str,
		start: u64,
		options: Option<moq_net::group::Fetch>,
	) -> Result<moq_net::group::Consumer, MoqError> {
		let track = name.to_string();
		let fetch = binding.open(move |broadcast| {
			Ok(broadcast
				.track(&track)?
				.fetch_group(start, options.clone())
				.into_inner())
		});
		self.driver
			.watch(async {
				let (_, group) = fetch.await.map_err(map_fetch_mux_error)?;
				Ok(group)
			})
			.await
	}
}

// ---- Broadcast ----

#[uniffi::export]
impl MoqBroadcastConsumer {
	/// Resolve a catalog rendition to the broadcast serving its track.
	///
	/// The rendition's `broadcast` reference, absent or empty, names this broadcast; anything
	/// else names a sibling relative to it (e.g. `./source`). Call it on a rendition that
	/// carries a reference before [`Self::subscribe_track`] or
	/// [`Self::fetch_group`], which take the rendition's `track` (or its ID when unset) rather
	/// than a rendition. The rendition-based consumers (`MoqMediaTrackConsumer::subscribe`,
	/// `MoqMediaGroupConsumer::fetch`, `MoqVideoConsumer::subscribe`,
	/// `MoqAudioConsumer::subscribe`) resolve it themselves.
	///
	/// Errors if this broadcast came from a local producer rather than an origin, since a
	/// standalone broadcast has no sibling to name. A sibling nothing announces yet is waited for,
	/// so a late one resolves once it is announced; cancel the call to give up on it.
	///
	/// It resolves the broadcast without waiting for a track, so on a cold on-demand path it may
	/// answer the claim a peer resolved it through: reads on the returned broadcast follow the
	/// claim onto the job it starts.
	pub async fn resolve(&self, rendition: MoqRendition) -> Result<Arc<MoqBroadcastConsumer>, MoqError> {
		let (reference, _, _) = rendition.into_parts();
		// Its own path is this handle, sharing the identity it holds or settled on.
		if self.names_own(reference.as_deref())? {
			return Ok(Arc::new(self.clone()));
		}
		let broadcast = self.resolve_broadcast(reference.as_deref()).await?;
		Ok(Arc::new(match self.origin.clone() {
			Some(origin) => Self::routed(broadcast, origin, self.driver.clone()),
			None => Self::standalone(broadcast, self.driver.clone()),
		}))
	}

	/// Wait until the broadcast ends: its publisher closed it, or every producer of it left.
	///
	/// Resolves rather than erroring when it ends, since an ended broadcast is not a failure.
	/// Errors only when the session driving it fails first. Cancel the call to stop waiting.
	pub async fn closed(&self) -> Result<(), MoqError> {
		self.driver
			.watch(async {
				// The identity its reads use, followed when a cold claim hands it to its job.
				match &self.source {
					Some(source) => source.closed().await,
					None => self.inner.closed().await,
				}
				Ok(())
			})
			.await
	}

	/// Subscribe to a track by name, the same pattern as moq-boy's command/status tracks.
	///
	/// Frames are returned as plain byte payloads with no codec or container parsing.
	/// `subscription` tunes delivery priority, group range, and staleness; omit for defaults.
	/// On a cold on-demand path, it follows the claim a peer resolved it through onto the job the
	/// claim starts, as every read of this broadcast does.
	pub async fn subscribe_track(
		&self,
		name: String,
		subscription: Option<MoqSubscription>,
	) -> Result<Arc<MoqTrackConsumer>, MoqError> {
		self.driver
			.watch(async {
				let (subscription, delay) = subscription.unwrap_or_else(moq_subscription_defaults).join()?;
				let (_, track) = self.binding(None)?.subscribe(&name, subscription).await?;
				let local = self.source.is_none();
				Ok(Arc::new(MoqTrackConsumer::new(
					track,
					local,
					delay,
					self.driver.clone(),
				)))
			})
			.await
	}

	/// Subscribe to a track's metadata by name: its groups and each frame's header, without the
	/// payload.
	///
	/// A subscription of its own beside any [`Self::subscribe_track`] of the same track. Over
	/// moq-lite-07 no payload crosses a hop for it; over an older version it rides the track's
	/// payload subscription and drops the payload. To read the payload after all, subscribe to the
	/// track from the group reached. `subscription` works as in [`Self::subscribe_track`].
	pub async fn subscribe_meta(
		&self,
		name: String,
		subscription: Option<MoqSubscription>,
	) -> Result<Arc<MoqMetaConsumer>, MoqError> {
		self.driver
			.watch(async {
				let (subscription, delay) = subscription.unwrap_or_else(moq_subscription_defaults).join()?;
				let (_, track) = self
					.binding(None)?
					.open(move |broadcast| Ok(broadcast.meta(&name)?.subscribe(subscription.clone()).into_inner()))
					.await?;
				Ok(Arc::new(MoqMetaConsumer::new(track, delay, self.driver.clone())))
			})
			.await
	}

	/// Fetch one complete group by track name and group start.
	///
	/// This does not create a live subscription. A retained group resolves immediately;
	/// otherwise the request waits for a dynamic producer to serve it. The returned
	/// group may still be in progress, so read frames until `read_frame()` returns `None`.
	pub async fn fetch_group(
		&self,
		name: String,
		start: u64,
		options: Option<MoqFetchGroupOptions>,
	) -> Result<Arc<MoqGroupConsumer>, MoqError> {
		let options = options.map(moq_net::group::Fetch::from);
		let group = self.fetch(self.binding(None)?, &name, start, options).await?;
		Ok(Arc::new(MoqGroupConsumer::new(group, self.driver.clone())))
	}
}

/// [`map_fetch_error`] for a fetch made through a binding.
fn map_fetch_mux_error(err: moq_mux::Error) -> MoqError {
	match err {
		moq_mux::Error::Moq(err) => map_fetch_error(err),
		err => err.into(),
	}
}

pub(crate) fn map_fetch_error(err: moq_net::Error) -> MoqError {
	match err {
		moq_net::Error::Stream(moq_net::StreamError::NotFound | moq_net::StreamError::Skip) => MoqError::NotFound,
		moq_net::Error::Stream(moq_net::StreamError::NotSupported) | moq_net::Error::Version => MoqError::Unsupported,
		err => err.into(),
	}
}

// ---- Track Consumer ----

/// A track subscription reading one way or the other.
///
/// `moq_net` makes the choice a handle you consume the subscriber into, which a foreign
/// binding can't express in its type system, so the handle commits on the first group
/// read instead: whichever group cursor a caller reaches for first is the one this
/// track keeps, and reaching for the other afterwards is [`MoqError::AlreadyCommitted`].
enum Cursor {
	/// No group read has happened yet; the track can still commit either way.
	Uncommitted(moq_net::track::Subscriber),
	/// Committed to arrival order by the first `recv_group`.
	Arrival(moq_net::track::Subscriber),
	/// Committed to start order by the first `next_group` or `read_frame`.
	Ordered(Box<OrderedCursor>),
	/// Transient, while the subscriber is moved out to be converted.
	Converting,
}

/// Sequence-order handle plus the group `read_frame` is in the middle of.
///
/// `pending` stays with this cursor so a cancelled `read_frame` does not drop
/// the group, and so `next_group` takes it rather than skipping ahead.
struct OrderedCursor {
	track: moq_net::track::Ordered,
	/// Group whose first frame `read_frame` has not returned yet.
	pending: Option<moq_net::group::Consumer>,
}

struct TrackInner {
	track: Cursor,
	/// Held beside the cursor so [`MoqTrackConsumer::cancel`] releases both: its `Control` keeps
	/// the subscription's ranges and priority in the track's demand while it lives.
	join: Join,
	/// The latest group the track reported while a join was still to start.
	latest: Option<u64>,
}

impl TrackInner {
	/// The arrival cursor, committing this track to it, or [`MoqError::AlreadyCommitted`]
	/// once it committed to start order.
	fn arrival(&mut self) -> Result<&mut moq_net::track::Subscriber, MoqError> {
		if let Cursor::Uncommitted(_) = &self.track {
			let Cursor::Uncommitted(track) = std::mem::replace(&mut self.track, Cursor::Converting) else {
				unreachable!("just matched Uncommitted");
			};
			self.track = Cursor::Arrival(track);
		}
		match &mut self.track {
			Cursor::Arrival(track) => Ok(track),
			Cursor::Ordered(_) => Err(MoqError::AlreadyCommitted),
			// Only reachable if a previous conversion unwound mid-swap, leaving the
			// handle with no subscriber to read: poisoned, not misused.
			Cursor::Uncommitted(_) | Cursor::Converting => Err(MoqError::Closed),
		}
	}

	/// The ordered cursor, committing this track to it, or [`MoqError::AlreadyCommitted`]
	/// once it committed to arrival order.
	fn ordered(&mut self) -> Result<&mut OrderedCursor, MoqError> {
		// Only move the subscriber out when there is one to convert: `ordered()` consumes
		// it, and swapping unconditionally would drop an already-converted handle.
		if let Cursor::Uncommitted(_) = &self.track {
			let Cursor::Uncommitted(track) = std::mem::replace(&mut self.track, Cursor::Converting) else {
				unreachable!("just matched Uncommitted");
			};
			self.track = Cursor::Ordered(Box::new(OrderedCursor {
				track: track.ordered(),
				pending: None,
			}));
		}
		match &mut self.track {
			Cursor::Ordered(track) => Ok(track.as_mut()),
			Cursor::Arrival(_) => Err(MoqError::AlreadyCommitted),
			// See `arrival`: unreachable unless the handle was left mid-conversion.
			Cursor::Uncommitted(_) | Cursor::Converting => Err(MoqError::Closed),
		}
	}

	/// Tell the join where it started, ready once it needs to know no more.
	fn poll_start(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), MoqError>> {
		while self.join.starting() {
			let (largest, floor) = match &mut self.track {
				Cursor::Uncommitted(track) | Cursor::Arrival(track) => (track.poll_largest(waiter), track.floor()),
				Cursor::Ordered(ordered) => (ordered.track.poll_largest(waiter), ordered.track.floor()),
				Cursor::Converting => break,
			};
			if let Poll::Ready(Some(largest)) = largest {
				self.latest = Some(largest.group);
			}
			self.join.start(floor, self.latest);
			match largest {
				Poll::Ready(Some(_)) => {}
				Poll::Ready(None) => break,
				Poll::Pending if self.join.starting() => return Poll::Pending,
				Poll::Pending => break,
			}
		}
		Poll::Ready(Ok(()))
	}

	fn poll_recv_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::group::Consumer>, MoqError>> {
		let group = self.arrival()?.poll_recv_group(waiter);
		// Read first, which resolves the ranges an update asked.
		let _ = self.poll_start(waiter);
		Poll::Ready(Ok(ready!(group)?))
	}

	fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::group::Consumer>, MoqError>> {
		let ordered = self.ordered()?;
		if let Some(group) = ordered.pending.take() {
			// A frame reader parked on it would otherwise wait for a frame it no longer
			// reads. The waker wakes every call parked on this handle, once it unlocks.
			waiter.waker().wake_by_ref();
			return Poll::Ready(Ok(Some(group)));
		}
		// The bindings report no gaps, so a group the track gave up on is passed over.
		let group = ordered.track.poll_next_group(waiter);
		let _ = self.poll_start(waiter);
		Poll::Ready(Ok(ready!(group)?))
	}

	/// The first frame of the next group in start order, skipping completed empty and failed groups.
	///
	/// One poll does the whole step, so it never trusts a slot it filled on an earlier poll:
	/// a group `next_group` took from `pending` in between is simply gone, and the wake it
	/// sends makes this acquire the next one. A group still waiting on its first frame stays
	/// in `pending`, so a cancelled call leaves it for the next `read_frame` or `next_group`.
	fn poll_read_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::frame::Frame>, MoqError>> {
		loop {
			if self.ordered()?.pending.is_none() {
				match ready!(self.poll_next_group(waiter))? {
					Some(group) => self.ordered()?.pending = Some(group),
					None => return Poll::Ready(Ok(None)),
				}
			}
			let ordered = self.ordered()?;
			let group = ordered.pending.as_mut().expect("just filled");
			let result = ready!(group.poll_read_frame(waiter));
			// Drop a completed or failed group so the next pass moves on.
			ordered.pending = None;
			match result {
				Ok(Some(frame)) => return Poll::Ready(Ok(Some(frame))),
				// An empty group, or a failed one, which is that group's gap: only the track's own
				// end, from the next group read, ends this read.
				Ok(None) | Err(_) => continue,
			}
		}
	}
}

/// A subscribed stream track whose groups and frames can be read.
#[derive(uniffi::Object)]
pub struct MoqTrackConsumer {
	/// Reads poll in place without holding a lock across a wait.
	reads: Arc<Polled<TrackInner>>,
	info: moq_net::track::Info,
	/// The owner whose panic ends this track's reads, handed to every group and reader taken from it.
	driver: Background,
}

impl MoqTrackConsumer {
	/// Read `track`, subscribed at `delay` with [`MoqSubscription::join`]. A `local` one with no group
	/// yet has none to come from elsewhere.
	pub(crate) fn new(
		track: moq_net::track::Subscriber,
		local: bool,
		delay: moq_mux::container::Delay,
		driver: Background,
	) -> Self {
		let info = track.info().clone();
		let (join, keeper) = Join::new(track.control(), delay);
		let mut inner = TrackInner {
			track: Cursor::Uncommitted(track),
			join,
			latest: None,
		};
		let started = inner.poll_start(&kio::Waiter::noop());
		if local && inner.latest.is_none() {
			// Every group to come follows the join, however many land before the first read.
			inner.join.start(Some(0), Some(0));
		}
		let starting = started.is_pending() && inner.join.starting();
		let reads = Arc::new(Polled::new(inner).supervised(driver.clone()));
		// Detached: both end with the join, which the caller may be slow to read from.
		crate::ffi::spawn(keeper.run());
		if starting {
			let reads = reads.clone();
			crate::ffi::spawn(async move {
				let _ = reads.wait(|inner, waiter| inner.poll_start(waiter)).await;
			});
		}
		Self { reads, info, driver }
	}

	/// Hand the subscription to a typed reader (a JSON consumer, say), closing this handle. The
	/// reader holds the [`Join`] beside it, which keeps the live joins and the demand.
	///
	/// Errors with [`MoqError::AlreadyCommitted`] once a group read has started, since the reader
	/// would miss whatever that read consumed.
	pub(crate) fn take(&self) -> Result<(moq_net::track::Subscriber, Join, Background), MoqError> {
		let inner = self
			.reads
			.take(|inner| match inner.track {
				Cursor::Uncommitted(_) => Ok(()),
				_ => Err(MoqError::AlreadyCommitted),
			})
			.map_err(|err| match err {
				MoqError::Cancelled => MoqError::Closed,
				err => err,
			})?;
		let TrackInner {
			track: Cursor::Uncommitted(track),
			join,
			..
		} = inner
		else {
			unreachable!("just checked Uncommitted");
		};
		Ok((track, join, self.driver.clone()))
	}

	fn group(&self, group: Option<moq_net::group::Consumer>) -> Option<Arc<MoqGroupConsumer>> {
		group.map(|group| Arc::new(MoqGroupConsumer::new(group, self.driver.clone())))
	}

	/// The preferences control, or [`MoqError::Cancelled`] once the subscription is released.
	pub(crate) fn control(&self) -> Result<moq_net::track::Control, MoqError> {
		self.reads
			.peek(|inner| inner.join.control().clone())
			.ok_or(MoqError::Cancelled)
	}
}

impl Drop for MoqTrackConsumer {
	fn drop(&mut self) {
		self.reads.cancel();
	}
}

#[uniffi::export]
impl MoqTrackConsumer {
	/// Return the next group in arrival order. Returns `None` when the track ends.
	///
	/// Groups are returned as they arrive on the wire, which may be out of start
	/// order (e.g. if a later group lands before an earlier one on a separate stream).
	/// Of the groups already held, it returns them in the subscription's group order:
	/// newest first unless the subscription asks ascending. A read
	/// never waits on a group that drifted further behind the live edge than the subscription's
	/// `delay.max`: one still missing or empty is skipped, and one already returned ends its
	/// pending read. Raise it to keep stalled groups.
	///
	/// The first call commits this track to arrival order: start-order reads
	/// ([`Self::next_group`], [`Self::read_frame`]) fail with
	/// [`MoqError::AlreadyCommitted`] afterwards.
	pub async fn recv_group(&self) -> Result<Option<Arc<MoqGroupConsumer>>, MoqError> {
		let group = self.reads.wait(|inner, waiter| inner.poll_recv_group(waiter)).await?;
		Ok(self.group(group))
	}

	/// Return the next group with a later start than any previously
	/// returned, skipping late arrivals. Returns `None` when the track ends.
	///
	/// Shares the ordered cursor with [`Self::read_frame`]: a group one method
	/// has already taken is not returned by the other. A `read_frame` cancelled
	/// after acquiring a group leaves that group here.
	///
	/// The first call commits this track to start order: arrival-order reads
	/// ([`Self::recv_group`]) fail with [`MoqError::AlreadyCommitted`] afterwards.
	pub async fn next_group(&self) -> Result<Option<Arc<MoqGroupConsumer>>, MoqError> {
		let group = self.reads.wait(|inner, waiter| inner.poll_next_group(waiter)).await?;
		Ok(self.group(group))
	}

	/// Read the first frame of the next group, including its timestamp.
	///
	/// Convenience for tracks using one-frame-per-group (like moq-boy's
	/// status/command tracks). Completed empty groups are skipped, and so is a group that
	/// fails, which is that group's gap. Returns `None` only when the track ends, and an error
	/// only when it ends with one. Cancelling one call keeps the current group so a later
	/// `read_frame` or [`Self::next_group`] still sees it.
	///
	/// Shares the ordered cursor with [`Self::next_group`], committing the track
	/// the same way.
	pub async fn read_frame(&self) -> Result<Option<MoqFrame>, MoqError> {
		let frame = self.reads.wait(|inner, waiter| inner.poll_read_frame(waiter)).await?;
		Ok(frame.map(raw_frame))
	}

	/// Return the publisher-side track properties learned during subscription.
	pub fn info(&self) -> MoqTrackInfo {
		MoqTrackInfo::from(&self.info)
	}

	/// Change this subscriber's delivery preferences.
	///
	/// A range with no start that the subscription already asks, with the same end, keeps the
	/// live join it was subscribed with: a changed `delay.min` joins only the ranges it adds.
	///
	/// Silently ignored if the track already ended; the update is meaningless at
	/// that point. Errors on a range time the track can't serve, leaving the
	/// preferences as they were, and with [`MoqError::Cancelled`] after [`Self::cancel`].
	pub fn update(&self, subscription: MoqSubscription) -> Result<(), MoqError> {
		let (subscription, delay) = subscription.resolve()?;
		(self.reads)
			.peek(|inner| inner.join.update(subscription, delay))
			.ok_or(MoqError::Cancelled)??;
		Ok(())
	}

	/// Ask the publisher for a group starting after the newest one this node holds, judged by
	/// the track's [`MoqTrackRefresh`](crate::producer::MoqTrackRefresh), returning once the
	/// request is sent.
	///
	/// It is sent once the newest group is old enough, when whatever serves the track reads
	/// it: the session forwarding it upstream, or a local publisher waiting in
	/// [`MoqTrackDemand::refresh`](crate::demand::MoqTrackDemand::refresh). Concurrent calls
	/// share one request and all return when it is sent. Cancelling the call before then
	/// withdraws its request. It returns at once when there is nothing to send: a track that
	/// does not refresh, a ratio the newest group is under, a track with no group yet, or a
	/// request already sent. It also returns when a newer group lands first. The new group
	/// arrives through the normal reads, such as [`Self::next_group`]. Errors with
	/// [`MoqError::Cancelled`] after [`Self::cancel`].
	pub async fn refresh(&self) -> Result<(), MoqError> {
		// Asked outside the state lock, since asking may wake a local publisher inline. The request
		// owns no preferences, so dropping the clone leaves none of the track's demand past a cancel.
		let refreshing = self.control()?.refresh();
		crate::ffi::run(refreshing).await
	}

	/// Cancel all current and future reads.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

/// A group whose frames can be read in order.
#[derive(uniffi::Object)]
pub struct MoqGroupConsumer {
	start: u64,
	reads: Polled<moq_net::group::Consumer>,
	driver: Background,
}

impl MoqGroupConsumer {
	pub(crate) fn new(group: moq_net::group::Consumer, driver: Background) -> Self {
		Self {
			start: group.start,
			reads: Polled::new(group).supervised(driver.clone()),
			driver,
		}
	}

	/// Hand the group to a typed reader (a media group consumer, say), closing this handle.
	///
	/// Errors with [`MoqError::AlreadyCommitted`] once a frame has been read, since the reader
	/// would start mid-group, and [`MoqError::Busy`] while a read is in flight.
	pub(crate) fn take(&self) -> Result<(moq_net::group::Consumer, Background), MoqError> {
		if self.reads.busy() {
			return Err(MoqError::Busy);
		}
		let group = self.reads.take(|group| match group.index() {
			0 => Ok(()),
			_ => Err(MoqError::AlreadyCommitted),
		})?;
		Ok((group, self.driver.clone()))
	}
}

#[uniffi::export]
impl MoqGroupConsumer {
	/// The start of this group, in its track's timescale, which names it within the track.
	pub fn start(&self) -> u64 {
		self.start
	}

	/// Read the next frame in this group, including its timestamp.
	///
	/// Returns `None` when the group ends.
	pub async fn read_frame(&self) -> Result<Option<MoqFrame>, MoqError> {
		let frame = self
			.reads
			.wait(|group, waiter| Poll::Ready(Ok(ready!(group.poll_read_frame(waiter))?)))
			.await?;
		Ok(frame.map(raw_frame))
	}

	/// Cancel all current and future `read_frame()` calls.
	///
	/// Terminal: the group and whatever it still buffers are released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- Metadata Consumer ----

/// A metadata subscription: a track's groups, each frame as its header alone.
#[derive(uniffi::Object)]
pub struct MoqMetaConsumer {
	/// The subscriber and its preferences, released together by [`Self::cancel`].
	reads: Polled<(moq_net::meta::Subscriber, Join)>,
	info: moq_net::track::Info,
	driver: Background,
}

impl MoqMetaConsumer {
	/// Read `track`, subscribed at `delay` with [`MoqSubscription::join`].
	pub(crate) fn new(track: moq_net::meta::Subscriber, delay: moq_mux::container::Delay, driver: Background) -> Self {
		let info = track.info().clone();
		let (join, keeper) = Join::new(track.control(), delay);
		crate::ffi::spawn(keeper.run());
		Self {
			reads: Polled::new((track, join)).supervised(driver.clone()),
			info,
			driver,
		}
	}
}

#[uniffi::export]
impl MoqMetaConsumer {
	/// Return the next group in arrival order, as [`MoqTrackConsumer::recv_group`] does.
	/// Returns `None` when the track ends.
	pub async fn recv_group(&self) -> Result<Option<Arc<MoqMetaGroup>>, MoqError> {
		let group = self
			.reads
			.wait(|(track, join), waiter| {
				let group = ready!(track.poll_recv_group(waiter))?;
				if let Some(group) = &group {
					// Newest first, this need not be where the join started, unless that is the latest group.
					join.start(None, Some(group.start));
				}
				Poll::Ready(Ok(group))
			})
			.await?;
		Ok(group.map(|group| Arc::new(MoqMetaGroup::new(group, self.driver.clone()))))
	}

	/// Return the publisher-side track properties learned during subscription.
	pub fn info(&self) -> MoqTrackInfo {
		MoqTrackInfo::from(&self.info)
	}

	/// Change this subscriber's delivery preferences, as [`MoqTrackConsumer::update`] does.
	pub fn update(&self, subscription: MoqSubscription) -> Result<(), MoqError> {
		let (subscription, delay) = subscription.resolve()?;
		(self.reads)
			.peek(|(_, join)| join.update(subscription, delay))
			.ok_or(MoqError::Cancelled)??;
		Ok(())
	}

	/// Cancel all current and future reads.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

/// One group of a metadata subscription, read header by header.
#[derive(uniffi::Object)]
pub struct MoqMetaGroup {
	start: u64,
	reads: Polled<moq_net::meta::Group>,
}

impl MoqMetaGroup {
	fn new(group: moq_net::meta::Group, driver: Background) -> Self {
		Self {
			start: group.start,
			reads: Polled::new(group).supervised(driver),
		}
	}
}

#[uniffi::export]
impl MoqMetaGroup {
	/// The start of this group, in its track's timescale, which names it within the track.
	pub fn start(&self) -> u64 {
		self.start
	}

	/// Read the next frame's header: its declared size and timestamp, without its payload.
	///
	/// Returns `None` when the group ends.
	pub async fn next_header(&self) -> Result<Option<MoqFrameHeader>, MoqError> {
		let header = self
			.reads
			.wait(|group, waiter| Poll::Ready(Ok(ready!(group.poll_next_header(waiter))?)))
			.await?;
		Ok(header.map(|header| MoqFrameHeader {
			size: header.size,
			timestamp: header.timestamp.into(),
		}))
	}

	/// Cancel all current and future reads.
	///
	/// Terminal: the group is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}
