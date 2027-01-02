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
//! The session asks its transport's [`Probe`](crate::transport::Probe) for enough
//! bandwidth to fund all reservations plus room for overhead and bursts.
//!
//! The receive direction mirrors it: [Viewers] divides the receive estimate among the
//! broadcasts watched over one connection, and their ceilings summed are the PROBE
//! target the session asks its peer to probe up to.
//!
//! A [Limit] is the other side: a live [Cap] an embedder puts on one session's media,
//! which a gateway enforces however its protocol allows.

use std::{
	collections::{BTreeMap, BTreeSet},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Poll, Wake, Waker},
};

use crate::{BoundsExceeded, Error, Result, track};

#[doc(inline)]
pub use kixel_net::{
	Rate,
	bandwidth::{Cap, Limit},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct State {
	/// Highest raw rate, used when probing is off.
	bitrate: Option<Rate>,
	probe: Probe,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Probe {
	/// A transport estimate that can reserve headroom.
	#[default]
	Available,
	/// A session with no probe sender.
	Unavailable,
	/// An unprobed session wins only while the faster transport reserves headroom.
	Alternative(Rate),
	/// A reservation has already accounted for headroom at its source.
	Grant(bool),
}

impl State {
	fn budget(self, registry: &Registry) -> (Rate, bool) {
		let rate = self.bitrate.unwrap_or(Rate::ZERO);
		if !registry.probed() {
			return (rate, false);
		}
		match self.probe {
			Probe::Grant(probed) => (rate, probed),
			Probe::Unavailable => (rate, false),
			Probe::Alternative(budget) => (budget, false),
			Probe::Available if registry.direction == Direction::Send => (with_headroom(rate), true),
			Probe::Available => (rate, true),
		}
	}
}

fn with_headroom(rate: Rate) -> Rate {
	Rate::from_bps(rate.as_bps() - rate.as_bps().div_ceil(5))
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

	/// Keep the transport's capability with its estimate across adoption.
	pub(crate) fn for_session(probes: bool) -> Self {
		Self {
			state: kio::Producer::new(State {
				bitrate: None,
				probe: if probes { Probe::Available } else { Probe::Unavailable },
			}),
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
	#[kio::wrapper]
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
/// fit within the estimate. While the session supplying the estimate probes, the
/// allocator divides 80% of the estimate, leaving room for overhead and bursts.
/// Without probing it divides the full estimate, since sending less could keep
/// an application-limited estimate from ever rising.
///
/// Advisory, not enforced. A track that ignores its slice, or can't follow it at
/// all (PCM audio has a fixed bitrate), still sends what it sends; the transport
/// sheds the excess by dropping groups. Rate estimation isn't exact enough
/// for the difference to be worth policing.
///
/// The default probe target is the sum of all live ceilings divided by 0.8,
/// rounded up so every track can reach its ceiling. Idle tracks count too, so a
/// stopped sender can recover. A session probes for its own
/// allocator, so take it from [`Session::allocator`](crate::Session::allocator) rather
/// than building one: an allocator from [`new`](Self::new) divides an estimate but
/// probes for nothing.
///
/// A held [`Reservation`] (or a [`Consumer`] read from one) is what requests the
/// estimate, so a session samples its transport only while a sender reserves; holding
/// the allocator alone is not demand, as holding [`Viewers`] is not.
///
/// A track published over several connections at once follows them all through
/// [`lowest`](Self::lowest). A listener's encoders follow the best of the sessions reading
/// them through an [`unlimited`](Self::unlimited) one its sessions share.
///
/// Clones share one registry, so hand a clone to each sender.
#[derive(Clone)]
pub struct Allocator(Kind);

/// What an [`Allocator`] divides.
#[derive(Clone)]
enum Kind {
	/// One connection's estimate.
	One(Divider),
	/// Several connections' estimates, each reservation following the lowest of its slices.
	Lowest(Arc<[Divider]>),
}

/// One connection's registry and the estimate it divides.
#[derive(Clone)]
struct Divider {
	estimate: Source,
	registry: kio::Producer<Registry>,
	/// The one session this handle is for, when the allocator tells its sessions apart: see
	/// [`Allocator::adopt`].
	session: Option<(Side, track::Audience)>,
}

/// Which end opened a session. The greater side sets the rate of an allocator both share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Side {
	/// The peer dialed: one viewer.
	Accepted,
	/// This end dialed: a relay, with an audience of its own.
	Dialed,
}

/// What a [`Divider`] divides, held without requesting it: each reservation mints its own
/// [`Consumer`].
#[derive(Clone)]
enum Source {
	/// A whole estimate, read only through the consumers minted from it.
	Whole(kio::ConsumerPassive<State>),
	/// A reservation's slice, or nothing. A slice's demand is its reservation's.
	Held(Consumer),
	/// The highest estimate among the sessions that adopted the allocator.
	Adopted(Arc<Adopters>),
}

/// The sessions feeding one allocator their estimates, of which it divides the highest from the
/// greatest [`Side`] that has a session counting.
#[derive(Default)]
struct Adopters {
	estimate: Producer,
	rates: kio::Lock<Rates>,
}

type SessionRate = (Side, Option<Rate>, track::Audience);

/// Keep the leader of each class so a zero target can switch to the raw
/// maximum immediately, without scanning sessions or waiting for a new sample.
#[derive(Default)]
struct Rates {
	probing: BTreeSet<SessionRate>,
	unprobed: BTreeSet<SessionRate>,
}

impl Rates {
	fn sessions(&mut self, state: State) -> &mut BTreeSet<SessionRate> {
		if state.probe == Probe::Unavailable {
			&mut self.unprobed
		} else {
			&mut self.probing
		}
	}

	fn best(&self) -> State {
		let probing = self.probing.last().map(|&(side, rate, _)| (side, rate));
		let unprobed = self.unprobed.last().map(|&(side, rate, _)| (side, rate));
		// A dialed session without an estimate still outranks accepted ones.
		if let Some((_, bitrate)) = unprobed
			&& unprobed >= probing
		{
			return State {
				bitrate,
				probe: Probe::Unavailable,
			};
		}
		let Some((side, bitrate)) = probing else {
			return State::default();
		};
		let probe = match (bitrate, unprobed) {
			(Some(rate), Some((other, Some(full)))) if side == other && full >= with_headroom(rate) => {
				Probe::Alternative(full)
			}
			_ => Probe::Available,
		};
		State { bitrate, probe }
	}
}

impl Adopters {
	/// Move `session`'s estimate from `last` to `rate`, either `None` while it does not count.
	fn set(&self, (side, audience): (Side, track::Audience), last: Option<State>, rate: Option<State>) {
		let mut rates = self.rates.lock();
		if let Some(last) = last {
			rates.sessions(last).remove(&(side, last.bitrate, audience));
		}
		if let Some(rate) = rate {
			rates.sessions(rate).insert((side, rate.bitrate, audience));
		}
		// Under the lock, so concurrent updates publish in the order they land. Nothing closes
		// the producer while `self` holds it.
		let best = rates.best();
		if let Ok(mut state) = self.estimate.state.write()
			&& *state != best
		{
			*state = best;
		}
	}
}

/// One session's estimate in an allocator that follows the sessions sharing it, withdrawn on drop.
///
/// It counts only while the session serves a subscription to one of the reserved tracks. A
/// transport measures its path with the data it sends, so any other session's estimate would
/// describe the path as it was when media last crossed it.
pub(crate) struct Adoption {
	adopters: Arc<Adopters>,
	session: (Side, track::Audience),
	/// Whether a reservation wants the estimate.
	demand: Demand,
	wanted: bool,
	registry: kio::Consumer<Registry>,
	/// The reserved tracks, as of this [`Registry::generation`].
	tracks: Vec<track::Demand>,
	generation: Option<u64>,
	/// Whether the session counts.
	counts: bool,
	/// The session's estimate, if its transport has one, held only while it counts: holding it
	/// is what keeps the session sampling its transport.
	source: Option<kio::Consumer<State>>,
	/// What `adopters` counts for this session, if it does.
	rate: Option<State>,
}

impl Adoption {
	/// Start or stop reading `estimate`, the session's own if its transport has one, as it
	/// starts or stops counting. Call before the session samples, and
	/// [`publish`](Self::publish) after.
	pub(crate) fn poll(&mut self, estimate: Option<&Producer>, waiter: &kio::Waiter) {
		// The producer lives as long as the adopters do, so this drains to pending.
		while let Poll::Ready(Ok(wanted)) = self.demand.poll_wanted_changed(waiter) {
			self.wanted = wanted;
		}
		self.counts = self.wanted && self.poll_serving(waiter);
		if !self.counts {
			self.source = None;
			self.set(None);
		} else if self.source.is_none() {
			self.source = estimate.map(|producer| producer.state.consume());
		}
	}

	/// Count what the session last sampled.
	pub(crate) fn publish(&mut self) {
		if self.counts {
			self.set(Some(
				self.source.as_ref().map(|source| *source.read()).unwrap_or_default(),
			));
		}
	}

	/// Whether the session serves a subscription to any reserved track, arming `waiter` for
	/// that to change.
	fn poll_serving(&mut self, waiter: &kio::Waiter) -> bool {
		// Never completes, so it is ready only once every allocator is gone.
		if self.registry.poll(waiter, |_| Poll::<()>::Pending).is_ready() {
			return false;
		}
		let registry = self.registry.read();
		if self.generation != Some(registry.generation) {
			self.generation = Some(registry.generation);
			self.tracks = registry
				.entries
				.values()
				.filter_map(|entry| entry.demand.clone())
				.collect();
		}
		// The tracks are read without the registry's lock.
		drop(registry);
		// The first one served decides, and its reader leaving asks the others again.
		self.tracks
			.iter()
			.any(|track| track.poll_state_in(Some(self.session.1), waiter) == track::DemandState::Active)
	}

	fn set(&mut self, rate: Option<State>) {
		let last = std::mem::replace(&mut self.rate, rate);
		if last != rate {
			tracing::trace!(session = ?self.session, ?rate, "adopted send estimate");
			self.adopters.set(self.session, last, rate);
		}
	}
}

impl Drop for Adoption {
	fn drop(&mut self) {
		self.set(None);
	}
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
			Self::Adopted(adopters) => adopters.estimate.consume(),
		}
	}
}

impl From<Consumer> for Source {
	fn from(consumer: Consumer) -> Self {
		match &consumer.inner {
			Inner::Whole(state) => Self::Whole(state.passive()),
			Inner::Share(_) | Inner::Lowest(_) | Inner::Unavailable => Self::Held(consumer),
		}
	}
}

impl Divider {
	fn new(estimate: Consumer) -> Self {
		Self {
			estimate: estimate.into(),
			registry: kio::Producer::default(),
			session: None,
		}
	}

	fn unlimited() -> Self {
		Self::new(Consumer {
			inner: Inner::Unavailable,
			last: None,
			probed: false,
		})
	}

	/// Override the target, refusing one above the registry's limit.
	fn retarget(&self, target: Option<Rate>) -> Result<()> {
		let Ok(mut registry) = self.registry.write() else {
			unreachable!("the divider holds its own registry producer")
		};
		registry
			.direction
			.fits(target.map_or(0, |target| u128::from(target.as_bps())))?;
		if registry.target != target {
			registry.target = target;
		}
		Ok(())
	}

	fn target(&self) -> Target {
		let Ok(mut registry) = self.registry.write() else {
			unreachable!("the divider holds its own registry producer")
		};
		registry.probes += 1;
		drop(registry);
		Target {
			registry: Some(self.registry.consume()),
			probing: Some(self.registry.downgrade()),
			last: None,
		}
	}

	/// The audience a session serving these reservations tags its subscriptions with.
	fn audience(&self) -> track::Audience {
		self.session.map_or_else(|| self.readers(), |(_, audience)| audience)
	}

	/// Everyone whose subscriptions gate these reservations, assigned on first ask.
	fn readers(&self) -> track::Audience {
		let Ok(mut registry) = self.registry.write() else {
			unreachable!("the divider holds its own registry producer")
		};
		if let Some(audience) = registry.audience {
			return audience;
		}
		let audience = track::Audience::new();
		registry.audience = Some(audience);
		// Every claim is gated afresh, so the current division is stale.
		registry.generation += 1;
		audience
	}

	fn reserve(&self, track: &track::Demand, max: Rate) -> Claim {
		// Read the track before taking the registry lock, so the two are never held
		// at once and there's no order to get wrong.
		let claimed = self.claim(self.estimate.consume(), Some(track.clone()), track.priority(), max);
		let Ok(claim) = claimed else {
			unreachable!("an allocator's registry has no limit")
		};
		claim
	}

	/// Claim up to `max` of `estimate`, active whenever `demand` is, or always without one.
	///
	/// Errors without claiming when the ceilings would sum above the registry's limit.
	fn claim(&self, estimate: Consumer, demand: Option<track::Demand>, priority: i8, max: Rate) -> Result<Claim> {
		let (id, grants) = {
			// Nothing ever closes this channel: the divider holds the only producer
			// and never aborts it, so it's open for as long as `self` is.
			let Ok(mut registry) = self.registry.write() else {
				unreachable!("the divider holds its own registry producer")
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
			registry.direction.fits(registry.reserved + u128::from(max.as_bps()))?;

			let id = registry.next_id;
			registry.next_id += 1;
			registry.generation += 1;
			registry.reserved += u128::from(max.as_bps());
			registry.entries.insert(id, Entry { demand, priority, max });
			(id, registry.grants.get_or_insert_default().clone())
		};

		Ok(Claim {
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

impl Allocator {
	/// Divide `estimate`, with no session probing for the reservations.
	///
	/// For an estimate that is not a session's, such as a test's or another
	/// reservation's slice. A session's own comes from
	/// [`Session::allocator`](crate::Session::allocator).
	pub fn new(estimate: Consumer) -> Self {
		Self(Kind::One(Divider::new(estimate)))
	}

	/// Follow every connection in `allocators` at once, as a track published over each does.
	///
	/// [`reserve`](Self::reserve) claims on every one of them, and the reservation reports
	/// the lowest slice among the connections that read the track, so a sender never
	/// outruns any connection carrying it. When nobody reads the track, the reservation
	/// reports the lowest slice it would get on a connection serving another reserved
	/// track. This keeps an idle backup's estimate from capping a rendition waiting to
	/// resume. When all connections are idle, it reports the lowest slice it would
	/// get on any of them.
	///
	/// A connection's readers are the subscriptions its own sessions serve, so take each
	/// allocator from its session or connection. A connection whose estimate is gone for
	/// good drops out, and one passed twice counts once. The reservation reports `None`
	/// while none of the connections it follows has an estimate, including when every one
	/// reading the track lacks one, and once none of them ever will, closes as a single one does.
	///
	/// Each connection still probes for its own claim. [`set_target`](Self::set_target)
	/// overrides every connection's target. This allocator has no registry of its own, so a
	/// [`Client::with_allocator`](crate::Client::with_allocator) handed one probes for nothing and
	/// tells its readers apart from nobody's.
	pub fn lowest(allocators: impl IntoIterator<Item = Allocator>) -> Self {
		let mut dividers: Vec<Divider> = Vec::new();
		for allocator in allocators {
			let flat = match allocator.0 {
				Kind::One(divider) => vec![divider],
				Kind::Lowest(dividers) => dividers.to_vec(),
			};
			// A connection passed twice claims once, or its track would compete with itself.
			for divider in flat {
				if !dividers.iter().any(|known| known.registry.is_clone(&divider.registry)) {
					dividers.push(divider);
				}
			}
		}
		Self(Kind::Lowest(dividers.into()))
	}

	/// The dividers this allocator claims on.
	fn dividers(&self) -> &[Divider] {
		match &self.0 {
			Kind::One(divider) => std::slice::from_ref(divider),
			Kind::Lowest(dividers) => dividers,
		}
	}

	/// The same registry dividing `estimate` instead, or nothing when it is `None`.
	// Sessions follow their allocator's target; a custom session has no public way to yet.
	pub(crate) fn with_estimate(&self, estimate: Option<Consumer>) -> Self {
		match &self.0 {
			Kind::One(divider) => Self(Kind::One(Divider {
				estimate: estimate
					.unwrap_or(Consumer {
						inner: Inner::Unavailable,
						last: None,
						probed: false,
					})
					.into(),
				registry: divider.registry.clone(),
				session: divider.session,
			})),
			// Its connections bring their own estimates.
			Kind::Lowest(_) => self.clone(),
		}
	}

	/// The registry of a session handed no allocator, whose own estimate
	/// [`with_estimate`](Self::with_estimate) divides.
	pub(crate) fn detached() -> Self {
		Self(Kind::One(Divider::unlimited()))
	}

	/// This allocator for one more session, opened by `side`, to share. One with no estimate of
	/// its own takes the session's, through its [`adoption`](Self::adoption).
	pub(crate) fn adopt(&self, side: Side) -> Self {
		let mut adopted = self.clone();
		if let Kind::One(divider) = &mut adopted.0
			&& matches!(divider.estimate, Source::Adopted(_))
		{
			divider.session = Some((side, divider.readers().within()));
		}
		adopted
	}

	/// The session's place among those feeding the allocator it [adopted](Self::adopt), or `None`
	/// when that divides an estimate of its own.
	pub(crate) fn adoption(&self) -> Option<Adoption> {
		let Kind::One(divider) = &self.0 else { return None };
		let (Source::Adopted(adopters), Some(session)) = (&divider.estimate, divider.session) else {
			return None;
		};
		Some(Adoption {
			adopters: adopters.clone(),
			session,
			demand: adopters.estimate.demand(),
			wanted: false,
			registry: divider.registry.consume(),
			tracks: Vec::new(),
			generation: None,
			counts: false,
			source: None,
			rate: None,
		})
	}

	/// Probe up to `target` as given, or pass `None` to follow the reservations again.
	/// A zero target also restores the full estimate for division among the tracks.
	///
	/// The override covers these reservations only: `Some(Rate::ZERO)` stops probing for
	/// them, but a session still probes up to the PROBE target its peer sends, since it
	/// probes to the larger of the two. The override is the registry's, so it holds for
	/// every clone and across the reconnects a persistent allocator spans. On an allocator
	/// from [`lowest`](Self::lowest) it overrides every connection's.
	pub fn set_target(&self, target: Option<Rate>) {
		for divider in self.dividers() {
			if divider.retarget(target).is_err() {
				unreachable!("an allocator's registry has no limit")
			}
		}
	}

	/// Follow the probe target, for the session that probes on the reservations' behalf.
	///
	/// Holding it is what marks the reservations [`probed`](Consumer::probed), so only a
	/// session whose transport has a sender takes one.
	// Sessions follow their allocator's target; a custom session has no public way to yet.
	pub(crate) fn target(&self) -> Target {
		match &self.0 {
			Kind::One(divider) => divider.target(),
			// Each connection's own session probes for its claim.
			Kind::Lowest(_) => Target {
				registry: None,
				probing: None,
				last: None,
			},
		}
	}

	/// The audience whose subscriptions gate these reservations, for the session serving
	/// them to tag its own. `None` for an allocator from [`lowest`](Self::lowest), whose
	/// connections each have their own.
	// A session tags the subscriptions it serves; the tag is no use to anything else.
	pub(crate) fn audience(&self) -> Option<track::Audience> {
		match &self.0 {
			Kind::One(divider) => Some(divider.audience()),
			Kind::Lowest(_) => None,
		}
	}

	/// An allocator with no estimate of its own, so every reservation reports `None` until a
	/// session shares it.
	///
	/// `None` already means "no opinion, hold your rate" to a sender, so this is what
	/// a transport with no congestion estimate, a local file, or a test harness wants,
	/// and it saves every config struct on the way down from being an `Option`. It is
	/// also [`Default`], so a config that never sets one encodes at its configured rate.
	///
	/// Shared with sessions, as by [`Server::with_allocator`](crate::Server::with_allocator), it
	/// divides the highest usable send budget among those subscribed to a track reserved here, so a
	/// slow reader affects only itself and the senders back off once every reader is slow. A
	/// session subscribed to none of them does not count, and while none does the reservations
	/// report `None`. Sessions a [`Client`](crate::Client) dialed set the rate over any a
	/// [`Server`](crate::Server) accepted, since what a relay receives goes on to its whole
	/// audience.
	pub fn unlimited() -> Self {
		Self(Kind::One(Divider {
			estimate: Source::Adopted(Default::default()),
			registry: kio::Producer::default(),
			session: None,
		}))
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
	/// The reservation lasts as long as the returned [`Reservation`]: hold it for as long
	/// as the sender is publishing, change the ceiling with
	/// [`update`](Reservation::update), and drop it to hand the room back. It is
	/// released when the track closes either way, since a [`track::Demand`] is a weak
	/// handle and reserving never keeps a track alive.
	///
	/// Read the current slice through [`Reservation::consume`], which reports `None`
	/// while the connection has no estimate, telling a sender to hold its current rate
	/// rather than encode at zero. While nothing is subscribed to the track it reports
	/// the slice the track would get back, without claiming it from the others. On a
	/// session's allocator only that session's subscriptions (or its connection's, across
	/// reconnects) count; on one no session adopted, every consumer does. See
	/// [`lowest`](Self::lowest) for which connections a combined reservation follows.
	pub fn reserve(&self, track: &track::Demand, max: Rate) -> Reservation {
		Reservation(match &self.0 {
			Kind::One(divider) => Claims::One(divider.reserve(track, max)),
			Kind::Lowest(dividers) => {
				Claims::Lowest(dividers.iter().map(|divider| divider.reserve(track, max)).collect())
			}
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
pub struct Reservation(Claims);

/// A [`Reservation`]'s claims: one per connection it follows.
enum Claims {
	One(Claim),
	Lowest(Box<[Claim]>),
}

impl Reservation {
	/// This reservation's slice right now.
	///
	/// Stateless, unlike [`Consumer::poll_changed`], which carries a cursor over what it last
	/// reported and so needs a handle of its own.
	pub fn rate(&self) -> Option<Rate> {
		match &self.0 {
			Claims::One(claim) => claim.share.grant().0,
			Claims::Lowest(claims) => {
				let mut lowest = Lowest::default();
				for claim in claims {
					lowest.add(claim.share.live());
				}
				lowest.rate()
			}
		}
	}

	/// A handle reading this reservation's current slice of the estimate.
	///
	/// Cloneable and independent of the reservation: once the reservation is dropped
	/// these report `None`, the same "hold your rate" a missing estimate reports.
	pub fn consume(&self) -> Consumer {
		let inner = match &self.0 {
			Claims::One(claim) => Inner::Share(Box::new(claim.share.clone())),
			Claims::Lowest(claims) => Inner::Lowest(claims.iter().map(|claim| claim.share.clone()).collect()),
		};
		Consumer {
			inner,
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
		let claims = match &self.0 {
			Claims::One(claim) => std::slice::from_ref(claim),
			Claims::Lowest(claims) => claims,
		};
		for claim in claims {
			if claim.resize(max).is_err() {
				unreachable!("an allocator's registry has no limit")
			}
		}
	}
}

/// One claim on one connection's registry, released on drop.
struct Claim {
	share: Share,
	/// Weak so a claim can't keep the registry alive: one outliving every
	/// [`Allocator`] reports the estimate as gone rather than holding the channel open.
	registry: kio::Weak<Registry>,
}

impl Claim {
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
			registry.direction.fits(reserved)?;
			registry.reserved = reserved;
			registry.generation += 1;
			entry.max = max;
		}
		Ok(())
	}
}

impl Drop for Claim {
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

/// Follow the readers of this track, then connections serving another reserved track,
/// then all connections. Only estimates in the selected set count toward the minimum
/// and whether every contributing connection probes.
#[derive(Default)]
struct Lowest {
	/// The lowest slice of a connection reading the track, and whether every such one probes.
	read: Option<(Rate, bool)>,
	/// The lowest slice of a connection serving any track, and whether every such one probes.
	serve: Option<(Rate, bool)>,
	/// The lowest slice of any connection with an estimate, and whether every one probes.
	any: Option<(Rate, bool)>,
	/// Whether any connection reads the track, estimate or not: one without an estimate
	/// says to hold the rate, never to follow an idle connection's would-be slice.
	reader: bool,
	/// Whether any connection serves a track in this allocator.
	serving: bool,
}

impl Lowest {
	/// Count one connection's reading, `None` once it dropped out, and whether it is probed.
	fn add(&mut self, reading: Option<Reading>) {
		let Some(reading) = reading else {
			return;
		};
		let probed = reading.probed;
		self.reader |= reading.read;
		self.serving |= reading.serving;
		let Some(rate) = reading.rate else {
			return;
		};
		let fold = |current: Option<(Rate, bool)>| match current {
			Some((lowest, all)) => (lowest.min(rate), all && probed),
			None => (rate, probed),
		};
		self.any = Some(fold(self.any));
		if reading.read {
			self.read = Some(fold(self.read));
		}
		if reading.serving {
			self.serve = Some(fold(self.serve));
		}
	}

	/// Select by demand even when none of the chosen connections has an estimate yet.
	fn followed(&self) -> Option<(Rate, bool)> {
		match (self.reader, self.serving) {
			(true, _) => self.read,
			(false, true) => self.serve,
			(false, false) => self.any,
		}
	}

	/// The slice followed, or `None` while none of the connections it follows has an estimate.
	fn rate(&self) -> Option<Rate> {
		self.followed().map(|(rate, _)| rate)
	}

	/// Whether every connection counted toward [`Self::rate`] is probed, so it can rise.
	fn probed(&self) -> bool {
		self.followed().is_some_and(|(_, probed)| probed)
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
		match &self.0 {
			Kind::One(divider) => f
				.debug_struct("Allocator")
				.field("registered", &divider.registry.read().entries.len())
				.finish(),
			Kind::Lowest(dividers) => f.debug_struct("Allocator").field("lowest", &dividers.len()).finish(),
		}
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
/// holding [`Session::recv_bandwidth`](crate::Session::recv_bandwidth). Take it from
/// [`Session::viewers`](crate::Session::viewers) rather than building one, since only a
/// session sends the target.
/// Clones share one registry.
#[derive(Clone)]
pub struct Viewers {
	/// The registry, whose own estimate is unused: each viewer reads one minted from
	/// `estimate`, so holding the registry is not demand.
	registry: Divider,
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
	/// from each session it dials. Hand the same registry to
	/// [`Client::with_viewers`](crate::Client::with_viewers) so every session it dials sends
	/// the target.
	pub fn new(estimate: Weak) -> Self {
		Self {
			estimate: Some(estimate),
			..Self::default()
		}
	}

	/// The same registry dividing the estimate `estimate` mints instead, or nothing when it is `None`.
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
	pub(crate) fn target(&self) -> Target {
		self.registry.target()
	}
}

/// No receive estimate to divide, with the PROBE target's limit.
impl Default for Viewers {
	fn default() -> Self {
		let registry = Divider::unlimited();
		if let Ok(mut state) = registry.registry.write() {
			state.direction = Direction::Receive;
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
pub struct Viewer(Claim);

impl Viewer {
	/// This viewer's slice of the receive estimate right now.
	///
	/// `None` while the connection has no receive estimate, telling a player to hold its
	/// current selection.
	pub fn rate(&self) -> Option<Rate> {
		self.0.share.grant().0
	}

	/// A handle reading this viewer's current slice of the receive estimate.
	///
	/// Cloneable and independent of the viewer: once the viewer is dropped these report
	/// `None`. [`Consumer::probed`] reports whether the peer is asked to probe for it.
	pub fn consume(&self) -> Consumer {
		Consumer {
			inner: Inner::Share(Box::new(self.0.share.clone())),
			last: None,
			probed: false,
		}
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

/// Only a receive target goes on the wire. Viewers already account for headroom
/// when choosing their ceilings and renditions.
#[derive(Default, PartialEq, Eq)]
enum Direction {
	#[default]
	Send,
	Receive,
}

impl Direction {
	fn fits(&self, total: u128) -> Result<()> {
		if *self == Self::Receive && total > u128::from(Viewers::MAX_TARGET.as_bps()) {
			return Err(Error::BoundsExceeded(BoundsExceeded));
		}
		Ok(())
	}
}

/// Every claim registered with one [`Allocator`] or [`Viewers`].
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
	direction: Direction,
	/// How many sessions probe for these reservations, each through its [`Target`].
	probes: usize,
	/// The audience whose subscriptions gate the claims, once a session serves them, or
	/// `None` while every consumer does.
	audience: Option<track::Audience>,
	/// Bumped whenever an entry is added, moved or removed, so a [`Plan`] knows the
	/// entries it divided are still the registry's.
	generation: u64,
	/// The division every share of this registry reads, made by the first claim: a
	/// session's registries mostly never see one.
	grants: Option<Arc<Grants>>,
}

impl Registry {
	fn remove(&mut self, id: u64) {
		if let Some(entry) = self.entries.remove(&id) {
			self.reserved -= u128::from(entry.max.as_bps());
			self.generation += 1;
		}
	}

	/// Round up so dividing the resulting estimate funds every ceiling.
	fn target(&self) -> Rate {
		self.target.unwrap_or_else(|| {
			let target = match self.direction {
				Direction::Send => self.reserved.saturating_mul(5).div_ceil(4),
				Direction::Receive => self.reserved,
			};
			Rate::from_bps(u64::try_from(target).unwrap_or(u64::MAX))
		})
	}

	fn probed(&self) -> bool {
		self.probes > 0 && self.target() > Rate::ZERO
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
// Sessions follow their allocator's target; a custom session has no public way to yet.
pub(crate) struct Target {
	/// `None` once every allocator is gone.
	registry: Option<kio::Consumer<Registry>>,
	/// Weak, so a session never keeps the registry alive, only counts itself while it does.
	/// `None` for a combined allocator's, which probes for nothing.
	probing: Option<kio::Weak<Registry>>,
	last: Option<Rate>,
}

impl Drop for Target {
	fn drop(&mut self) {
		let Some(registry) = self.probing.as_ref().and_then(kio::Weak::upgrade) else {
			return;
		};
		let Ok(mut registry) = registry.write() else {
			return;
		};
		registry.probes -= 1;
	}
}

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
	fn grant(&self) -> (Option<Rate>, bool) {
		let estimate = self.estimate.sample();
		// Without an estimate there is nothing to divide. Only a combined
		// reservation needs to watch demand in this case.
		if estimate.bitrate.is_none() {
			return (None, estimate.budget(&self.registry.read()).1);
		}
		let (slice, probed) = self.grants.slice(&self.registry, estimate, self.id);
		(slice.map(|slice| slice.rate), probed)
	}

	/// This share's slice right now and whether its connection reads the track, `None` once
	/// its track closed.
	fn reading(&self) -> Option<Reading> {
		let estimate = self.estimate.sample();
		// Divided over nothing without an estimate, which still says whether the track is read.
		let (slice, probed) = self.grants.slice(&self.registry, estimate, self.id);
		let slice = slice?;
		Some(Reading {
			probed,
			rate: estimate.bitrate.map(|_| slice.rate),
			read: slice.read,
			serving: slice.serving,
		})
	}

	/// [`Self::reading`], or `None` once the estimate or the registry is gone for good, as
	/// [`poll_lowest`] drops such a connection out.
	fn live(&self) -> Option<Reading> {
		match self.gone() {
			true => None,
			false => self.reading(),
		}
	}

	/// Whether the estimate or the registry is gone for good.
	fn gone(&self) -> bool {
		self.estimate.is_closed() || self.registry.is_closed()
	}

	/// Arm `waiter` for everything that could move this share's slice or whether a session
	/// probes for it: the estimate, the registry, and each track's demand. Errors once the
	/// estimate or the registry is gone for good. Read the slice after this returns.
	fn poll_armed(&mut self, waiter: &kio::Waiter) -> Result<()> {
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
				Poll::Ready(Err(err)) => return Err(err),
				Poll::Pending => break,
			}
		}

		// Wake on any registration change. The closure never completes, so the only
		// ready outcome is the registry being gone, i.e. every allocator dropped.
		if let Poll::Ready(Err(_)) = self.registry.poll(waiter, |_| Poll::<()>::Pending) {
			return Err(Error::Dropped);
		}

		// Wake on any track's demand moving. The division watches the tracks once on
		// behalf of every share, so this is one registration rather than one per track.
		// It comes before the read below, so a move after it either shows in the read
		// or wakes this waiter.
		self.grants.watch.park(waiter);

		Ok(())
	}
}

/// One connection's view of a claim.
#[derive(Copy, Clone)]
struct Reading {
	probed: bool,
	/// Its slice, `None` while the connection has no estimate.
	rate: Option<Rate>,
	/// Whether the connection reads the claim's track.
	read: bool,
	/// Whether the connection serves any claim in this allocator.
	serving: bool,
}

/// One claim's slice of its connection's estimate.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Slice {
	rate: Rate,
	/// Whether the connection reads the claim's track, so it counts toward the others'
	/// division rather than reporting what it would get back.
	read: bool,
	/// Whether the connection serves any track in this allocator.
	serving: bool,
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
	fn slice(&self, registry: &kio::Consumer<Registry>, estimate: State, id: u64) -> (Option<Slice>, bool) {
		let mut plan = self.plan.lock();
		// Read before the tracks are, so a move while they are read invalidates this plan.
		let epoch = self.watch.epoch.load(Ordering::SeqCst);
		let registry = registry.read();
		let generation = registry.generation;
		// Cache the usable budget so probe and override changes re-divide even
		// when the raw estimate stays put, without re-sorting the claims.
		let (estimate, probed) = estimate.budget(&registry);
		match plan.as_mut() {
			Some(current) if current.generation == generation && current.epoch == epoch => {
				drop(registry);
				if current.estimate != estimate {
					current.divide(estimate);
				}
			}
			_ => *plan = Some(Plan::new(registry, &self.watch, estimate, epoch)),
		}
		(plan.as_ref().and_then(|plan| plan.slice(id)), probed)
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
	fn new(registry: kio::Ref<'_, Registry>, watch: &Arc<Watch>, estimate: Rate, epoch: u64) -> Self {
		// Snapshot the registry so the tracks can be read without holding its lock.
		let (generation, audience, claims) = {
			let claims: Vec<(Want, Option<track::Demand>)> = registry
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
			(registry.generation, registry.audience, claims)
		};
		drop(registry);

		let waiter = kio::Waiter::new(Waker::from(watch.clone()));
		let entries = claims
			.into_iter()
			.map(|(want, demand)| Planned {
				want,
				state: demand.map_or(track::DemandState::Active, |demand| {
					demand.poll_state_in(audience, &waiter)
				}),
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
	fn slice(&self, id: u64) -> Option<Slice> {
		let at = self.entries.binary_search_by_key(&id, |entry| entry.want.id).ok()?;
		let entry = &self.entries[at];
		match entry.state {
			track::DemandState::Active => Some(Slice {
				rate: Rate::from_bps(entry.grant),
				read: true,
				serving: true,
			}),
			track::DemandState::Idle => Some(Slice {
				rate: Rate::from_bps(self.rejoin(entry.want)),
				read: false,
				serving: !self.order.is_empty(),
			}),
			track::DemandState::Closed => None,
		}
	}

	/// The rate of [`Self::slice`].
	#[cfg(test)]
	fn grant(&self, id: u64) -> Option<Rate> {
		self.slice(id).map(|slice| slice.rate)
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

/// The slice a combined reservation follows (see [`lowest`]) and whether every connection
/// counted toward it probes, arming `waiter` on every connection. A connection whose estimate
/// or registry is gone for good drops out; `None` once every one has.
fn poll_lowest(shares: &mut [Share], waiter: &kio::Waiter) -> Option<(Option<Rate>, bool)> {
	let mut live = false;
	let mut lowest = Lowest::default();
	for share in shares.iter_mut() {
		// One gone for good drops out.
		if share.poll_armed(waiter).is_ok() {
			live = true;
			lowest.add(share.reading());
		}
	}
	live.then(|| (lowest.rate(), lowest.probed()))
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
	/// One track's slice on each connection it follows, of which it reads the lowest (see
	/// [`Allocator::lowest`]).
	Lowest(Box<[Share]>),
	/// [`Allocator::unlimited`]'s: no estimate, and never will be.
	Unavailable,
}

impl Consumer {
	/// Whether what this reads is gone for good.
	fn is_closed(&self) -> bool {
		match &self.inner {
			Inner::Whole(state) => state.is_closed(),
			Inner::Share(share) => share.gone(),
			Inner::Lowest(shares) => shares.iter().all(Share::gone),
			Inner::Unavailable => false,
		}
	}

	/// Get the current bandwidth estimate synchronously.
	pub fn peek(&self) -> Option<Rate> {
		self.sample().bitrate
	}

	/// Read the estimate and its transport capability in one snapshot.
	fn sample(&self) -> State {
		let (bitrate, probed) = match &self.inner {
			Inner::Whole(state) => return *state.read(),
			Inner::Share(share) => share.grant(),
			Inner::Lowest(shares) => {
				let mut lowest = Lowest::default();
				for share in shares {
					lowest.add(share.live());
				}
				(lowest.rate(), lowest.probed())
			}
			Inner::Unavailable => (None, false),
		};
		State {
			bitrate,
			probe: Probe::Grant(probed),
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
		matches!(self.sample().probe, Probe::Grant(true))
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
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Rate>>> {
		let last = self.last;

		// A share recomputes its slice on every wakeup, so it filters the unchanged case
		// here rather than inside the poll. Every waker that could move the slice was armed
		// by `poll_armed` either way.
		let (bitrate, probed) = match &mut self.inner {
			Inner::Whole(state) => match state.poll(waiter, |state| {
				if state.bitrate != last {
					Poll::Ready(state.bitrate)
				} else {
					Poll::Pending
				}
			}) {
				Poll::Ready(Ok(bitrate)) => (bitrate, false),
				// Closed, and the value hasn't moved since the last read: report it as
				// terminal. Collapsing this into `Ok(None)` would be indistinguishable
				// from a live-but-unavailable estimate, and since a closed channel is
				// always immediately ready, a `select!` over it would spin forever.
				Poll::Ready(Err(_)) => return Poll::Ready(Err(Error::Dropped)),
				Poll::Pending => return Poll::Pending,
			},
			// Nothing to report and nothing that could ever change it, so park without
			// arming anything rather than reporting a `None` the caller would re-read forever.
			Inner::Unavailable => return Poll::Pending,
			Inner::Share(share) => match share.poll_armed(waiter) {
				Ok(()) => share.grant(),
				Err(err) => return Poll::Ready(Err(err)),
			},
			Inner::Lowest(shares) => match poll_lowest(shares, waiter) {
				Some(lowest) => lowest,
				None => return Poll::Ready(Err(Error::Dropped)),
			},
		};
		if bitrate == last && probed == self.probed {
			return Poll::Pending;
		}
		self.probed = probed;

		self.last = bitrate;
		Poll::Ready(Ok(bitrate))
	}
}

#[cfg(test)]
mod tests;
