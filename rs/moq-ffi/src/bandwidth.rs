//! Session bandwidth allocator and per-track reservation, mirroring
//! [`moq_net::bandwidth`].

use std::sync::Arc;

use crate::demand::MoqTrackDemand;
use crate::error::MoqError;
use crate::ffi::Poisonable;

/// Divides one connection's send estimate among the tracks sharing it.
///
/// Minted by [`MoqSession::allocator`](crate::session::MoqSession::allocator).
/// Clones share one reservation registry, so two handles from the same session
/// see each other's claims.
#[derive(uniffi::Object)]
pub struct MoqAllocator {
	allocator: moq_net::bandwidth::Allocator,
}

impl MoqAllocator {
	pub(crate) fn new(allocator: moq_net::bandwidth::Allocator) -> Self {
		Self { allocator }
	}

	pub(crate) fn inner(&self) -> &moq_net::bandwidth::Allocator {
		&self.allocator
	}
}

#[uniffi::export]
impl MoqAllocator {
	/// Reserve up to `max_bps` for the track `demand` watches, returning the reservation.
	///
	/// Every track producer hands out its `demand()`, so raw, media, and JSON
	/// tracks reserve the same way. `max_bps` is a ceiling, not a measurement:
	/// reserve the most the track can ever send. The reservation lasts as long as
	/// the returned handle; drop it to hand the room back.
	/// [`MoqReservation::update`] moves the ceiling without claiming twice.
	pub fn reserve(&self, demand: &MoqTrackDemand, max_bps: u64) -> Arc<MoqReservation> {
		let _guard = crate::ffi::enter();
		Arc::new(MoqReservation::new(
			self.allocator
				.reserve(demand.inner(), moq_net::bandwidth::Rate::from_bps(max_bps)),
		))
	}
}

/// One track's standing claim on a [`MoqAllocator`].
///
/// [`rate`](Self::rate) is [`moq_net::bandwidth::Reservation::rate`]: `None`
/// means no estimate, so hold the current rate, and `Some(0)` is a real zero rate.
#[derive(uniffi::Object)]
pub struct MoqReservation {
	/// `None` once [`cancel`](Self::cancel) let go of it.
	claim: std::sync::Mutex<Option<Claim>>,
}

/// Who keeps a [`MoqReservation`]'s claim alive.
enum Claim {
	/// From [`MoqAllocator::reserve`]: the handle is the claim.
	Owned(Arc<moq_net::bandwidth::Reservation>),
	/// A producer's own claim, such as a video producer's. Weak, so a handle the caller keeps
	/// cannot hold the room after the producer finishes or moves to another track.
	Borrowed(std::sync::Weak<moq_net::bandwidth::Reservation>),
}

impl MoqReservation {
	pub(crate) fn new(inner: moq_net::bandwidth::Reservation) -> Self {
		Self {
			claim: std::sync::Mutex::new(Some(Claim::Owned(Arc::new(inner)))),
		}
	}

	/// A view of a claim `owner` holds, released when the owner drops it.
	pub(crate) fn borrowed(owner: &Arc<moq_net::bandwidth::Reservation>) -> Self {
		Self {
			claim: std::sync::Mutex::new(Some(Claim::Borrowed(Arc::downgrade(owner)))),
		}
	}

	/// The claim, or `None` once its owner released it or this handle was cancelled.
	fn get(&self) -> Option<Arc<moq_net::bandwidth::Reservation>> {
		match self.claim.lock().recover().as_ref()? {
			Claim::Owned(inner) => Some(inner.clone()),
			Claim::Borrowed(inner) => inner.upgrade(),
		}
	}

	#[cfg(test)]
	pub(crate) fn consume(&self) -> moq_net::bandwidth::Consumer {
		self.get().expect("reservation released").consume()
	}
}

#[uniffi::export]
impl MoqReservation {
	/// This reservation's slice right now, in bits per second.
	///
	/// `None` means no estimate: hold the current rate. `Some(0)` is a real zero
	/// rate. While nothing subscribes to the track (on a session's allocator, nothing
	/// through its own connection), this is the slice it would get back, without
	/// claiming it from the others. `None` too once a producer that
	/// owns this claim releases it.
	pub fn rate(&self) -> Option<u64> {
		let _guard = crate::ffi::enter();
		self.get()?.rate().map(moq_net::bandwidth::Rate::as_bps)
	}

	/// Change the ceiling, keeping the same claim. Does nothing once a producer that
	/// owns this claim releases it, or after [`cancel`](Self::cancel).
	pub fn update(&self, max_bps: u64) {
		let _guard = crate::ffi::enter();
		if let Some(inner) = self.get() {
			inner.update(moq_net::bandwidth::Rate::from_bps(max_bps));
		}
	}

	/// Let go of the claim here, not when the handle is: one from
	/// [`MoqAllocator::reserve`] returns its slice to the other reservations, while a
	/// producer's own claim stays the producer's and only this view of it ends. Afterward
	/// [`rate`](Self::rate) is `None`. Terminal.
	pub fn cancel(&self) {
		let _guard = crate::ffi::enter();
		let claim = self.claim.lock().recover().take();
		drop(claim);
	}
}

/// Divides one connection's receive estimate among the broadcasts watched over it,
/// mirroring [`moq_net::bandwidth::Viewers`].
///
/// Minted by [`MoqSession::viewers`](crate::session::MoqSession::viewers). Handles from
/// one session share a registry, and the session sends what its viewers' ceilings add
/// up to as its PROBE target, so a peer that probes raises the estimate toward it.
#[derive(uniffi::Object)]
pub struct MoqViewers {
	inner: moq_net::bandwidth::Viewers,
}

impl MoqViewers {
	pub(crate) fn new(inner: moq_net::bandwidth::Viewers) -> Self {
		Self { inner }
	}
}

#[uniffi::export]
impl MoqViewers {
	/// Watch a broadcast receiving at most `max_bps`, returning its viewer.
	///
	/// `max_bps` is a ceiling: what the largest rendition the player would switch to
	/// needs, not what it is receiving. The claim lasts as long as the returned handle;
	/// drop it once the broadcast stops being watched. Holding one requests the receive
	/// estimate, like [`MoqSession::recv_bandwidth`](crate::session::MoqSession::recv_bandwidth).
	///
	/// Errors with [`MoqError::OutOfRange`], watching nothing, when the ceilings would sum
	/// above [`moq_net::bandwidth::Viewers::MAX_TARGET`] (`2^53 - 1`).
	pub fn watch(&self, max_bps: u64) -> Result<Arc<MoqViewer>, MoqError> {
		let _guard = crate::ffi::enter();
		let inner = self
			.inner
			.watch(moq_net::bandwidth::Rate::from_bps(max_bps))
			.map_err(out_of_range)?;
		Ok(Arc::new(MoqViewer {
			inner: std::sync::Mutex::new(Some(inner)),
		}))
	}

	/// Send `target_bps` as the PROBE target instead of the viewers' sum, or `None` to
	/// follow them again. `Some(0)` sends no target.
	///
	/// Errors with [`MoqError::OutOfRange`], keeping the previous override, for a target
	/// above `2^53 - 1`.
	pub fn set_target(&self, target_bps: Option<u64>) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.inner
			.set_target(target_bps.map(moq_net::bandwidth::Rate::from_bps))
			.map_err(out_of_range)
	}
}

/// A viewer ceiling or target refused for passing the PROBE target's limit.
fn out_of_range(err: moq_net::Error) -> MoqError {
	MoqError::OutOfRange {
		reason: format!(
			"{err}: viewer targets sum to at most {} bps",
			moq_net::bandwidth::Viewers::MAX_TARGET.as_bps()
		),
	}
}

/// One watched broadcast's standing claim on a [`MoqViewers`].
///
/// [`rate`](Self::rate) is [`moq_net::bandwidth::Viewer::rate`]: `None` means no
/// receive estimate, so hold the current selection.
#[derive(uniffi::Object)]
pub struct MoqViewer {
	/// `None` once [`cancel`](Self::cancel) let go of it.
	inner: std::sync::Mutex<Option<moq_net::bandwidth::Viewer>>,
}

#[uniffi::export]
impl MoqViewer {
	/// This viewer's slice of the receive estimate right now, in bits per second.
	///
	/// `None` means no estimate: hold the current selection. `Some(0)` is a real zero rate.
	/// `None` too after [`cancel`](Self::cancel).
	pub fn rate(&self) -> Option<u64> {
		let _guard = crate::ffi::enter();
		self.inner
			.lock()
			.recover()
			.as_ref()?
			.rate()
			.map(moq_net::bandwidth::Rate::as_bps)
	}

	/// Change the ceiling, keeping the same claim.
	///
	/// Errors with [`MoqError::OutOfRange`], keeping the previous ceiling, when the
	/// ceilings would sum above `2^53 - 1`, and with [`MoqError::Cancelled`] after
	/// [`cancel`](Self::cancel).
	pub fn update(&self, max_bps: u64) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.inner
			.lock()
			.checked()?
			.as_ref()
			.ok_or(MoqError::Cancelled)?
			.update(moq_net::bandwidth::Rate::from_bps(max_bps))
			.map_err(out_of_range)
	}

	/// Stop watching the broadcast here, not when the handle is, returning its slice of the
	/// receive estimate to the other viewers. Terminal.
	pub fn cancel(&self) {
		let _guard = crate::ffi::enter();
		let viewer = self.inner.lock().recover().take();
		drop(viewer);
	}
}

/// How a [`MoqRateControl`] maps a reservation's grant onto the bitrate a sender produces.
#[derive(Clone, Debug, uniffi::Record)]
pub struct MoqRatePolicy {
	/// The most the sender produces, normally its configured bitrate. The grant only lowers it.
	pub max_bps: u64,
	/// The next lower rendition's `max_bps`, when this one is encoded beside lower renditions
	/// of the same source. A grant below `(max_bps + 2 * lower_bps) / 3` then disables this
	/// one, since the lower rendition serves viewers better than a starved copy of this one.
	/// Absent for the lowest or only rendition, which never disables.
	#[uniffi(default = None)]
	pub lower_bps: Option<u64>,
}

/// What a sender following a [`MoqRateControl`] should be doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MoqRateTarget {
	/// Produce at this bitrate, and advertise the rendition as enabled.
	Enabled {
		/// The bitrate to produce at, in bits per second.
		bitrate_bps: u64,
	},
	/// Stop sending, and advertise the rendition as disabled until a later target enables it.
	Disabled,
}

impl From<moq_mux::rate::Target> for MoqRateTarget {
	fn from(target: moq_mux::rate::Target) -> Self {
		match target {
			moq_mux::rate::Target::Enabled(rate) => Self::Enabled {
				bitrate_bps: rate.as_bps(),
			},
			moq_mux::rate::Target::Disabled => Self::Disabled,
		}
	}
}

/// Turns a reservation's grant into a sender's target, the way moq-ffi's own encoders follow it.
///
/// Drops apply at once, raises climb at most 25% per second, and moves under 5% are ignored,
/// so a jittering grant doesn't retune the sender on every frame. For a sender that encodes
/// on its own, such as a pre-encoded track whose encoder the caller retunes: call
/// [`update`](Self::update) on every frame and apply what it returns.
#[derive(uniffi::Object)]
pub struct MoqRateControl {
	inner: std::sync::Mutex<moq_mux::rate::Control>,
}

#[uniffi::export]
impl MoqRateControl {
	/// Start at the policy's `max_bps`, until a grant says otherwise.
	#[uniffi::constructor]
	pub fn new(policy: MoqRatePolicy) -> Arc<Self> {
		let mut native = moq_mux::rate::Policy::new(moq_net::bandwidth::Rate::from_bps(policy.max_bps));
		native.lower = policy.lower_bps.map(moq_net::bandwidth::Rate::from_bps);
		Arc::new(Self {
			inner: std::sync::Mutex::new(moq_mux::rate::Control::new(native)),
		})
	}

	/// What the sender should currently be doing.
	pub fn target(&self) -> MoqRateTarget {
		self.inner.lock().recover().target().into()
	}

	/// Feed `reservation`'s current grant, returning the new target when it moved enough to
	/// apply, or `None` to keep doing what the last target said.
	///
	/// A rendition only disables while a session probes for the reservation, since nothing
	/// else could raise the grant to resume it. A missing grant (no estimate) holds the target.
	pub fn update(&self, reservation: &MoqReservation) -> Option<MoqRateTarget> {
		let _guard = crate::ffi::enter();
		// A released claim has no grant, which holds the target like a missing estimate.
		let grant = reservation.get()?.consume();
		let mut control = self.inner.lock().recover();
		control.set_probed(grant.probed());
		control.update(grant.peek(), kio::clock::now()).map(Into::into)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	use crate::producer::{MoqBroadcastProducer, MoqTrackProducer};

	fn allocator(estimate: &moq_net::bandwidth::Producer) -> Arc<MoqAllocator> {
		Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
			estimate.consume(),
		)))
	}

	fn named_track(broadcast: &MoqBroadcastProducer, name: &str) -> Arc<MoqTrackProducer> {
		broadcast.publish_track(name.into(), None).unwrap()
	}

	/// Two reservations on one allocator split a 3 Mbps estimate to at most 3 Mbps.
	#[test]
	fn concurrent_reservations_split_the_estimate() {
		let estimate = moq_net::bandwidth::Producer::new();
		let bandwidth = allocator(&estimate);
		let broadcast = MoqBroadcastProducer::new().unwrap();

		let first = named_track(&broadcast, "a");
		let _first_sub = first.consume(None).unwrap();
		let first = bandwidth.reserve(&first.demand().unwrap(), 4_000_000);

		let second = named_track(&broadcast, "b");
		let _second_sub = second.consume(None).unwrap();
		let second = bandwidth.reserve(&second.demand().unwrap(), 2_000_000);

		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
			.unwrap();

		let a = first.rate().unwrap();
		let b = second.rate().unwrap();
		assert!(a + b <= 3_000_000, "{a} + {b} oversubscribed");
		assert_eq!(a, 1_500_000);
		assert_eq!(b, 1_500_000);
	}

	/// Two allocator handles share one registry, so a reservation on one is
	/// visible to the other.
	#[test]
	fn cloned_handles_see_each_others_reservations() {
		let estimate = moq_net::bandwidth::Producer::new();
		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
			.unwrap();
		let allocator = moq_net::bandwidth::Allocator::new(estimate.consume());
		let first = Arc::new(MoqAllocator::new(allocator.clone()));
		let second = Arc::new(MoqAllocator::new(allocator));
		let broadcast = MoqBroadcastProducer::new().unwrap();

		let track = named_track(&broadcast, "a");
		let _sub = track.consume(None).unwrap();
		let reserved = first.reserve(&track.demand().unwrap(), 4_000_000);
		assert_eq!(reserved.rate(), Some(3_000_000));

		let other = named_track(&broadcast, "b");
		let _other_sub = other.consume(None).unwrap();
		let other = second.reserve(&other.demand().unwrap(), 4_000_000);
		assert_eq!(reserved.rate(), Some(1_500_000));
		assert_eq!(other.rate(), Some(1_500_000));
	}

	#[test]
	fn dropping_a_reservation_frees_its_share() {
		let estimate = moq_net::bandwidth::Producer::new();
		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
			.unwrap();
		let bandwidth = allocator(&estimate);
		let broadcast = MoqBroadcastProducer::new().unwrap();

		let first = named_track(&broadcast, "a");
		let _first_sub = first.consume(None).unwrap();
		let first = bandwidth.reserve(&first.demand().unwrap(), 4_000_000);

		let second = named_track(&broadcast, "b");
		let _second_sub = second.consume(None).unwrap();
		let second = bandwidth.reserve(&second.demand().unwrap(), 2_000_000);
		assert_eq!(second.rate(), Some(1_500_000));

		drop(first);
		assert_eq!(second.rate(), Some(2_000_000));

		// Cancelling frees the share while the handle lives.
		second.cancel();
		assert_eq!(second.rate(), None);
		second.update(1_000_000);
		assert_eq!(second.rate(), None);
	}

	#[tokio::test]
	async fn zero_ceiling_releases_a_retained_reservation() {
		use crate::producer::MoqTrackInfo;
		use moq_net::bandwidth::Rate;

		let estimate = moq_net::bandwidth::Producer::new();
		let bandwidth = allocator(&estimate);
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let encoder = broadcast
			.publish_track(
				"encoder".into(),
				Some(MoqTrackInfo {
					priority: 1,
					max_age: None,
					refresh: Default::default(),
					timescale: None,
					compression: None,
				}),
			)
			.unwrap();
		let _encoder_sub = encoder.consume(None).unwrap();
		let encoder = encoder.demand().unwrap();
		let sibling = named_track(&broadcast, "sibling");
		let _sibling_sub = sibling.consume(None).unwrap();

		let retired = bandwidth.reserve(&encoder, u64::MAX);
		let replacement = bandwidth.reserve(&encoder, 1);
		let sibling = bandwidth.reserve(&sibling.demand().unwrap(), 1);
		let mut grant = sibling.consume();

		estimate.set(Some(Rate::from_bps(1_000_000))).unwrap();
		assert_eq!(grant.changed().await.unwrap(), Some(Rate::ZERO));
		retired.update(0);
		assert_eq!(grant.changed().await.unwrap(), Some(Rate::from_bps(1)));
		assert_eq!(retired.rate(), Some(0));
		assert_eq!(replacement.rate(), Some(1));

		retired.update(u64::MAX);
		assert_eq!(grant.changed().await.unwrap(), Some(Rate::ZERO));
		retired.update(0);
		retired.update(0);
		assert_eq!(grant.changed().await.unwrap(), Some(Rate::from_bps(1)));
		assert!(encoder.wanted());
	}

	/// A missing estimate (disconnected) reports `None`; a later value is a grant
	/// again. Reservations survive the gap.
	#[test]
	fn a_reservation_reports_none_while_disconnected() {
		let estimate = moq_net::bandwidth::Producer::new();
		let bandwidth = allocator(&estimate);
		let broadcast = MoqBroadcastProducer::new().unwrap();

		let track = named_track(&broadcast, "a");
		let _sub = track.consume(None).unwrap();
		let reserved = bandwidth.reserve(&track.demand().unwrap(), 4_000_000);

		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(2_000_000)))
			.unwrap();
		assert_eq!(reserved.rate(), Some(2_000_000));

		estimate.set(None).unwrap();
		assert_eq!(reserved.rate(), None);

		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(1_000_000)))
			.unwrap();
		assert_eq!(reserved.rate(), Some(1_000_000));
	}

	/// Two viewers split a 3 Mbps receive estimate max-min fair by ceiling.
	#[test]
	fn viewers_split_the_receive_estimate() {
		let estimate = moq_net::bandwidth::Producer::new();
		let viewers = MoqViewers::new(moq_net::bandwidth::Viewers::new(estimate.weak()));

		let first = viewers.watch(4_000_000).unwrap();
		let second = viewers.watch(1_000_000).unwrap();
		assert_eq!(first.rate(), None);

		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
			.unwrap();
		assert_eq!(first.rate(), Some(2_000_000));
		assert_eq!(second.rate(), Some(1_000_000));

		second.update(4_000_000).unwrap();
		assert_eq!(first.rate(), Some(1_500_000));

		drop(second);
		assert_eq!(first.rate(), Some(3_000_000));

		// Cancelling stops watching while the handle lives.
		let third = viewers.watch(3_000_000).unwrap();
		assert_eq!(first.rate(), Some(1_500_000));
		third.cancel();
		assert_eq!((first.rate(), third.rate()), (Some(3_000_000), None));
		assert!(matches!(third.update(1), Err(MoqError::Cancelled)));
	}

	/// Ceilings and overrides past what a PROBE target carries are refused as out of range.
	#[test]
	fn viewer_targets_past_the_limit_are_out_of_range() {
		let viewers = MoqViewers::new(moq_net::bandwidth::Viewers::default());
		let max = moq_net::bandwidth::Viewers::MAX_TARGET.as_bps();
		let refused = |res: Result<(), MoqError>| matches!(res, Err(MoqError::OutOfRange { .. }));

		assert!(refused(viewers.watch(u64::MAX).map(drop)));
		let viewer = viewers.watch(max).unwrap();
		assert!(refused(viewers.watch(1).map(drop)));
		assert!(refused(viewer.update(max + 1)));
		assert!(refused(viewers.set_target(Some(max + 1))));
		viewers.set_target(Some(max)).unwrap();
	}

	/// A rung follows its reservation's grant down, but never disables while no session
	/// probes for it, since nothing could then raise the grant to resume it. A missing
	/// grant holds the target.
	#[test]
	fn a_rate_control_disables_only_while_probed() {
		let estimate = moq_net::bandwidth::Producer::new();
		let bandwidth = allocator(&estimate);
		let broadcast = MoqBroadcastProducer::new().unwrap();

		let track = named_track(&broadcast, "a");
		let _sub = track.consume(None).unwrap();
		let reserved = bandwidth.reserve(&track.demand().unwrap(), 6_000_000);
		let control = MoqRateControl::new(MoqRatePolicy {
			max_bps: 6_000_000,
			lower_bps: Some(2_000_000),
		});
		assert_eq!(control.target(), MoqRateTarget::Enabled { bitrate_bps: 6_000_000 });
		assert_eq!(control.update(&reserved), None);

		// Below the 3.33 Mbps boundary, but unprobed: follow it like any sender.
		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
			.unwrap();
		assert_eq!(
			control.update(&reserved),
			Some(MoqRateTarget::Enabled { bitrate_bps: 3_000_000 })
		);

		estimate.set(None).unwrap();
		assert_eq!(control.update(&reserved), None);
		assert_eq!(control.target(), MoqRateTarget::Enabled { bitrate_bps: 3_000_000 });
	}

	#[test]
	fn a_share_wakes_a_parked_thread() {
		let estimate = moq_net::bandwidth::Producer::new();
		let bandwidth = allocator(&estimate);
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let track = named_track(&broadcast, "a");
		let reserved = bandwidth.reserve(&track.demand().unwrap(), 4_000_000);
		let mut consumer = reserved.consume();

		// Signalled once `changed()` has returned from its first poll, parked on the share.
		let (parked, parked_rx) = std::sync::mpsc::channel();
		let handle = std::thread::spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					let mut changed = std::pin::pin!(consumer.changed());
					let mut parked = Some(parked);
					std::future::poll_fn(|cx| {
						let poll = changed.as_mut().poll(cx);
						if let Some(parked) = parked.take() {
							parked.send(()).unwrap();
						}
						poll
					})
					.await
				})
		});

		parked_rx.recv().unwrap();
		let _sub = track.consume(None).unwrap();
		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(1_000_000)))
			.unwrap();
		let grant = handle.join().expect("follow thread panicked").expect("share closed");
		assert_eq!(grant, Some(moq_net::bandwidth::Rate::from_bps(1_000_000)));
	}
}

/// An owned bandwidth estimate; holding it requests estimates until released.
#[derive(uniffi::Object)]
pub struct MoqBandwidthConsumer {
	inner: crate::ffi::Polled<moq_net::bandwidth::Consumer>,
}

impl MoqBandwidthConsumer {
	pub(crate) fn new(inner: moq_net::bandwidth::Consumer) -> Self {
		Self {
			inner: crate::ffi::Polled::new(inner),
		}
	}
}

#[uniffi::export]
impl MoqBandwidthConsumer {
	/// The current estimate in bits per second, or None while unavailable.
	pub fn rate(&self) -> Option<u64> {
		self.inner
			.peek(moq_net::bandwidth::Consumer::peek)
			.flatten()
			.map(moq_net::bandwidth::Rate::as_bps)
	}

	/// Wait for the estimate to change and return the new [`rate`](Self::rate), erroring when
	/// its producer closes.
	pub async fn rate_changed(&self) -> Result<Option<u64>, MoqError> {
		self.inner
			.wait(|inner, waiter| {
				std::task::Poll::Ready(Ok(
					std::task::ready!(inner.poll_changed(waiter))?.map(moq_net::bandwidth::Rate::as_bps)
				))
			})
			.await
	}

	/// Release this consumer's demand, including a pending wait.
	pub fn cancel(&self) {
		self.inner.cancel();
	}
}

#[cfg(test)]
mod consumer_tests {
	use super::*;
	use std::{
		future::Future,
		task::{Context, Waker},
	};

	#[tokio::test]
	async fn owned_consumer_reads_while_waiting_and_cancel_releases_demand() {
		tokio::time::pause();
		let producer = moq_net::bandwidth::Producer::new();
		let consumer = MoqBandwidthConsumer::new(producer.consume());
		assert!(producer.demand().wanted());
		let mut changed = std::pin::pin!(consumer.rate_changed());
		assert!(
			changed
				.as_mut()
				.poll(&mut Context::from_waker(Waker::noop()))
				.is_pending()
		);
		producer.set(Some(moq_net::bandwidth::Rate::from_bps(123))).unwrap();
		assert_eq!(consumer.rate(), Some(123));
		assert_eq!(changed.await.unwrap(), Some(123));
		let mut changed = std::pin::pin!(consumer.rate_changed());
		assert!(
			changed
				.as_mut()
				.poll(&mut Context::from_waker(Waker::noop()))
				.is_pending()
		);
		consumer.cancel();
		assert!(!producer.demand().wanted());
		assert_eq!(consumer.rate(), None);
		assert!(matches!(changed.await, Err(MoqError::Cancelled)));
	}

	#[test]
	fn dropping_the_owned_consumer_releases_demand() {
		let producer = moq_net::bandwidth::Producer::new();
		let consumer = MoqBandwidthConsumer::new(producer.consume());
		assert!(producer.demand().wanted());
		drop(consumer);
		assert!(!producer.demand().wanted());
	}

	#[tokio::test]
	async fn producer_closure_ends_changed() {
		tokio::time::pause();
		let producer = moq_net::bandwidth::Producer::new();
		let consumer = MoqBandwidthConsumer::new(producer.consume());
		drop(producer);
		assert!(consumer.rate_changed().await.is_err());
	}
}
