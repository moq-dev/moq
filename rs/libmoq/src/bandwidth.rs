//! Session bandwidth allocator and per-track reservation, and the receive-side
//! viewers, mirroring [`moq_net::bandwidth`].

use std::sync::Arc;

use crate::{Error, Id, NonZeroSlab, State, ffi};

/// Allocators minted from a session, plus the reservations taken against them, and
/// the same for the receive side's viewers.
#[derive(Default)]
pub(crate) struct Bandwidth {
	allocators: NonZeroSlab<moq_net::bandwidth::Allocator>,
	reservations: NonZeroSlab<Claim>,
	consumers: NonZeroSlab<Arc<Consumer>>,
	viewers: NonZeroSlab<moq_net::bandwidth::Viewers>,
	controls: NonZeroSlab<RateControl>,
	viewer: NonZeroSlab<moq_net::bandwidth::Viewer>,
}

struct RateControl {
	inner: moq_mux::rate::Control,
	grant: moq_net::bandwidth::Consumer,
}

impl RateControl {
	fn update(&mut self) -> Option<moq_mux::rate::Target> {
		self.apply(self.grant.peek(), self.grant.probed())
	}

	fn apply(&mut self, grant: Option<moq_net::bandwidth::Rate>, probed: bool) -> Option<moq_mux::rate::Target> {
		self.inner.set_probed(probed);
		self.inner.update(grant, kio::clock::now())
	}
}

/// Who keeps a reservation handle's claim alive.
enum Claim {
	/// From [`moq_allocator_reserve`]: the handle is the claim.
	Owned(Arc<moq_net::bandwidth::Reservation>),
	/// A producer's own claim. Weak, so a handle the caller keeps cannot hold the room
	/// after the producer finishes or moves to another track.
	Borrowed(std::sync::Weak<moq_net::bandwidth::Reservation>),
}

impl Bandwidth {
	pub fn insert(&mut self, allocator: moq_net::bandwidth::Allocator) -> Result<Id, Error> {
		self.allocators.insert(allocator)
	}

	pub fn allocator(&self, id: Id) -> Result<moq_net::bandwidth::Allocator, Error> {
		self.allocators.get(id).cloned().ok_or(Error::NotFound)
	}

	pub fn close(&mut self, id: Id) -> Result<(), Error> {
		self.allocators.remove(id).ok_or(Error::NotFound)?;
		Ok(())
	}

	pub fn reserve(&mut self, allocator: Id, demand: &moq_net::track::Demand, max_bps: u64) -> Result<Id, Error> {
		let allocator = self.allocator(allocator)?;
		let reservation = allocator.reserve(demand, moq_net::bandwidth::Rate::from_bps(max_bps));
		self.reservations.insert(Claim::Owned(Arc::new(reservation)))
	}

	/// A handle viewing a claim `owner` holds, released when the owner drops it.
	pub fn borrow(&mut self, owner: &Arc<moq_net::bandwidth::Reservation>) -> Result<Id, Error> {
		self.reservations.insert(Claim::Borrowed(Arc::downgrade(owner)))
	}

	/// The handle's claim, or `None` once the producer that owned it released it.
	pub fn reservation(&self, id: Id) -> Result<Option<Arc<moq_net::bandwidth::Reservation>>, Error> {
		Ok(match self.reservations.get(id).ok_or(Error::NotFound)? {
			Claim::Owned(inner) => Some(inner.clone()),
			Claim::Borrowed(inner) => inner.upgrade(),
		})
	}

	pub fn reservation_close(&mut self, id: Id) -> Result<(), Error> {
		self.reservations.remove(id).ok_or(Error::NotFound)?;
		Ok(())
	}

	pub fn insert_viewers(&mut self, viewers: moq_net::bandwidth::Viewers) -> Result<Id, Error> {
		self.viewers.insert(viewers)
	}
}

/// The session's bandwidth allocator. Clones share one reservation registry.
///
/// Returns a non-zero handle, or a negative error if the session is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_session_allocator(session: u32) -> i32 {
	ffi::enter(move || {
		let session = ffi::parse_id(session)?;
		let mut state = State::lock();
		let allocator = state.session.allocator(session)?;
		state.bandwidth.insert(allocator)
	})
}

/// Release an allocator handle. Reservations taken against it stay until they
/// themselves are closed (or the session's allocator is gone).
#[unsafe(no_mangle)]
pub extern "C" fn moq_allocator_close(allocator: u32) -> i32 {
	ffi::enter(move || {
		let allocator = ffi::parse_id(allocator)?;
		State::lock().bandwidth.close(allocator)
	})
}

/// Reserve up to `max_bps` for `track`, returning a reservation handle.
///
/// `max_bps` is a ceiling, not a measurement: reserve the most the track can
/// ever send. Drop the reservation with [`moq_reservation_close`] to hand the
/// room back.
#[unsafe(no_mangle)]
pub extern "C" fn moq_allocator_reserve(allocator: u32, track: u32, max_bps: u64) -> i32 {
	ffi::enter(move || {
		let allocator = ffi::parse_id(allocator)?;
		let track = ffi::parse_id(track)?;
		let mut state = State::lock();
		let demand = state.publish.track_demand(track)?;
		state.bandwidth.reserve(allocator, &demand, max_bps)
	})
}

/// This reservation's slice right now, in bits per second.
///
/// `present` is false when there is no estimate: hold the current rate. `present`
/// true and `bps` 0 is a real zero rate. While nothing subscribes to the track (on
/// a session's allocator, nothing through its own connection), `bps` is the slice
/// it would get back, without claiming it from the others.
/// `present` is false too once the producer that owns this claim releases it.
///
/// # Safety
/// - `bps` and `present` must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_reservation_rate(reservation: u32, bps: *mut u64, present: *mut bool) -> i32 {
	ffi::enter(move || {
		let reservation = ffi::parse_id(reservation)?;
		let bps = unsafe { ffi::out_ptr(bps)? };
		let present = unsafe { ffi::out_ptr(present)? };
		match State::lock()
			.bandwidth
			.reservation(reservation)?
			.and_then(|inner| inner.rate())
		{
			Some(rate) => {
				unsafe { bps.write(rate.as_bps()) };
				unsafe { present.write(true) };
			}
			None => {
				unsafe { bps.write(0) };
				unsafe { present.write(false) };
			}
		}
		Ok(())
	})
}

/// Change the ceiling, keeping the same claim. Does nothing once the producer that
/// owns this claim releases it.
#[unsafe(no_mangle)]
pub extern "C" fn moq_reservation_update(reservation: u32, max_bps: u64) -> i32 {
	ffi::enter(move || {
		let reservation = ffi::parse_id(reservation)?;
		if let Some(inner) = State::lock().bandwidth.reservation(reservation)? {
			inner.update(moq_net::bandwidth::Rate::from_bps(max_bps));
		}
		Ok(())
	})
}

/// Release a reservation, handing its share back to siblings.
///
/// Closing an accessor returned by a video or audio producer does not release
/// the encoder's claim, and keeping it open does not hold it: the claim lasts
/// until the producer is finished.
#[unsafe(no_mangle)]
pub extern "C" fn moq_reservation_close(reservation: u32) -> i32 {
	ffi::enter(move || {
		let reservation = ffi::parse_id(reservation)?;
		State::lock().bandwidth.reservation_close(reservation)
	})
}

/// The session's viewers, dividing the receive estimate among watched broadcasts.
///
/// Clones share one registry, and the session sends the viewers' ceilings summed as its
/// PROBE target. Returns a non-zero handle, or a negative error if the session is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_session_viewers(session: u32) -> i32 {
	ffi::enter(move || {
		let session = ffi::parse_id(session)?;
		let mut state = State::lock();
		let viewers = state.session.viewers(session)?;
		state.bandwidth.insert_viewers(viewers)
	})
}

/// Release a viewers handle. Viewers watched through it stay until each is closed (or
/// the session's viewers are gone).
#[unsafe(no_mangle)]
pub extern "C" fn moq_viewers_close(viewers: u32) -> i32 {
	ffi::enter(move || {
		let viewers = ffi::parse_id(viewers)?;
		State::lock().bandwidth.viewers.remove(viewers).ok_or(Error::NotFound)?;
		Ok(())
	})
}

/// Watch a broadcast receiving at most `max_bps`, returning a viewer handle.
///
/// `max_bps` is a ceiling: what the largest rendition you would switch to needs, not
/// what you are receiving. Holding the viewer requests the receive estimate, like a
/// [`moq_session_recv_bandwidth`] consumer. Close it with [`moq_viewer_close`] once the
/// broadcast stops being watched. Returns [`MOQ_ERROR_OUT_OF_RANGE`](crate::MOQ_ERROR_OUT_OF_RANGE),
/// watching nothing, when the ceilings would sum above `2^53 - 1`.
#[unsafe(no_mangle)]
pub extern "C" fn moq_viewers_watch(viewers: u32, max_bps: u64) -> i32 {
	ffi::enter(move || {
		let viewers = ffi::parse_id(viewers)?;
		let mut state = State::lock();
		let viewer = state
			.bandwidth
			.viewers
			.get(viewers)
			.ok_or(Error::NotFound)?
			.watch(moq_net::bandwidth::Rate::from_bps(max_bps))
			.map_err(out_of_range)?;
		state.bandwidth.viewer.insert(viewer)
	})
}

/// Send `target_bps` as the PROBE target instead of the viewers' sum.
///
/// `present` false follows the viewers again. `present` true and `target_bps` 0 sends
/// no target. Returns [`MOQ_ERROR_OUT_OF_RANGE`](crate::MOQ_ERROR_OUT_OF_RANGE), keeping the
/// previous override, for a target above `2^53 - 1`.
#[unsafe(no_mangle)]
pub extern "C" fn moq_viewers_set_target(viewers: u32, target_bps: u64, present: bool) -> i32 {
	ffi::enter(move || {
		let viewers = ffi::parse_id(viewers)?;
		State::lock()
			.bandwidth
			.viewers
			.get(viewers)
			.ok_or(Error::NotFound)?
			.set_target(present.then(|| moq_net::bandwidth::Rate::from_bps(target_bps)))
			.map_err(out_of_range)
	})
}

/// This viewer's slice of the receive estimate right now, in bits per second.
///
/// `present` is false when there is no estimate: keep the current rendition. `present`
/// true and `bps` 0 is a real zero rate.
///
/// # Safety
/// - `bps` and `present` must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_viewer_rate(viewer: u32, bps: *mut u64, present: *mut bool) -> i32 {
	ffi::enter(move || {
		let viewer = ffi::parse_id(viewer)?;
		let bps = unsafe { ffi::out_ptr(bps)? };
		let present = unsafe { ffi::out_ptr(present)? };
		let rate = State::lock()
			.bandwidth
			.viewer
			.get(viewer)
			.ok_or(Error::NotFound)?
			.rate();
		unsafe { bps.write(rate.map_or(0, moq_net::bandwidth::Rate::as_bps)) };
		unsafe { present.write(rate.is_some()) };
		Ok(())
	})
}

/// Change the viewer's ceiling, keeping the same claim.
///
/// Returns [`MOQ_ERROR_OUT_OF_RANGE`](crate::MOQ_ERROR_OUT_OF_RANGE), keeping the previous
/// ceiling, when the ceilings would sum above `2^53 - 1`.
#[unsafe(no_mangle)]
pub extern "C" fn moq_viewer_update(viewer: u32, max_bps: u64) -> i32 {
	ffi::enter(move || {
		let viewer = ffi::parse_id(viewer)?;
		State::lock()
			.bandwidth
			.viewer
			.get(viewer)
			.ok_or(Error::NotFound)?
			.update(moq_net::bandwidth::Rate::from_bps(max_bps))
			.map_err(out_of_range)
	})
}

/// A viewer ceiling or target refused for passing the PROBE target's limit.
fn out_of_range(err: moq_net::Error) -> Error {
	Error::OutOfRange(format!(
		"{err}: viewer targets sum to at most {} bps",
		moq_net::bandwidth::Viewers::MAX_TARGET.as_bps()
	))
}

/// Release a viewer, handing its share back to the others and lowering the PROBE target.
#[unsafe(no_mangle)]
pub extern "C" fn moq_viewer_close(viewer: u32) -> i32 {
	ffi::enter(move || {
		let viewer = ffi::parse_id(viewer)?;
		// Released outside the lock.
		let viewer = State::lock().bandwidth.viewer.remove(viewer).ok_or(Error::NotFound)?;
		drop(viewer);
		Ok(())
	})
}

/// One owned estimate and, optionally, its single outstanding changed call.
struct Consumer {
	inner: std::sync::Mutex<Option<moq_net::bandwidth::Consumer>>,
	changed: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

/// Hold receive-estimate demand, returning zero if the version has no PROBE.
#[unsafe(no_mangle)]
pub extern "C" fn moq_session_recv_bandwidth(session: u32) -> i32 {
	ffi::enter(move || {
		let session = ffi::parse_id(session)?;
		let mut state = State::lock();
		let Some(inner) = state.session.recv_bandwidth(session)? else {
			return Ok(0);
		};
		let id = state.bandwidth.consumers.insert(Arc::new(Consumer {
			inner: std::sync::Mutex::new(Some(inner)),
			changed: Default::default(),
		}))?;
		Ok::<_, Error>(i32::from(id))
	})
}

/// Read this consumer's estimate in bits per second.
///
/// # Safety
/// - `bps` and `present` must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_bandwidth_consumer_peek(consumer: u32, bps: *mut u64, present: *mut bool) -> i32 {
	ffi::enter(move || {
		let consumer = ffi::parse_id(consumer)?;
		let bps = unsafe { ffi::out_ptr(bps)? };
		let present = unsafe { ffi::out_ptr(present)? };
		let consumer = State::lock()
			.bandwidth
			.consumers
			.get(consumer)
			.cloned()
			.ok_or(Error::NotFound)?;
		let rate = consumer
			.inner
			.lock()
			.unwrap()
			.as_ref()
			.and_then(moq_net::bandwidth::Consumer::peek);
		unsafe { bps.write(rate.map_or(0, moq_net::bandwidth::Rate::as_bps)) };
		unsafe { present.write(rate.is_some()) };
		Ok(())
	})
}

/// Wait for a change, invoking `on_status` once with 1 or a negative error.
///
/// Read the value with `moq_bandwidth_consumer_peek` from the callback. Only one
/// wait may be outstanding; a second returns InvalidConfig. Closing cancels the wait.
///
/// # Safety
/// - `user_data` must remain valid until the callback returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_bandwidth_consumer_changed(
	consumer: u32,
	on_status: ffi::moq_status_callback,
	user_data: *mut std::ffi::c_void,
) -> i32 {
	ffi::enter(move || {
		let consumer = ffi::parse_id(consumer)?;
		let callback = unsafe { ffi::OnStatus::new(user_data, on_status)? };
		let consumer = State::lock()
			.bandwidth
			.consumers
			.get(consumer)
			.cloned()
			.ok_or(Error::NotFound)?;
		let (cancel, cancelled) = tokio::sync::oneshot::channel();
		{
			let mut pending = consumer.changed.lock().unwrap();
			if pending.is_some() {
				return Err(Error::InvalidConfig(
					"a bandwidth change wait is already pending".into(),
				));
			}
			*pending = Some(cancel);
		}
		tokio::spawn(async move {
			// The cleanup runs inside `ffi::run` too, so a panic there still reaches the callback,
			// and the wait has its own so the slot is cleared even when the wait panics.
			let result = ffi::run(async {
				let result = ffi::run(async {
					tokio::select! {
						_ = cancelled => Err(moq_net::Error::Stream(moq_net::StreamError::Cancel).into()),
						result = kio::wait(|waiter| {
							let mut inner = consumer.inner.lock().unwrap();
							let Some(inner) = inner.as_mut() else { return std::task::Poll::Ready(Err(Error::NotFound)); };
							inner.poll_changed(waiter).map(|result| result.map(|_| 1).map_err(Into::into))
						}) => result,
					}
				})
				.await;
				consumer.changed.lock().unwrap().take();
				result
			})
			.await;
			callback.call(result);
		});
		Ok(())
	})
}

/// Release this consumer's demand and cancel any outstanding wait.
///
/// The outstanding `moq_bandwidth_consumer_changed` callback still fires once.
/// Release its `user_data` in that callback, not when this function returns.
#[unsafe(no_mangle)]
pub extern "C" fn moq_bandwidth_consumer_close(consumer: u32) -> i32 {
	ffi::enter(move || {
		let consumer = ffi::parse_id(consumer)?;
		let consumer = State::lock()
			.bandwidth
			.consumers
			.remove(consumer)
			.ok_or(Error::NotFound)?;
		consumer.inner.lock().unwrap().take();
		consumer.changed.lock().unwrap().take();
		Ok(())
	})
}

/// Reserve up to `max_bps` for a pre-encoded media track, returning a reservation handle.
/// Close it with `moq_reservation_close`; it does not own the media handle.
#[unsafe(no_mangle)]
pub extern "C" fn moq_allocator_reserve_media(allocator: u32, media: u32, max_bps: u64) -> i32 {
	ffi::enter(move || {
		let mut state = State::lock();
		let demand = state.publish.media_demand(ffi::parse_id(media)?)?;
		state.bandwidth.reserve(ffi::parse_id(allocator)?, &demand, max_bps)
	})
}

/// How a rate control maps a reservation grant onto a sender's bitrate.
#[repr(C)]
pub struct moq_rate_policy {
	/// Maximum bitrate the sender produces, in bits per second.
	pub max_bps: u64,
	/// Next lower rendition's maximum bitrate, when `has_lower` is true.
	pub lower_bps: u64,
	/// Whether this sender has a lower rendition; the lowest never disables.
	pub has_lower: bool,
}

/// What the sender should produce until its rate control changes again.
#[repr(C)]
pub struct moq_rate_target {
	/// Whether to produce frames and advertise the rendition as enabled.
	pub enabled: bool,
	/// Bitrate to produce in bits per second, or 0 when disabled.
	pub bitrate_bps: u64,
	/// Whether `moq_rate_control_update` changed the target; always false from `moq_rate_control_target`.
	pub changed: bool,
}

impl From<moq_mux::rate::Target> for moq_rate_target {
	fn from(target: moq_mux::rate::Target) -> Self {
		match target {
			moq_mux::rate::Target::Enabled(rate) => Self {
				enabled: true,
				bitrate_bps: rate.as_bps(),
				changed: false,
			},
			moq_mux::rate::Target::Disabled => Self {
				enabled: false,
				bitrate_bps: 0,
				changed: false,
			},
		}
	}
}

/// Create a rate control following this reservation, starting at the policy's maximum bitrate.
///
/// A zero `max_bps` is rejected with `MOQ_ERROR_INVALID_CONFIG`, and a claim its producer
/// already released with `MOQ_ERROR_NOT_FOUND`.
#[unsafe(no_mangle)]
pub extern "C" fn moq_rate_control_create(reservation: u32, policy: moq_rate_policy) -> i32 {
	ffi::enter(move || {
		if policy.max_bps == 0 {
			return Err(Error::InvalidConfig("max_bps must be nonzero".into()));
		}
		let mut native = moq_mux::rate::Policy::new(moq_net::bandwidth::Rate::from_bps(policy.max_bps));
		native.lower = policy
			.has_lower
			.then(|| moq_net::bandwidth::Rate::from_bps(policy.lower_bps));
		let mut state = State::lock();
		let grant = state
			.bandwidth
			.reservation(ffi::parse_id(reservation)?)?
			.ok_or(Error::NotFound)?
			.consume();
		state.bandwidth.controls.insert(RateControl {
			inner: moq_mux::rate::Control::new(native),
			grant,
		})
	})
}

/// Read the current sender target, returning zero or a negative error.
///
/// # Safety
/// - `target` must point to writable storage for one target.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_rate_control_target(control: u32, target: *mut moq_rate_target) -> i32 {
	ffi::enter(move || {
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let target = unsafe { ffi::out_ptr(target)? };
		let current = State::lock()
			.bandwidth
			.controls
			.get(ffi::parse_id(control)?)
			.ok_or(Error::NotFound)?
			.inner
			.target();
		// SAFETY: `out_ptr` validated `target`, and the caller guarantees it is writable.
		unsafe { target.write(current.into()) };
		Ok(())
	})
}

/// Follow the bound reservation's grant on every frame, returning zero or a negative error.
///
/// `target.changed` is true when the target changed and false to hold the last target.
///
/// Drops apply immediately; raises ramp and small moves are ignored. No estimate holds the
/// target. Disabling requires a probing session so the grant can recover. Apply a changed
/// target to your encoder and `moq_publish_media_set_enabled`. Closing the reservation holds
/// the last target; the control owns neither the reservation nor media.
///
/// # Safety
/// - `target` must point to writable storage; its other fields are written only when `changed` is true.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_rate_control_update(control: u32, target: *mut moq_rate_target) -> i32 {
	ffi::enter(move || {
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let target = unsafe { ffi::out_ptr(target)? };
		let mut state = State::lock();
		let control = state
			.bandwidth
			.controls
			.get_mut(ffi::parse_id(control)?)
			.ok_or(Error::NotFound)?;
		match control.update() {
			Some(next) => {
				let next = moq_rate_target {
					changed: true,
					..next.into()
				};
				// SAFETY: `out_ptr` validated `target`, and the caller guarantees it is writable.
				unsafe { target.write(next) };
			}
			// SAFETY: as above. The raw field pointer makes no reference to the other fields, which
			// may be uninitialized and stay as the caller left them.
			None => unsafe { (&raw mut (*target).changed).write(false) },
		}
		Ok(())
	})
}

/// Release a rate control without closing its reservation or media.
#[unsafe(no_mangle)]
pub extern "C" fn moq_rate_control_close(control: u32) -> i32 {
	ffi::enter(move || {
		State::lock()
			.bandwidth
			.controls
			.remove(ffi::parse_id(control)?)
			.ok_or(Error::NotFound)?;
		Ok(())
	})
}

#[cfg(test)]
mod consumer_tests {
	#[tokio::test(start_paused = true)]
	async fn rate_control_probing_disables_and_recovers() {
		use moq_mux::rate::{Control, Policy, Target};
		use moq_net::bandwidth::Rate;
		let estimate = moq_net::bandwidth::Producer::new();
		let mut policy = Policy::new(Rate::from_bps(6_000_000));
		policy.lower = Some(Rate::from_bps(2_000_000));
		let mut control = RateControl {
			inner: Control::new(policy),
			grant: estimate.consume(),
		};
		assert_eq!(
			control.apply(Some(Rate::from_bps(3_000_000)), true),
			Some(Target::Disabled)
		);
		assert_eq!(control.apply(None, true), None);
		tokio::time::advance(std::time::Duration::from_secs(4)).await;
		assert!(matches!(
			control.apply(Some(Rate::from_bps(6_000_000)), true),
			Some(Target::Enabled(_))
		));
		assert_eq!(
			control.apply(Some(Rate::from_bps(3_000_000)), true),
			Some(Target::Disabled)
		);
		assert!(matches!(
			control.apply(Some(Rate::from_bps(3_000_000)), false),
			Some(Target::Enabled(_))
		));
	}

	use super::*;
	use crate::ffi::ReturnCode;

	extern "C" fn changed(user_data: *mut std::ffi::c_void, code: i32) {
		let sender = unsafe { Box::from_raw(user_data as *mut tokio::sync::mpsc::UnboundedSender<i32>) };
		sender.send(code).unwrap();
	}

	#[tokio::test]
	async fn consumer_close_releases_demand_and_completes_pending_callback() {
		tokio::time::pause();
		let producer = moq_net::bandwidth::Producer::new();
		let id = State::lock()
			.bandwidth
			.consumers
			.insert(Arc::new(Consumer {
				inner: std::sync::Mutex::new(Some(producer.consume())),
				changed: Default::default(),
			}))
			.unwrap();
		let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
		let user_data = || Box::into_raw(Box::new(sender.clone())) as *mut std::ffi::c_void;
		assert!(producer.demand().wanted());
		assert_eq!(
			unsafe { moq_bandwidth_consumer_changed(id.into(), Some(changed), user_data()) },
			0
		);
		producer.set(Some(moq_net::bandwidth::Rate::from_bps(321))).unwrap();
		assert_eq!(receiver.recv().await, Some(1));
		let (mut bps, mut present) = (0, false);
		assert_eq!(
			unsafe { moq_bandwidth_consumer_peek(id.into(), &mut bps, &mut present) },
			0
		);
		assert!(present);
		assert_eq!(bps, 321);
		assert_eq!(
			unsafe { moq_bandwidth_consumer_changed(id.into(), Some(changed), user_data()) },
			0
		);
		assert_eq!(moq_bandwidth_consumer_close(id.into()), 0);
		assert!(
			!producer.demand().wanted(),
			"closing releases demand before the callback runs"
		);
		assert!(receiver.recv().await.unwrap() < 0);
	}

	fn insert_control() -> (moq_net::bandwidth::Producer, u32) {
		let estimate = moq_net::bandwidth::Producer::new();
		let policy = moq_mux::rate::Policy::new(moq_net::bandwidth::Rate::from_bps(6_000_000));
		let control = RateControl {
			inner: moq_mux::rate::Control::new(policy),
			grant: estimate.consume(),
		};
		let id = State::lock().bandwidth.controls.insert(control).unwrap();
		(estimate, id.into())
	}

	#[tokio::test(start_paused = true)]
	async fn rate_control_targets_reject_unusable_pointers() {
		let (estimate, control) = insert_control();
		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
			.unwrap();
		let mut storage = [const { std::mem::MaybeUninit::<moq_rate_target>::uninit() }; 2];
		let unaligned = storage
			.as_mut_ptr()
			.cast::<u8>()
			.wrapping_add(1)
			.cast::<moq_rate_target>();
		for target in [std::ptr::null_mut(), unaligned] {
			// SAFETY: both calls refuse the pointer before writing through it.
			unsafe {
				assert_eq!(moq_rate_control_target(control, target), Error::InvalidPointer.code());
				assert_eq!(moq_rate_control_update(control, target), Error::InvalidPointer.code());
			}
		}
		// The refused updates consumed no change.
		let mut target = std::mem::MaybeUninit::<moq_rate_target>::uninit();
		// SAFETY: `target` is writable, and a successful changed update fills it.
		let target = unsafe {
			assert_eq!(moq_rate_control_update(control, target.as_mut_ptr()), 0);
			assert!((&raw const (*target.as_ptr()).changed).read());
			target.assume_init()
		};
		assert_eq!(target.bitrate_bps, 3_000_000);
		assert_eq!(moq_rate_control_close(control), 0);
	}

	#[tokio::test(start_paused = true)]
	async fn rate_control_targets_fill_poisoned_storage() {
		let (estimate, control) = insert_control();
		let mut storage = std::mem::MaybeUninit::<moq_rate_target>::uninit();
		let dst = storage.as_mut_ptr();
		// SAFETY: `dst` is writable, and only the fields each call wrote are read as their type.
		// The poison is no valid `bool`, so the rest are read as bytes.
		unsafe {
			dst.write_bytes(0xff, 1);
			assert_eq!(moq_rate_control_target(control, dst), 0);
			assert!((&raw const (*dst).enabled).read());
			assert_eq!((&raw const (*dst).bitrate_bps).read(), 6_000_000);
			assert!(!(&raw const (*dst).changed).read());

			// Holding the target writes `changed` alone.
			dst.write_bytes(0xff, 1);
			assert_eq!(moq_rate_control_update(control, dst), 0);
			assert!(!(&raw const (*dst).changed).read());
			assert_eq!((&raw const (*dst).enabled).cast::<u8>().read(), 0xff);
			assert_eq!((&raw const (*dst).bitrate_bps).read(), u64::MAX);

			dst.write_bytes(0xff, 1);
			estimate
				.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
				.unwrap();
			assert_eq!(moq_rate_control_update(control, dst), 0);
			assert!((&raw const (*dst).changed).read());
			assert!((&raw const (*dst).enabled).read());
			assert_eq!((&raw const (*dst).bitrate_bps).read(), 3_000_000);
		}
		assert_eq!(moq_rate_control_close(control), 0);
	}

	/// A caller reusing one struct across frames keeps its cached target while nothing changes.
	#[tokio::test(start_paused = true)]
	async fn rate_control_update_preserves_the_held_target() {
		let (estimate, control) = insert_control();
		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
			.unwrap();
		let mut target = moq_rate_target {
			enabled: false,
			bitrate_bps: 0,
			changed: false,
		};
		// SAFETY: `target` is an initialized, writable struct.
		assert_eq!(unsafe { moq_rate_control_update(control, &mut target) }, 0);
		assert!(target.changed && target.enabled);
		assert_eq!(target.bitrate_bps, 3_000_000);

		// SAFETY: as above.
		assert_eq!(unsafe { moq_rate_control_update(control, &mut target) }, 0);
		assert!(!target.changed);
		assert!(target.enabled);
		assert_eq!(target.bitrate_bps, 3_000_000);
		assert_eq!(moq_rate_control_close(control), 0);
	}

	#[tokio::test]
	async fn changed_cleanup_panic_still_delivers_callback() {
		let producer = moq_net::bandwidth::Producer::new();
		let consumer = Arc::new(Consumer {
			inner: std::sync::Mutex::new(Some(producer.consume())),
			changed: Default::default(),
		});
		let id = State::lock().bandwidth.consumers.insert(consumer.clone()).unwrap();
		let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
		let user_data = Box::into_raw(Box::new(sender)) as *mut std::ffi::c_void;
		assert_eq!(
			unsafe { moq_bandwidth_consumer_changed(id.into(), Some(changed), user_data) },
			0
		);
		// Poison the slot the wait clears once it completes.
		let poisoner = consumer.clone();
		std::thread::spawn(move || {
			let _pending = poisoner.changed.lock().unwrap();
			panic!("poison the pending wait");
		})
		.join()
		.unwrap_err();
		producer.set(Some(moq_net::bandwidth::Rate::from_bps(321))).unwrap();
		assert_eq!(receiver.recv().await, Some(Error::Panic.code()));
		State::lock().bandwidth.consumers.remove(id);
	}
}
