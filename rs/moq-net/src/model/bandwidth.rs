//! Rate estimation, split into a [Producer] and [Consumer] handle.
//!
//! A [Producer] is used to set the current estimated bitrate, notifying consumers.
//! A [Consumer] can read the current estimate and wait for changes.
//! A [Demand] watches whether anyone reads it, so a producer estimates only on demand.
//!
//! One estimate covers a whole connection, so senders sharing one divide it with
//! an [Allocator] rather than each targeting the whole thing. How a sender then
//! *follows* its share is shared media policy: see `moq_mux::rate`.
//!
//! The same reservations set the connection's probe target: their ceilings summed,
//! which the session hands to its transport's [`Probe`](crate::transport::Probe) so
//! the estimate can rise to fund them.
//!
//! The receive direction mirrors it: [Viewers] divides the receive estimate among the
//! broadcasts watched over one connection, and their ceilings summed are the PROBE
//! target the session asks its peer to probe up to.
//!
//! A [Limit] is the other side: a live [Cap] an embedder puts on one session's media,
//! which a gateway enforces however its protocol allows.

use std::{
	collections::BTreeMap,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Poll, Wake, Waker},
};

use crate::{BoundsExceeded, Error, Result, track};

/// A rate, in bits per second.
///
/// A newtype rather than a bare integer because everything that meets in an
/// [`Allocator`] is the same quantity measured the same way: a congestion
/// controller's estimate, a track's reservation, an encoder's ceiling. One of them
/// reading bytes per second, or kilobits, is off by a factor of eight or a thousand
/// and still typechecks, which is the kind of wrong that reaches production.
///
/// Named for what it measures rather than for the module: `Session::stats` has called
/// this quantity a rate all along (`estimated_send_rate`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rate(u64);

impl Rate {
	/// No bandwidth at all.
	pub const ZERO: Self = Self(0);

	/// A rate in bits per second, the unit every wire and codec API here uses.
	pub const fn from_bps(bps: u64) -> Self {
		Self(bps)
	}

	/// A rate in kilobits (1000 bits) per second, saturating.
	pub const fn from_kbps(kbps: u64) -> Self {
		Self(kbps.saturating_mul(1_000))
	}

	/// A rate in megabits (1000 kilobits) per second, saturating.
	pub const fn from_mbps(mbps: u64) -> Self {
		Self(mbps.saturating_mul(1_000_000))
	}

	/// This rate in bits per second, for handing to a codec or FFI that wants a plain integer.
	pub const fn as_bps(self) -> u64 {
		self.0
	}

	/// This rate scaled by `factor`, saturating at both ends.
	///
	/// For fractional arithmetic, such as halving a rate, without spreading `as`
	/// casts across the callers.
	pub fn scaled(self, factor: f64) -> Self {
		let scaled = self.0 as f64 * factor.max(0.0);
		if scaled >= u64::MAX as f64 {
			Self(u64::MAX)
		} else {
			Self(scaled as u64)
		}
	}

	/// The absolute difference between two rates.
	pub const fn abs_diff(self, other: Self) -> Self {
		Self(self.0.abs_diff(other.0))
	}
}

/// A rate cap: the sustained rate media may arrive or leave at, and the burst above it.
///
/// What it counts is up to whoever enforces it: a WebRTC ingest counts depacketized media
/// payload, leaving RTP, SRTP, and UDP overhead outside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cap {
	/// The sustained rate.
	pub rate: Rate,
	/// How far ahead of `rate` media may run, as time at `rate`. Defaults to
	/// [`Cap::DEFAULT_BURST`], as on QUIC.
	pub burst: std::time::Duration,
}

impl Cap {
	/// About one second of the cap.
	pub const DEFAULT_BURST: std::time::Duration = std::time::Duration::from_secs(1);

	/// A cap at `rate` with the default burst.
	pub const fn new(rate: Rate) -> Self {
		Self {
			rate,
			burst: Self::DEFAULT_BURST,
		}
	}

	/// This cap with a burst of `burst` at its rate.
	pub const fn with_burst(mut self, burst: std::time::Duration) -> Self {
		self.burst = burst;
		self
	}
}

impl From<Rate> for Cap {
	fn from(rate: Rate) -> Self {
		Self::new(rate)
	}
}

/// A live cap for one session, uncapped while it holds `None`.
///
/// Clones share the cap, so an embedder keeps one and hands another to the session, which
/// follows each [`set`](Self::set) at once. [`Default`] is uncapped.
pub struct Limit {
	cap: kio::Producer<Option<Cap>>,
	/// The cap [`poll_changed`](Self::poll_changed) last reported through this handle.
	last: Option<Cap>,
}

impl Limit {
	/// A handle starting at `cap`, or uncapped for `None`.
	pub fn new(cap: impl Into<Option<Cap>>) -> Self {
		let cap = cap.into();
		Self {
			cap: kio::Producer::new(cap),
			last: cap,
		}
	}

	/// Replace the cap; `None` lifts it.
	pub fn set(&self, cap: impl Into<Option<Cap>>) {
		let cap = cap.into();
		// Only a dropped producer closes the channel, and this handle is one.
		if let Ok(mut state) = self.cap.write()
			&& *state != cap
		{
			*state = cap;
		}
	}

	/// The current cap, if any, which [`poll_changed`](Self::poll_changed) then counts as seen.
	pub fn get(&mut self) -> Option<Cap> {
		self.last = *self.cap.read();
		self.last
	}

	/// The cap once it differs from the one this handle last saw: at its creation or clone,
	/// its last [`get`](Self::get), or its last report.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<Cap>> {
		let last = self.last;
		match self.cap.poll_ref(waiter, |cap| match **cap {
			cap if cap != last => Poll::Ready(cap),
			_ => Poll::Pending,
		}) {
			Poll::Ready(Ok(cap)) => {
				self.last = cap;
				Poll::Ready(cap)
			}
			// This handle holds the producer, so the channel never closes under it.
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		}
	}
}

impl Clone for Limit {
	fn clone(&self) -> Self {
		Self {
			cap: self.cap.clone(),
			last: *self.cap.read(),
		}
	}
}

impl Default for Limit {
	fn default() -> Self {
		Self::new(None)
	}
}

impl std::fmt::Debug for Limit {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Limit").field(&*self.cap.read()).finish()
	}
}

#[derive(Default)]
struct State {
	bitrate: Option<Rate>,
}

/// Produces bandwidth estimates, notifying consumers when the value changes.
#[derive(Clone)]
pub struct Producer {
	state: kio::Producer<State>,
}

impl Producer {
	/// Create a fresh producer with no current estimate.
	pub fn new() -> Self {
		Self {
			state: kio::Producer::default(),
		}
	}

	/// Set the current bandwidth estimate, or `None` while the backend has none.
	pub fn set(&self, bitrate: Option<Rate>) -> Result<()> {
		let mut state = self.state.write().map_err(|_| Error::Dropped)?;
		if state.bitrate != bitrate {
			state.bitrate = bitrate;
		}
		Ok(())
	}

	/// Create a new consumer for the bandwidth estimate.
	pub fn consume(&self) -> Consumer {
		Consumer {
			inner: Inner::Whole(self.state.consume()),
			last: None,
			probed: false,
		}
	}

	/// A handle that mints consumers without being one, so holding it is not demand.
	pub fn weak(&self) -> Weak {
		Weak(self.state.passive())
	}

	/// A watch-only handle to whether anyone reads the estimate.
	pub fn demand(&self) -> Demand {
		Demand {
			state: self.state.passive(),
			prev: None,
		}
	}

	/// Poll for consumer presence to differ from `last`, with the new value once it does.
	/// Errors once the channel closes.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_wanted_changed(&self, waiter: &kio::Waiter, last: bool) -> Poll<Result<bool>> {
		self.state.poll_wanted_changed(waiter, last).map_err(|_| Error::Dropped)
	}
}

/// A cloneable, watch-only handle to whether anyone reads a bandwidth estimate.
///
/// Holding it is not demand and keeps nothing open. Once every [`Producer`] is gone, its
/// waits end with [`Error::Dropped`]. Each clone watches on its own, so its first
/// [`poll_wanted_changed`](Self::poll_wanted_changed) reports the current value.
pub struct Demand {
	state: kio::ProducerPassive<State>,
	// The value `poll_wanted_changed` last returned, or `None` before it returned any.
	prev: Option<bool>,
}

impl Clone for Demand {
	fn clone(&self) -> Self {
		Self {
			state: self.state.clone(),
			prev: None,
		}
	}
}

impl Demand {
	/// Whether the estimate is still produced and a consumer reads it right now.
	pub fn wanted(&self) -> bool {
		!self.state.is_closed() && self.state.wanted()
	}

	/// [`wanted`](Self::wanted) once it differs from what this handle last returned:
	/// immediately on the first call, then on each change. Errors once every producer is gone.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_wanted_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		loop {
			if self.state.is_closed() {
				return Poll::Ready(Err(Error::Dropped));
			}
			let wanted = self.state.wanted();
			if self.prev != Some(wanted) {
				self.prev = Some(wanted);
				return Poll::Ready(Ok(wanted));
			}
			// Closing fails the wait, which errors above.
			let _ = std::task::ready!(self.state.poll_wanted_changed(waiter, wanted));
		}
	}
}

impl Default for Producer {
	fn default() -> Self {
		Self::new()
	}
}

/// Mints [`Consumer`]s on demand without counting as one, nor keeping the channel open.
#[derive(Clone)]
pub struct Weak(kio::ProducerPassive<State>);

impl Weak {
	/// A new consumer, which reports the closure once the producer is gone.
	pub fn consume(&self) -> Consumer {
		Consumer {
			inner: Inner::Whole(self.0.consume()),
			last: None,
			probed: false,
		}
	}
}

/// Divides one connection's bandwidth estimate among the tracks sharing it.
///
/// Every sender on a connection reads the same estimate, so N senders each
/// targeting all of it oversubscribe the uplink N times over. Register a track
/// here and it gets a [`Consumer`] reporting only its own slice, so the slices
/// sum to the estimate instead of each matching it.
///
/// Advisory, not enforced. A track that ignores its slice, or can't follow it at
/// all (PCM audio has a fixed bitrate), still sends what it sends; the transport
/// sheds the excess by dropping groups. Rate estimation isn't exact enough
/// for the difference to be worth policing.
///
/// The reservations also set the session's probe target: the sum of every live
/// reservation's ceiling, demanded or not, so a sender that stopped for lack of
/// bandwidth keeps asking the connection for its room. A session probes for its own
/// allocator, so take it from `Session::allocator` (with the `async` feature) rather
/// than building one: an allocator from [`new`](Self::new) divides an estimate but
/// probes for nothing.
///
/// A held [`Reservation`] (or a [`Consumer`] read from one) is what requests the
/// estimate, so a session samples its transport only while a sender reserves; holding
/// the allocator alone is not demand, as holding [`Viewers`] is not.
///
/// Clones share one registry, so hand a clone to each sender.
#[derive(Clone)]
pub struct Allocator {
	estimate: Source,
	registry: kio::Producer<Registry>,
}

/// What an [`Allocator`] divides, held without requesting it: each reservation mints its own
/// [`Consumer`].
#[derive(Clone)]
enum Source {
	/// A whole estimate, read only through the consumers minted from it.
	Whole(kio::ConsumerPassive<State>),
	/// A reservation's slice, or nothing. A slice's demand is its reservation's.
	Held(Consumer),
}

impl Source {
	fn consume(&self) -> Consumer {
		match self {
			Self::Whole(state) => Consumer {
				inner: Inner::Whole(state.consume()),
				last: None,
				probed: false,
			},
			Self::Held(consumer) => consumer.clone(),
		}
	}
}

impl From<Consumer> for Source {
	fn from(consumer: Consumer) -> Self {
		match &consumer.inner {
			Inner::Whole(state) => Self::Whole(state.passive()),
			Inner::Share(_) | Inner::Unavailable => Self::Held(consumer),
		}
	}
}

impl Allocator {
	/// Divide `estimate`, with no session probing for the reservations.
	///
	/// For an estimate that is not a session's, such as a test's or another
	/// reservation's slice. A session's own comes from
	/// `Session::allocator` with the `async` feature.
	pub fn new(estimate: Consumer) -> Self {
		Self {
			estimate: estimate.into(),
			registry: kio::Producer::default(),
		}
	}

	/// The same registry dividing `estimate` instead, or nothing when it is `None`.
	#[cfg(feature = "async")]
	// Sessions follow their allocator's target; a custom session has no public way to yet.
	pub(crate) fn with_estimate(&self, estimate: Option<Consumer>) -> Self {
		Self {
			estimate: estimate
				.unwrap_or(Consumer {
					inner: Inner::Unavailable,
					last: None,
					probed: false,
				})
				.into(),
			registry: self.registry.clone(),
		}
	}

	/// Probe up to `target` instead of the sum of the reservations, or `None` to follow them again.
	///
	/// The override covers these reservations only: `Some(Rate::ZERO)` stops probing for
	/// them, but a session still probes up to the PROBE target its peer sends, since it
	/// probes to the larger of the two. The override is the registry's, so it holds for
	/// every clone and across the reconnects a persistent allocator spans.
	pub fn set_target(&self, target: Option<Rate>) {
		if self.retarget(target).is_err() {
			unreachable!("an allocator's registry has no limit")
		}
	}

	/// Override the target, refusing one above the registry's limit.
	fn retarget(&self, target: Option<Rate>) -> Result<()> {
		let Ok(mut registry) = self.registry.write() else {
			unreachable!("the allocator holds its own registry producer")
		};
		registry.fits(target.map_or(0, |target| u128::from(target.as_bps())))?;
		if registry.target != target {
			registry.target = target;
		}
		Ok(())
	}

	/// Follow the probe target, for the session that probes on the reservations' behalf.
	///
	/// Holding it is what marks the reservations [`probed`](Consumer::probed), so only a
	/// session whose transport has a sender takes one.
	#[cfg(any(feature = "async", test))]
	// Sessions follow their allocator's target; a custom session has no public way to yet.
	pub(crate) fn target(&self) -> Target {
		let Ok(mut registry) = self.registry.write() else {
			unreachable!("the allocator holds its own registry producer")
		};
		registry.probes += 1;
		drop(registry);
		Target {
			registry: Some(self.registry.consume()),
			probing: self.registry.downgrade(),
			last: None,
		}
	}

	/// An allocator with nothing to divide, so every reservation reports `None`.
	///
	/// `None` already means "no opinion, hold your rate" to a sender, so this is what
	/// a transport with no congestion estimate, a local file, or a test harness wants,
	/// and it saves every config struct on the way down from being an `Option`. It is
	/// also [`Default`], so a config that never sets one encodes at its configured rate.
	pub fn unlimited() -> Self {
		Self {
			estimate: Source::Held(Consumer {
				inner: Inner::Unavailable,
				last: None,
				probed: false,
			}),
			registry: kio::Producer::default(),
		}
	}

	/// Reserve up to `max` for `track`, returning the reservation.
	///
	/// `max` is a ceiling, not a measurement: reserve the most the track can ever
	/// send, not what it happens to be sending. A VBR encoder sitting on a black
	/// screen at 1 Mbps can jump to 6 Mbps between one frame and the next, and a
	/// reservation that had followed it down would have already handed that room
	/// to somebody else.
	///
	/// Priority comes from the track ([`track::Info::priority`], higher served
	/// first). A tier is filled to its reservations before the next one sees a
	/// bit; within a tier the split is max-min fair, so a share asking for less
	/// than an even cut takes all of it and leaves the difference to the others.
	///
	/// That is the *publisher's* priority, which the send order only falls back on:
	/// it ranks by each subscription's own priority first, so a subscriber asking for
	/// video ahead of audio is served that way whatever this decides, and this one
	/// breaks the ties (or alone orders a broadcast's tracks on a session scheduled
	/// per broadcast). The publisher's is still the right one to divide by, since
	/// allocation is a decision about what to *produce*, and there is no single
	/// subscriber priority to read when several are watching one track.
	///
	/// That last part carries a publisher that leaves `priority` at its default:
	/// one tier of audio and video still serves audio's small reservation in full
	/// before video takes the remainder.
	///
	/// The reservation lasts as long as the returned [`Reservation`]: hold it for as
	/// long as the sender is publishing, change the ceiling with
	/// [`update`](Reservation::update), and drop it to hand the room back. It is
	/// released when the track closes either way, since a [`track::Demand`] is a weak
	/// handle and reserving never keeps a track alive.
	///
	/// Read the current slice through [`Reservation::consume`], which reports `None`
	/// while the connection has no estimate, telling a sender to hold its current rate
	/// rather than encode at zero. While nothing is subscribed to the track it reports
	/// the slice the track would get back, without claiming it from the others.
	pub fn reserve(&self, track: &track::Demand, max: Rate) -> Reservation {
		// Read the track before taking the registry lock, so the two are never held
		// at once and there's no order to get wrong.
		let claimed = self.claim(self.estimate.consume(), Some(track.clone()), track.priority(), max);
		let Ok(reservation) = claimed else {
			unreachable!("an allocator's registry has no limit")
		};
		reservation
	}

	/// Claim up to `max` of `estimate`, active whenever `demand` is, or always without one.
	///
	/// Errors without claiming when the ceilings would sum above the registry's limit.
	fn claim(&self, estimate: Consumer, demand: Option<track::Demand>, priority: i8, max: Rate) -> Result<Reservation> {
		let (id, grants) = {
			// Nothing ever closes this channel: the allocator holds the only producer
			// and never aborts it, so it's open for as long as `self` is.
			let Ok(mut registry) = self.registry.write() else {
				unreachable!("the allocator holds its own registry producer")
			};
			// Closed tracks can't be demanded again; drop them rather than walking
			// them on every poll for the rest of the connection.
			let closed: Vec<u64> = registry
				.entries
				.iter()
				.filter(|(_, entry)| entry.demand.as_ref().is_some_and(track::Demand::is_closed))
				.map(|(id, _)| *id)
				.collect();
			for id in closed {
				registry.remove(id);
			}
			registry.fits(registry.reserved + u128::from(max.as_bps()))?;

			let id = registry.next_id;
			registry.next_id += 1;
			registry.generation += 1;
			registry.reserved += u128::from(max.as_bps());
			registry.entries.insert(id, Entry { demand, priority, max });
			(id, registry.grants.clone())
		};

		Ok(Reservation {
			share: Share {
				estimate,
				registry: self.registry.consume(),
				grants,
				id,
			},
			registry: self.registry.downgrade(),
		})
	}
}

/// One track's standing claim on an [`Allocator`], held for as long as the sender
/// that took it is publishing.
///
/// Separate from the [`Consumer`] that reads the slice, because the two have opposite
/// lifetimes: read handles are cloned around and dropped freely, while the claim itself
/// has to outlive every one of them or the sender silently stops claiming anything.
#[must_use = "a dropped Reservation is released, so the sender claims nothing and its siblings take the room"]
pub struct Reservation {
	share: Share,
	/// Weak so a reservation can't keep the registry alive: one outliving every
	/// [`Allocator`] reports the estimate as gone rather than holding the channel open.
	registry: kio::Weak<Registry>,
}

impl Reservation {
	/// This reservation's slice right now.
	///
	/// Stateless, unlike [`Consumer::poll_changed`], which carries a cursor over what it last
	/// reported and so needs a handle of its own.
	pub fn rate(&self) -> Option<Rate> {
		self.share.grant()
	}

	/// A handle reading this reservation's current slice of the estimate.
	///
	/// Cloneable and independent of the reservation: once the reservation is dropped
	/// these report `None`, the same "hold your rate" a missing estimate reports.
	pub fn consume(&self) -> Consumer {
		Consumer {
			inner: Inner::Share(Box::new(self.share.clone())),
			last: None,
			probed: false,
		}
	}

	/// Change the ceiling, keeping the same claim.
	///
	/// For a sender whose ceiling genuinely moved: an encoder reopening at a resolution
	/// it negotiated with the device, not an encoder observing its own output. A
	/// reservation that followed the rate a VBR source happens to be sending would hand
	/// the room away every time the picture went still, and not have it back when the
	/// picture moved again.
	///
	/// Does nothing once every [`Allocator`] is gone, since there is then nothing left
	/// dividing anything; a reader learns that from its [`consumer`](Self::consume).
	pub fn update(&self, max: Rate) {
		if self.resize(max).is_err() {
			unreachable!("an allocator's registry has no limit")
		}
	}

	/// Change the ceiling, refusing one that would sum above the registry's limit.
	fn resize(&self, max: Rate) -> Result<()> {
		let Some(registry) = self.registry.upgrade() else {
			return Ok(());
		};
		let Ok(mut registry) = registry.write() else {
			return Ok(());
		};
		let registry = &mut *registry;
		if let Some(entry) = registry.entries.get_mut(&self.share.id) {
			let reserved = registry.reserved - u128::from(entry.max.as_bps()) + u128::from(max.as_bps());
			within(registry.limit, reserved)?;
			registry.reserved = reserved;
			registry.generation += 1;
			entry.max = max;
		}
		Ok(())
	}
}

impl Drop for Reservation {
	fn drop(&mut self) {
		let Some(registry) = self.registry.upgrade() else {
			return;
		};
		let Ok(mut registry) = registry.write() else {
			return;
		};
		registry.remove(self.share.id);
	}
}

/// An allocator with nothing to divide, so a config that never sets one leaves its
/// senders at their configured rates. See [`Allocator::unlimited`].
impl Default for Allocator {
	fn default() -> Self {
		Self::unlimited()
	}
}

// Hand-written so the config structs that carry an allocator can still derive
// `Debug`. The registry is the only part worth printing.
impl std::fmt::Debug for Allocator {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Allocator")
			.field("registered", &self.registry.read().entries.len())
			.finish()
	}
}

/// Divides one connection's receive estimate among the broadcasts watched over it.
///
/// The receive-side mirror of [`Allocator`]. Every player on a connection reads the
/// same receive estimate, so N players each selecting against all of it oversubscribe
/// the downlink N times over. [`watch`](Self::watch) a broadcast here and its
/// [`Viewer`] reports only its own slice, split max-min fair by each viewer's ceiling,
/// so the slices sum to the estimate instead of each matching it. Viewers carry no
/// priority: a viewer asking for less than an even cut takes all it asked for and
/// leaves the rest to the others.
///
/// The viewers' ceilings summed are also the PROBE target the session sends its
/// peer, which probes the connection up to it when it advertised `Increase`, so the
/// estimate can rise to fund a larger rendition. The target never leaves this hop:
/// a relay probes its own downlink for its viewers, and never forwards them upstream.
///
/// The ceilings may sum to at most [`MAX_TARGET`](Self::MAX_TARGET), which every PROBE
/// encoding carries: a viewer or override that would pass it is refused with
/// [`Error::BoundsExceeded`].
///
/// Holding a [`Viewer`] (or a [`Consumer`] read from one) requests PROBE, like
/// holding `Session::recv_bandwidth`. Take it from `Session::viewers` (with the
/// `async` feature) rather than building one, since only a session sends the target.
/// Clones share one registry.
#[derive(Clone)]
pub struct Viewers {
	/// The registry, whose own estimate is unused: each viewer reads one minted from
	/// `estimate`, so holding the registry is not demand.
	registry: Allocator,
	/// Mints the receive estimate each viewer reads, or `None` when there is none.
	estimate: Option<Weak>,
}

impl Viewers {
	/// The largest PROBE target: the most the viewers' ceilings, summed, or an override may be.
	///
	/// `2^53 - 1` bits per second, the largest integer a JavaScript peer decodes exactly,
	/// and well inside the wire's varint.
	pub const MAX_TARGET: Rate = Rate::from_bps((1 << 53) - 1);

	/// Divide the receive estimate `estimate` mints, with no session sending the target.
	///
	/// For an estimate that outlives a session, such as one a reconnect loop feeds
	/// from each session it dials. Hand the same registry to `Client::with_viewers`
	/// (with the `async` feature) so every session it dials sends the target.
	pub fn new(estimate: Weak) -> Self {
		Self {
			estimate: Some(estimate),
			..Self::default()
		}
	}

	/// The same registry dividing the estimate `estimate` mints instead, or nothing when it is `None`.
	#[cfg(feature = "async")]
	pub(crate) fn with_estimate(&self, estimate: Option<Weak>) -> Self {
		Self {
			registry: self.registry.clone(),
			estimate,
		}
	}

	/// Watch a broadcast receiving at most `max`, returning its viewer.
	///
	/// `max` is a ceiling: what the largest rendition the player would switch to
	/// needs, not what it happens to be receiving. The claim lasts as long as the
	/// returned [`Viewer`]: change the ceiling with [`update`](Viewer::update), and drop
	/// it once the broadcast stops being watched.
	///
	/// # Errors
	///
	/// [`Error::BoundsExceeded`], watching nothing, when the ceilings would sum above
	/// [`MAX_TARGET`](Self::MAX_TARGET).
	pub fn watch(&self, max: Rate) -> Result<Viewer> {
		let estimate = match &self.estimate {
			Some(estimate) => estimate.consume(),
			None => Consumer {
				inner: Inner::Unavailable,
				last: None,
				probed: false,
			},
		};
		Ok(Viewer(self.registry.claim(estimate, None, 0, max)?))
	}

	/// Send `target` as the PROBE target instead of the viewers' sum, or `None` to follow them again.
	///
	/// `Some(Rate::ZERO)` sends no target, so the peer stops probing for these viewers. The
	/// override is the registry's, so it holds for every clone and across the reconnects a
	/// persistent registry spans.
	///
	/// # Errors
	///
	/// [`Error::BoundsExceeded`], keeping the previous override, for a target above
	/// [`MAX_TARGET`](Self::MAX_TARGET).
	pub fn set_target(&self, target: Option<Rate>) -> Result<()> {
		self.registry.retarget(target)
	}

	/// Follow the PROBE target, for the session that sends it to a peer that probes up to it.
	///
	/// Holding it is what marks the viewers [`probed`](Consumer::probed).
	#[cfg(any(feature = "async", test))]
	pub(crate) fn target(&self) -> Target {
		self.registry.target()
	}
}

/// No receive estimate to divide, with the PROBE target's limit.
impl Default for Viewers {
	fn default() -> Self {
		let registry = Allocator::unlimited();
		if let Ok(mut state) = registry.registry.write() {
			state.limit = Some(Self::MAX_TARGET);
		}
		Self {
			registry,
			estimate: None,
		}
	}
}

// Hand-written so the config structs that carry a registry can still derive `Debug`.
impl std::fmt::Debug for Viewers {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Viewers")
			.field("watched", &self.registry.registry.read().entries.len())
			.finish()
	}
}

/// One watched broadcast's standing claim on [`Viewers`], held for as long as it is watched.
///
/// Holding it requests PROBE. Dropping it releases the claim and lowers the PROBE target.
#[must_use = "a dropped Viewer is released, so the broadcast claims nothing and the PROBE target drops"]
pub struct Viewer(Reservation);

impl Viewer {
	/// This viewer's slice of the receive estimate right now.
	///
	/// `None` while the connection has no receive estimate, telling a player to hold its
	/// current selection.
	pub fn rate(&self) -> Option<Rate> {
		self.0.rate()
	}

	/// A handle reading this viewer's current slice of the receive estimate.
	///
	/// Cloneable and independent of the viewer: once the viewer is dropped these report
	/// `None`. [`Consumer::probed`] reports whether the peer is asked to probe for it.
	pub fn consume(&self) -> Consumer {
		self.0.consume()
	}

	/// Change the ceiling, keeping the same claim, as when a catalog enables or disables a rendition.
	///
	/// # Errors
	///
	/// [`Error::BoundsExceeded`], keeping the previous ceiling, when the ceilings would
	/// sum above [`Viewers::MAX_TARGET`].
	pub fn update(&self, max: Rate) -> Result<()> {
		self.0.resize(max)
	}
}

/// Every track registered with one [`Allocator`].
#[derive(Default)]
struct Registry {
	/// Keyed by registration order, which a [`Plan`] keeps as its tie-break.
	entries: BTreeMap<u64, Entry>,
	next_id: u64,
	/// The entries' ceilings summed, kept as they change so following the target
	/// never walks the table. Wide enough that no number of `u64` ceilings overflows.
	reserved: u128,
	/// The application's override of `reserved` as the probe target.
	target: Option<Rate>,
	/// The most `reserved` and `target` may each be, or `None` for no limit.
	limit: Option<Rate>,
	/// How many sessions probe for these reservations, each through its [`Target`].
	probes: usize,
	/// Bumped whenever an entry is added, moved or removed, so a [`Plan`] knows the
	/// entries it divided are still the registry's.
	generation: u64,
	/// The division every share of this registry reads.
	grants: Arc<Grants>,
}

impl Registry {
	fn remove(&mut self, id: u64) {
		if let Some(entry) = self.entries.remove(&id) {
			self.reserved -= u128::from(entry.max.as_bps());
			self.generation += 1;
		}
	}

	/// Refuse `total` when it is above the registry's limit.
	fn fits(&self, total: u128) -> Result<()> {
		within(self.limit, total)
	}

	/// What the session probes up to.
	fn target(&self) -> Rate {
		self.target
			.unwrap_or_else(|| Rate::from_bps(u64::try_from(self.reserved).unwrap_or(u64::MAX)))
	}
}

/// Refuse `total` when it is above `limit`.
fn within(limit: Option<Rate>, total: u128) -> Result<()> {
	match limit {
		Some(limit) if total > u128::from(limit.as_bps()) => Err(Error::BoundsExceeded(BoundsExceeded)),
		_ => Ok(()),
	}
}

/// One registered track's standing reservation.
struct Entry {
	/// The track whose demand gates the claim, or `None` for a claim that is always active.
	demand: Option<track::Demand>,
	priority: i8,
	max: Rate,
}

/// An [`Allocator`]'s probe target, followed by the session that probes for it.
#[cfg(any(feature = "async", test))]
// Sessions follow their allocator's target; a custom session has no public way to yet.
pub(crate) struct Target {
	/// `None` once every allocator is gone.
	registry: Option<kio::Consumer<Registry>>,
	/// Weak, so a session never keeps the registry alive, only counts itself while it does.
	probing: kio::Weak<Registry>,
	last: Option<Rate>,
}

#[cfg(any(feature = "async", test))]
impl Drop for Target {
	fn drop(&mut self) {
		let Some(registry) = self.probing.upgrade() else {
			return;
		};
		let Ok(mut registry) = registry.write() else {
			return;
		};
		registry.probes -= 1;
	}
}

#[cfg(any(feature = "async", test))]
impl Target {
	/// The target once it differs from the last one returned, arming `waiter` otherwise.
	///
	/// Zero once every allocator is gone, since nothing is left reserving.
	// Sessions follow their allocator's target; a custom session has no public way to yet.
	pub(crate) fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Rate> {
		let Some(registry) = &self.registry else {
			return Poll::Pending;
		};
		let last = self.last;
		let polled = registry
			.poll(waiter, |registry| match registry.target() {
				target if Some(target) == last => Poll::Pending,
				target => Poll::Ready(target),
			})
			.map(|res| res.ok());
		let target = match polled {
			Poll::Ready(Some(target)) => target,
			Poll::Ready(None) => {
				self.registry = None;
				Rate::ZERO
			}
			Poll::Pending => return Poll::Pending,
		};
		if Some(target) == last {
			return Poll::Pending;
		}
		self.last = Some(target);
		Poll::Ready(target)
	}
}

/// A share's view of the estimate it divides.
#[derive(Clone)]
struct Share {
	/// What's being divided, which may itself be a share.
	estimate: Consumer,
	registry: kio::Consumer<Registry>,
	/// The registry's division, shared with every other share of it.
	grants: Arc<Grants>,
	id: u64,
}

impl Share {
	/// This share's slice right now.
	fn grant(&self) -> Option<Rate> {
		let estimate = self.estimate.peek()?;
		self.grants.grant(&self.registry, estimate, self.id)
	}

	/// Whether a session probes for this share's registry, toward a target above zero.
	/// A zero target stops probing for these claims, though the session may still probe
	/// for its peer's target.
	fn probed(&self) -> bool {
		let registry = self.registry.read();
		registry.probes > 0 && registry.target() > Rate::ZERO
	}

	/// This share's slice and whether a session probes for it, arming `waiter` for
	/// everything that could move either: the estimate, the registry, and each
	/// track's demand.
	fn poll_grant(&mut self, waiter: &kio::Waiter) -> Poll<Result<(Option<Rate>, bool)>> {
		// Drain the estimate rather than polling it once. A poll that returns Ready
		// registers no waker, and this share may still conclude its own slice didn't
		// move (its reservation caps it, so most estimate changes don't reach it) and
		// park. Without the drain that park would never be woken by the next move.
		// The value itself is read below, since an unchanged estimate still needs
		// re-dividing when the tracks sharing it change.
		loop {
			match self.estimate.poll_changed(waiter) {
				// Moved: go round again, which either finds it settled and arms the
				// waker, or finds it moved again and makes progress toward the latest.
				Poll::Ready(Ok(_)) => continue,
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending => break,
			}
		}

		// Wake on any registration change. The closure never completes, so the only
		// ready outcome is the registry being gone, i.e. every allocator dropped.
		if let Poll::Ready(Err(_)) = self.registry.poll(waiter, |_| Poll::<()>::Pending) {
			return Poll::Ready(Err(Error::Dropped));
		}

		// Wake on any track's demand moving. The division watches the tracks once on
		// behalf of every share, so this is one registration rather than one per track.
		// It comes before the read below, so a move after it either shows in the read
		// or wakes this waiter.
		self.grants.watch.park(waiter);

		let grant = self
			.estimate
			.peek()
			.and_then(|estimate| self.grants.grant(&self.registry, estimate, self.id));
		Poll::Ready(Ok((grant, self.probed())))
	}
}

/// One demanded track's claim, snapshotted out of the [`Registry`] so no lock is
/// held while the tracks themselves are read.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Want {
	id: u64,
	priority: i8,
	max: Rate,
}

impl Want {
	/// Where this claim is served: higher priority first, then ascending by reservation,
	/// so each share takes an even cut of what's left, or all it asked for if that's
	/// less, which frees the difference for the rest. Registration order breaks ties.
	fn order(&self) -> (std::cmp::Reverse<i8>, Rate, u64) {
		(std::cmp::Reverse(self.priority), self.max, self.id)
	}
}

/// A registry's division of its estimate, computed once per change to the estimate, the
/// entries or a track's demand, and read by every share instead of each re-dividing
/// the whole table.
///
/// One plan is cached, for the last estimate read. That assumes every share of a
/// registry divides the same value, as they do in practice: a reconnecting connection's
/// persistent estimate is forwarded from its current session's. Shares reading
/// different values still get the right slices, but each alternation divides the
/// cached entries again (without reading the tracks).
#[derive(Default)]
struct Grants {
	/// The latest division, or `None` before the first read.
	plan: kio::Lock<Option<Plan>>,
	/// Watches every track's demand on the plan's behalf.
	watch: Arc<Watch>,
}

impl Grants {
	/// `id`'s slice of `estimate`, dividing it again only when something it depends on moved.
	fn grant(&self, registry: &kio::Consumer<Registry>, estimate: Rate, id: u64) -> Option<Rate> {
		let mut plan = self.plan.lock();
		// Read before the tracks are, so a move while they are read invalidates this plan.
		let epoch = self.watch.epoch.load(Ordering::SeqCst);
		let generation = registry.read().generation;
		match plan.as_mut() {
			Some(current) if current.generation == generation && current.epoch == epoch => {
				if current.estimate != estimate {
					current.divide(estimate);
				}
			}
			_ => *plan = Some(Plan::new(registry, &self.watch, estimate, epoch)),
		}
		plan.as_ref().and_then(|plan| plan.grant(id))
	}
}

/// Turns any watched track's demand moving into one wake for every share parked on it.
#[derive(Default)]
struct Watch {
	/// Bumped on every wake, so a plan made before it knows it is stale.
	epoch: AtomicU64,
	/// Shares parked on a demand moving.
	parked: kio::Lock<kio::WaiterList>,
}

impl Watch {
	/// Wake `waiter` on the next demand move.
	fn park(&self, waiter: &kio::Waiter) {
		waiter.register(&mut self.parked.lock());
	}
}

impl Wake for Watch {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.epoch.fetch_add(1, Ordering::SeqCst);
		let mut parked = self.parked.lock().take();
		parked.wake();
	}
}

/// One entry as a [`Plan`] found it.
#[derive(Copy, Clone)]
struct Planned {
	want: Want,
	state: track::DemandState,
	/// Its slice, for an active entry; the others are worked out when read.
	grant: u64,
}

/// One demanded entry in the order it is served.
#[derive(Copy, Clone)]
struct Served {
	/// The index in `Plan::entries`, fixed for this plan's lifetime.
	entry: usize,
	want: Want,
	/// What was left of the estimate before this entry was served.
	budget: u64,
}

/// One division of an estimate among a registry's entries.
///
/// Strict priority: a tier is filled to its reservations before the next tier sees a
/// bit. Within a tier the split is max-min fair, so a share asking for less than an
/// even split takes all of it and leaves the rest to the others.
///
/// Surplus above the total reserved is left unclaimed rather than spread around. A
/// reservation is what a sender can use, so handing it more is not a reason to send
/// more than it was configured for.
struct Plan {
	estimate: Rate,
	/// The [`Registry::generation`] the entries were read at.
	generation: u64,
	/// The [`Watch::epoch`] before the tracks were read.
	epoch: u64,
	/// Every entry, by registration.
	entries: Vec<Planned>,
	/// The active entries, in the order they are served.
	order: Vec<Served>,
	/// What is left once every active entry is served.
	leftover: u64,
	/// Holds the registration on every track's demand, which ends when it is replaced.
	_waiter: kio::Waiter,
}

impl Plan {
	/// Read every entry and its track's demand, watching each for the next move, and
	/// divide `estimate` among them.
	fn new(registry: &kio::Consumer<Registry>, watch: &Arc<Watch>, estimate: Rate, epoch: u64) -> Self {
		// Snapshot the registry so the tracks can be read without holding its lock.
		let (generation, claims): (u64, Vec<(Want, Option<track::Demand>)>) = {
			let registry = registry.read();
			let claims = registry
				.entries
				.iter()
				.map(|(id, entry)| {
					let want = Want {
						id: *id,
						priority: entry.priority,
						max: entry.max,
					};
					(want, entry.demand.clone())
				})
				.collect();
			(registry.generation, claims)
		};

		let waiter = kio::Waiter::new(Waker::from(watch.clone()));
		let entries = claims
			.into_iter()
			.map(|(want, demand)| Planned {
				want,
				state: demand.map_or(track::DemandState::Active, |demand| demand.poll_state(&waiter)),
				grant: 0,
			})
			.collect();

		Self::divided(estimate, generation, epoch, entries, waiter)
	}

	/// Divide `estimate` among `entries`, which are in registration order.
	fn divided(estimate: Rate, generation: u64, epoch: u64, entries: Vec<Planned>, waiter: kio::Waiter) -> Self {
		let mut order: Vec<_> = entries
			.iter()
			.enumerate()
			.filter(|(_, entry)| entry.state == track::DemandState::Active)
			.map(|(index, entry)| Served {
				entry: index,
				want: entry.want,
				budget: 0,
			})
			.collect();
		// Only a new plan changes this total order; estimate updates just walk it.
		order.sort_unstable_by_key(|served| served.want.order());
		let mut plan = Self {
			estimate,
			generation,
			epoch,
			entries,
			order,
			leftover: 0,
			_waiter: waiter,
		};
		plan.divide(estimate);
		plan
	}

	/// Divide `estimate` among the entries already read, in their cached serving order.
	fn divide(&mut self, estimate: Rate) {
		self.estimate = estimate;

		// Plain bits per second inside: this is where the division actually happens, and
		// wrapping every intermediate would need arithmetic on `Rate` that no caller wants.
		let mut budget = estimate.as_bps();
		let mut start = 0;
		while start < self.order.len() {
			let priority = self.order[start].want.priority;
			let end = start + self.order[start..].partition_point(|served| served.want.priority == priority);
			for index in start..end {
				let served = &mut self.order[index];
				served.budget = budget;
				let grant = served.want.max.as_bps().min(budget / (end - index) as u64);
				budget -= grant;

				self.entries[served.entry].grant = grant;
			}
			start = end;
		}
		self.leftover = budget;
	}

	/// The slice for `id`.
	///
	/// An idle entry claims nothing from the others but still reads the slice it would
	/// get back: a rendition stopped for lack of bandwidth, whose viewers then left,
	/// needs that to know when to resume.
	///
	/// `None` when `id` isn't registered or its track closed, which is how a released
	/// or closed reservation reports "hold your rate" instead of a grant of zero.
	fn grant(&self, id: u64) -> Option<Rate> {
		let at = self.entries.binary_search_by_key(&id, |entry| entry.want.id).ok()?;
		let entry = &self.entries[at];
		match entry.state {
			track::DemandState::Active => Some(Rate::from_bps(entry.grant)),
			track::DemandState::Idle => Some(Rate::from_bps(self.rejoin(entry.want))),
			track::DemandState::Closed => None,
		}
	}

	/// What an idle `want` would get were it demanded again.
	///
	/// Tiers above its own are served first either way, so only its own tier is walked
	/// again, with one more entry sharing it, as far as where it would be served.
	fn rejoin(&self, want: Want) -> u64 {
		let start = self
			.order
			.partition_point(|served| served.want.priority > want.priority);
		let end = self
			.order
			.partition_point(|served| served.want.priority >= want.priority);
		let at = self.order.partition_point(|served| served.want.order() < want.order());
		let mut budget = self.order.get(start).map_or(self.leftover, |served| served.budget);
		let mut remaining = (end - start + 1) as u64;
		for served in &self.order[start..at] {
			budget -= served.want.max.as_bps().min(budget / remaining);
			remaining -= 1;
		}
		want.max.as_bps().min(budget / remaining)
	}
}

/// Consumes bandwidth estimates, allowing reads and async change notifications.
#[derive(Clone)]
pub struct Consumer {
	inner: Inner,
	last: Option<Rate>,
	/// The [`probed`](Self::probed) state [`poll_changed`](Self::poll_changed) last reported.
	probed: bool,
}

/// What a [`Consumer`] is reading: the whole estimate, or one track's slice of it.
#[derive(Clone)]
enum Inner {
	Whole(kio::Consumer<State>),
	Share(Box<Share>),
	/// [`Allocator::unlimited`]'s: no estimate, and never will be.
	Unavailable,
}

impl Consumer {
	/// Get the current bandwidth estimate synchronously.
	pub fn peek(&self) -> Option<Rate> {
		match &self.inner {
			Inner::Whole(state) => state.read().bitrate,
			Inner::Share(share) => share.grant(),
			Inner::Unavailable => None,
		}
	}

	/// Whether a session probes the connection for this slice's reservation, so the
	/// estimate can rise to fund it even while its sender is stopped.
	///
	/// Only a session whose transport has a sender probes, and none does for it while
	/// [`Allocator::set_target`] overrides the target to zero. For a [`Viewer`]'s slice,
	/// whether the session asks a peer that advertised `Increase` to probe for it, which
	/// [`Viewers::set_target`] can turn off the same way. Without one the estimate
	/// stops learning once the connection is app-limited, so a sender that stops for
	/// lack of bandwidth could never see enough to resume. Always `false` for a whole
	/// estimate, which no reservation backs. [`poll_changed`](Self::poll_changed)
	/// reports a change to this too.
	pub fn probed(&self) -> bool {
		match &self.inner {
			Inner::Share(share) => share.probed(),
			Inner::Whole(_) | Inner::Unavailable => false,
		}
	}

	/// The bandwidth estimate once it changes, or `None` when it has become unavailable.
	///
	/// `Ok(None)` means the estimate is unavailable *for now*: the backend
	/// stopped reporting one, or the handle spans reconnects and is between
	/// sessions. `Err` means the producer is gone and no further change will ever
	/// arrive. They're distinct because a caller holds its current rate for the
	/// first and stops watching for the second.
	///
	/// A slice is also reported, unchanged, when [`probed`](Self::probed) flips.
	///
	/// A backend with no bandwidth estimation at all yields no [Consumer] in the
	/// first place, so that case never reaches here.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Rate>>> {
		let last = self.last;

		let bitrate = match &mut self.inner {
			Inner::Whole(state) => match state.poll(waiter, |state| {
				if state.bitrate != last {
					Poll::Ready(state.bitrate)
				} else {
					Poll::Pending
				}
			}) {
				Poll::Ready(Ok(bitrate)) => bitrate,
				// Closed, and the value hasn't moved since the last read: report it as
				// terminal. Collapsing this into `Ok(None)` would be indistinguishable
				// from a live-but-unavailable estimate, and since a closed channel is
				// always immediately ready, a `select!` over it would spin forever.
				Poll::Ready(Err(_)) => return Poll::Ready(Err(Error::Dropped)),
				Poll::Pending => return Poll::Pending,
			},
			// A share recomputes its slice on every wakeup, so it filters the
			// unchanged case here rather than inside the poll. Every waker that could
			// move the slice was armed by `poll_grant` either way.
			// Nothing to report and nothing that could ever change it, so park without
			// arming anything rather than reporting a `None` the caller would re-read forever.
			Inner::Unavailable => return Poll::Pending,
			Inner::Share(share) => match share.poll_grant(waiter) {
				Poll::Ready(Ok((grant, probed))) if grant == last && probed == self.probed => return Poll::Pending,
				Poll::Ready(Ok((grant, probed))) => {
					self.probed = probed;
					grant
				}
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Pending => return Poll::Pending,
			},
		};

		self.last = bitrate;
		Poll::Ready(Ok(bitrate))
	}
}

#[cfg(test)]
mod tests;
