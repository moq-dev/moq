//! A shared byte budget for cached groups, repaid by write-time eviction.
//!
//! Every group charges its cached bytes into a [`Pool`] through a crate-internal
//! `Charge`, billed to its track's `Track` account. Charging is a handful of atomic
//! counters. While the pool is over capacity, each track accrues
//! eviction debt as it writes (`accrue`),
//! sized proportionally to what it wrote, and pays that debt by aborting its own oldest
//! groups with `Error::Stream(StreamError::Evicted)`. Reclamation is therefore
//! distributed across every writing track and converges on the capacity without any
//! global eviction task. A capacity below what the pool pins (each live track's newest
//! group) converges on the pins instead: nothing owes debt for bytes no eviction can free.
//! The one eviction the pool runs itself is on [`Pool::resize`]: a shrink evicts the
//! stalest whole groups across its tracks at once, so idle tracks give back what the
//! new target no longer fits rather than waiting for writes that may never come.
//!
//! Cross-track ordering comes from one statistic: the mean last-access time of the
//! evictable population (every cached group except each live track's protected latest).
//! A group accessed more recently than that mean is never evicted, so freshly read
//! or fetched content in one track can't die while another track holds staler
//! content, and a track
//! whose oldest group is staler than the mean accrues debt at double rate. Evicting
//! old entries and inserting new ones both advance the mean, so the eviction
//! frontier moves with cache turnover on its own.
//!
//! The pool also owns the [wall-clock LRU window](Config::with_expiry): it reclaims
//! idle groups independently of what retention their tracks advertise.
//! The latest group of a live track and groups reserved for pending fills
//! within the byte budget are exempt. Once a track ends, a stale consumer can't
//! pin any of it. Track retention
//! ([`max_age`](crate::track::Info::max_age)) decides which groups readers skip as
//! stale; the pool's expiry is the orthogonal bound that frees the bytes of content
//! nobody touches.
//!
//! Expiry is driven by [`Pool::poll`], also called by each origin driver.
//! Reads and writes clear the expiration timestamp without reading a clock.
//! The next cleanup pass dates that activity at its supplied instant. Delayed
//! cleanup extends retention; standalone pools must call `poll` too.
//! Byte-pressure eviction still runs inline on writes.
//!
//! The pool never evicts a live track's latest group, so a session's live-edge budget
//! (`session::Limits::live_edges`) bounds what those hold in bytes: every track a session
//! ingests bills its live edge there, and a session past its budget pays with its own
//! live edges in delivery's priority order, never another session's.
//!
//! Two more kinds of group outlast pressure, though never idle expiry. A pool with a floor
//! ([`Config::with_floor`]) keeps the recent groups behind the live edge of every track that
//! entered on an [`origin::Link::Local`](crate::origin::Link::Local) handle (an in-process
//! publisher or a client session), never a peer's or upstream's copy, which a cache can fetch
//! again. A session's floors bill its live-edge budget: a session past it first gives up its
//! floors' protection, then sheds live edges. Floors with no budget over them are kept only
//! while they fit the capacity beside everything else the pool spares. And a consumer in this
//! process can [`Pin`] cached groups it still needs (a segmenter's listed segments, a
//! recorder's unwritten groups), within the pool's pin budget ([`Config::with_pins`]), for as
//! long as it holds the pin. A pin never stops idle expiry, so a consumer that stalls holding
//! one keeps only what idle expiry spares anyway, such as a live track's latest group.
//!
//! A bare pool is inert by default ([`Pool::unbounded`]): publishers and subscribers
//! that never set a capacity or expiry pay only a couple of atomic counters, and
//! register nothing. A standalone [`origin`](crate::origin::Config) enables
//! [`DEFAULT_EXPIRY`], while a relay creates one configured pool and shares it across
//! every origin so the whole process caches into a single policy.

use crate::util::SendCell;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use super::origin::Link;
use super::track::{self, Position, TrackState};
use super::{expiry, flate, group};

/// Fixed bookkeeping charged per cached group on top of its frame payload bytes.
///
/// A group that holds one small frame is almost entirely bookkeeping: the kio channel
/// carrying its state, the containers the track indexes it by, and the frame slots
/// themselves dwarf a chat-sized payload. Billing payload alone lets such a track cache
/// millions of groups while the pool believes it is inside budget, so the process is
/// killed before anything is evicted.
///
/// Derived from `size_of` rather than pasted from a measured process, so it follows the
/// structs instead of rotting: each half lives beside the types it sizes, in
/// [`group::CACHE_OVERHEAD`] and [`track::CACHE_OVERHEAD`]. It excludes allocator rounding. Frame-slot growth past the initial capacity is
/// charged separately as each group grows.
///
/// Also bounds the live group count (`used / ENTRY_OVERHEAD`), which keeps the
/// access-time sum below u64 (see [`TICK_MS`]).
pub(super) const ENTRY_OVERHEAD: u64 = group::CACHE_OVERHEAD + track::CACHE_OVERHEAD;

/// Sub-tick boosts applied to the last-access stamp, breaking ties within one
/// coarse tick: a frame write outranks merely-inserted content, and a read (a
/// delivered or fetched group, a frame read, a backfill's birth) outranks both.
const WRITE_BOOST: u64 = 1;
const READ_BOOST: u64 = 2;
const ACCESS_SHIFT: u32 = 2;

/// Set in [`Access::stamp`] while the group is a sample in the pool's access mean, beside the
/// stamp so one atomic step sees both. Ticks never reach it (see [`TICK_MS`]).
const COUNTED: u64 = 1 << 63;
const STAMP_MASK: u64 = !COUNTED;

/// Finished deflate encoders a pool keeps for its next compressed groups, about 3 MiB at
/// [`flate::ENCODER_HEAP`] each: enough for the groups a few busy tracks finish and start at
/// once to reuse one another's, while a track idle between groups holds none.
const SPARE_ENCODERS: usize = 8;

/// Milliseconds per tick of the coarse clock behind access timestamps.
///
/// Coarse ticks keep the count-weighted timestamp sum far from u64 overflow: the
/// sum is bounded by `elapsed_ticks * live_groups`, plus two low tie-breaking
/// bits. Live groups are bounded by `used / ENTRY_OVERHEAD`, and twenty years of
/// ticks (6.3e9) times a 64 GiB target's worst case of ~70M groups is ~1.8e18 after
/// that encoding, a tenth of `u64::MAX`. A byte-weighted mean would overflow u64
/// even at whole-second ticks, which is why the mean is count-weighted.
const TICK_MS: u64 = 100;

/// Default idle window for standalone origins and relays.
pub const DEFAULT_EXPIRY: Duration = Duration::from_secs(30);

/// The initial policy for a [`Pool`].
///
/// The default is inert: no byte target and no idle expiry. Use
/// [`Self::with_capacity`] and [`Self::with_expiry`] before creating the pool.
#[derive(Clone, Debug, Default)]
pub struct Config {
	capacity: Option<u64>,
	expiry: Option<Duration>,
	pins: Option<u64>,
	floor: Duration,
}

impl Config {
	/// Set the initial byte target. `None` leaves it unbounded.
	pub fn with_capacity(mut self, capacity: impl Into<Option<u64>>) -> Self {
		self.capacity = capacity.into();
		self
	}

	/// Set the wall-clock LRU window. `None` disables idle reclamation.
	///
	/// A cached group idle past this window is eligible for reclamation. Readers
	/// can recover unread frames through a fill handler. Without one they see
	/// `Error::Stream(StreamError::Evicted)`. The
	/// latest group of a live track and groups reserved for pending fills within
	/// the byte budget are exempt. Track [`max_age`](crate::track::Info::max_age)
	/// separately decides what readers skip.
	///
	/// The pool fixes the window at creation, rounding whole milliseconds up to
	/// 100 ms ticks with a 100 ms minimum. When [`Pool::poll`] runs on schedule
	/// (as driven by origins), a group can remain cached for up to twice the
	/// effective window after its last read or write. At the 100 ms minimum,
	/// it can stay for up to 250 ms because two passes can share a tick.
	/// Delayed polls can extend retention.
	pub fn with_expiry(mut self, expiry: impl Into<Option<Duration>>) -> Self {
		self.expiry = expiry.into();
		self
	}

	/// Set the bytes consumer [`Pin`]s may hold in all. `None` leaves them unbounded.
	///
	/// A pin that would take the pool past this budget is refused. Pinned groups that grow
	/// afterwards (an open group still being written) can carry it past the budget until
	/// their pins drop. Live edges and floors cost it nothing themselves, though a pin over one
	/// spends it like any other.
	pub fn with_pins(mut self, budget: impl Into<Option<u64>>) -> Self {
		self.pins = budget.into();
		self
	}

	/// Keep about `floor` of recent groups behind the live edge of every track that entered on
	/// an [`origin::Link::Local`](crate::origin::Link::Local) handle, past cache pressure. Zero,
	/// the default, keeps none.
	///
	/// The floor is the newest groups whose successors arrived within `floor`, never spanning
	/// longer than the cache retains the track. A peer's or upstream's copy keeps none: a cache
	/// can fetch it again. Floors bill their session's `session::Limits::live_edges`, and a
	/// session past it first gives up its floors' protection (leaving those groups to
	/// eviction), then sheds a live edge. Floors with no such budget over them are kept only
	/// while they fit the capacity beside what pressure always spares. Idle expiry still
	/// reclaims them.
	pub fn with_floor(mut self, floor: Duration) -> Self {
		self.floor = floor;
		self
	}
}

/// A shared cache policy and byte budget; cloning shares both.
///
/// The pool tracks how many payload bytes are cached across every registered group,
/// plus the mean last-access time of the evictable groups. Tracks accrue eviction debt
/// as they write and evict their own oldest groups to pay it; a shrinking
/// [`Self::resize`] evicts across them at once. Idle expiration runs during
/// [`Self::poll`]. The capacity is
/// therefore a target usage converges toward, not a hard limit: carried debt, capped
/// payments, and what pressure never evicts (live edges, consumer [`Pin`]s, and floors) all
/// let usage exceed it.
#[derive(Clone)]
pub struct Pool {
	// Every track and handoff registry reaches back into group state, so the cell
	// proves `Send` once here instead of inside every origin and broadcast handle.
	inner: Arc<SendCell<Inner>>,
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) struct RawCounters {
	pub used: u64,
	pub pinned: i64,
	pub pins: i64,
	pub floating: i64,
	pub fill_held: i64,
	pub recorded: u64,
	pub access_sum: u64,
	pub access_count: u64,
}

impl Default for Pool {
	fn default() -> Self {
		Self::unbounded()
	}
}

struct Inner {
	// Total bytes currently charged, including per-entry overhead.
	used: AtomicU64,
	// Every byte ever charged, never decremented: what [`Pool::poll_charged`] waits on.
	charged: AtomicU64,
	// The least total a [`Pool::poll_charged`] waiter waits for; u64::MAX while none does, so
	// a charge checks one atomic before taking `charge_waiters`.
	charge_wake: AtomicU64,
	charge_waiters: Mutex<kio::WaiterList>,
	// u64::MAX means unbounded.
	capacity: AtomicU64,
	// The part of `used` no eviction can reclaim while its track lives: each track's live
	// edge (see [`Footprint`]), the spare encoders, the floors of sessions with a live-edge budget,
	// and consumer pins. Signed: a footprint that flips while one of its bytes is mid-update
	// pins it an instant early or late, which may dip this below zero.
	pinned: AtomicI64,
	// Bytes consumer pins hold, which their budget bounds, all within `pinned` whatever else
	// keeps them. Signed as `pinned` is.
	pins: AtomicI64,
	// What consumer pins may hold in all; `None` is unbounded.
	pin_budget: Option<u64>,
	// The recent groups a local track keeps past pressure; zero keeps none.
	floor: Duration,
	// The part of `used` the floors of sessions with no live-edge budget hold, apart from
	// `pinned`: only spared while it fits the capacity beside the pins (see
	// [`Pool::floors_fit`]). Signed as `pinned` is.
	floating: AtomicI64,
	// The part of `used` fills hold for their readers, apart from `pinned`: only spared while
	// it fits the capacity beside the pins (see [`Pool::holds_fit`]). Signed as `pinned` is.
	fill_held: AtomicI64,
	// The part of `used` readers' records and tails bill.
	recorded: AtomicU64,
	// Wall-clock LRU window in milliseconds; u64::MAX means never expire by idleness.
	expiry: u64,
	// Reference point for the coarse tick clock.
	clock: Mutex<Option<Clock>>,
	tick: AtomicU64,
	// Sum and count of last-access ticks across the evictable population, giving a
	// count-weighted mean. Tracks add a group when it becomes evictable (demoted
	// from the live edge, or inserted behind it) and remove it when it leaves.
	access_sum: AtomicU64,
	access_count: AtomicU64,
	// Live track accounts, so [`Pool::sweep`] can expire idle groups in a track that
	// has stopped writing and [`Pool::resize`] can evict from one. Empty and never touched
	// while the pool has neither a capacity nor an expiry.
	// Weak, because a track owns its account and the account must not outlive it.
	tracks: kio::Lock<BTreeMap<Id, Weak<Track>>>,
	// The first instant a driver supplied, and the latest as micros past it, so reading
	// the wall clock never runs behind the time the drivers keep; see [`Pool::now_wall`].
	// Unset until a driver collects, which is also what arms wall-clock deadlines.
	wall_epoch: OnceLock<crate::clock::Instant>,
	wall_micros: AtomicU64,
	// Tracks with reads parked on a wall-clock deadline, by their earliest one.
	wall: kio::Lock<WallDeadlines>,
	// Hand-offs holding a failed group's head for a successor route, oldest first. The
	// heads sit outside every track's eviction order, so the pool reclaims them itself:
	// first under capacity pressure, and once its idle window passes.
	held: Mutex<Vec<Weak<group::Handoff>>>,
	// The arrivals relayed tracks keep for their next copies. Apart from `held`, since pressure
	// frees none of them and a full pool walks that list on every settlement: only the sweep
	// visits these.
	carries: Mutex<Vec<Weak<track::Carry>>>,
	// Finished encoders, interchangeable once reset, up to [`SPARE_ENCODERS`], each billed
	// to `used` and `pinned` until a group takes it or the pool drops.
	encoders: Mutex<Vec<flate::Encoder>>,
}

/// The pool-wide index of wall-clock deadlines that [`Pool::poll`] fires.
///
/// One entry per track and earliest deadline: the reads themselves park in the track's
/// own `expiry::Wakes`, so arming one takes this lock only when it moves its track's
/// earliest deadline forward in time, never per read.
#[derive(Default)]
struct WallDeadlines {
	// Keyed by the track account's id too, so tracks sharing an instant coexist.
	due: BTreeMap<(crate::clock::Instant, Id), Weak<Track>>,
	// The drivers collecting this pool, woken when a deadline earlier than any they
	// were told about is armed.
	drivers: kio::WaiterList,
	// Reads that met a deadline before any driver collected, woken by the first
	// collection to arm it. Holds live waiters only, so an undriven pool stays bounded.
	undriven: kio::WaiterList,
}

struct Clock {
	epoch: crate::clock::Instant,
	now: crate::clock::Instant,
	sweep: Option<crate::clock::Instant>,
}

impl Pool {
	/// Create a pool from an initial policy.
	///
	/// The budget counts frame payload bytes plus a fixed cost per cached group, which
	/// is most of what a group carrying one small frame occupies. It is not process
	/// RSS, and it is a convergence target rather than a hard limit; leave headroom
	/// when sizing it from real memory. The expiry is fixed, while the capacity can
	/// later be changed with [`Self::resize`].
	pub fn new(config: Config) -> Self {
		let expiry = config.expiry.map_or(u64::MAX, |expiry| {
			let ms = u64::try_from(expiry.as_millis()).unwrap_or(u64::MAX);
			if ms == u64::MAX {
				return u64::MAX;
			}
			ms.max(1).div_ceil(TICK_MS).saturating_mul(TICK_MS)
		});
		Self {
			inner: Arc::new(SendCell::new(Inner {
				used: AtomicU64::new(0),
				charged: AtomicU64::new(0),
				charge_wake: AtomicU64::new(u64::MAX),
				charge_waiters: Mutex::default(),
				capacity: AtomicU64::new(config.capacity.unwrap_or(u64::MAX)),
				pinned: AtomicI64::new(0),
				pins: AtomicI64::new(0),
				pin_budget: config.pins,
				floor: config.floor,
				floating: AtomicI64::new(0),
				fill_held: AtomicI64::new(0),
				recorded: AtomicU64::new(0),
				expiry,
				clock: Mutex::new(None),
				tick: AtomicU64::new(0),
				access_sum: AtomicU64::new(0),
				access_count: AtomicU64::new(0),
				tracks: kio::Lock::default(),
				wall_epoch: OnceLock::new(),
				wall_micros: AtomicU64::new(0),
				wall: kio::Lock::default(),
				held: Mutex::default(),
				carries: Mutex::default(),
				encoders: Mutex::default(),
			})),
		}
	}

	/// Create a pool that never evicts. This is the [`Default`].
	pub fn unbounded() -> Self {
		Self::new(Config::default())
	}

	/// The configured byte target, or `None` when unbounded.
	pub fn capacity(&self) -> Option<u64> {
		match self.inner.capacity.load(Ordering::Relaxed) {
			u64::MAX => None,
			capacity => Some(capacity),
		}
	}

	/// Bytes currently cached across every registered group.
	pub fn used(&self) -> u64 {
		self.inner.used.load(Ordering::Relaxed)
	}

	#[cfg(test)]
	pub(super) fn raw_counters(&self) -> RawCounters {
		RawCounters {
			used: self.inner.used.load(Ordering::Relaxed),
			pinned: self.inner.pinned.load(Ordering::Relaxed),
			pins: self.inner.pins.load(Ordering::Relaxed),
			floating: self.inner.floating.load(Ordering::Relaxed),
			fill_held: self.inner.fill_held.load(Ordering::Relaxed),
			recorded: self.inner.recorded.load(Ordering::Relaxed),
			access_sum: self.inner.access_sum.load(Ordering::Relaxed),
			access_count: self.inner.access_count.load(Ordering::Relaxed),
		}
	}

	/// The part of [`Self::used`] pressure never evicts while its tracks live: every live
	/// track's fixed edge costs, finished non-reflyable edges, the unread windows
	/// of reflyable edges and of those a paced writer grows,
	/// spare encoders, floors while they are protected, and
	/// consumer [`Pin`]s.
	pub fn pinned(&self) -> u64 {
		match self.floors_fit() {
			true => self.kept().saturating_add(self.floating()),
			false => self.kept(),
		}
	}

	/// What pressure spares whatever the capacity: live edges, the floors a live-edge budget
	/// bounds, and consumer pins.
	fn kept(&self) -> u64 {
		self.inner.pinned.load(Ordering::Relaxed).max(0).unsigned_abs()
	}

	/// Bytes consumer pins hold.
	#[cfg(test)]
	pub(super) fn pins(&self) -> u64 {
		self.inner.pins.load(Ordering::Relaxed).max(0).unsigned_abs()
	}

	/// Bytes the floors of sessions with no live-edge budget hold.
	fn floating(&self) -> u64 {
		self.inner.floating.load(Ordering::Relaxed).max(0).unsigned_abs()
	}

	/// Bytes fills hold for their readers, apart from what live edges pin.
	pub(super) fn held(&self) -> u64 {
		self.inner.fill_held.load(Ordering::Relaxed).max(0).unsigned_abs()
	}

	/// Count `n` bytes into, or out of, the counter for `class`.
	fn count(&self, class: Class, n: u64, add: bool) {
		let counter = match class {
			Class::Pinned => &self.inner.pinned,
			Class::Floor => &self.inner.floating,
			Class::Held => &self.inner.fill_held,
			Class::Free => return,
		};
		Self::bump(counter, n, add);
	}

	/// Count `n` bytes a consumer pin holds into, or out of, the pin budget, whatever class
	/// they count in: a pin over a live edge or a floor still spends it.
	fn count_pins(&self, n: u64, add: bool) {
		Self::bump(&self.inner.pins, n, add);
	}

	fn bump(counter: &AtomicI64, n: u64, add: bool) {
		match add {
			true => counter.fetch_add(n.cast_signed(), Ordering::Relaxed),
			false => counter.fetch_sub(n.cast_signed(), Ordering::Relaxed),
		};
	}

	/// Whether the floors of sessions with no live-edge budget fit the capacity beside what
	/// pressure always spares, so eviction spares them too. Past that, their groups are
	/// evicted like any other: such floors never keep the pool past its capacity.
	pub(super) fn floors_fit(&self) -> bool {
		self.kept().saturating_add(self.floating()) <= self.inner.capacity.load(Ordering::Relaxed)
	}

	/// Reserve `size` bytes of the pin budget for a pin about to mark its groups, or `false`
	/// when they would take consumer pins past it. Release it with [`Self::unreserve_pins`]
	/// once the groups count: the reservation only keeps two racing pins from both fitting.
	pub(super) fn reserve_pins(&self, size: u64) -> bool {
		let Some(budget) = self.inner.pin_budget else {
			return true;
		};
		self.inner
			.pins
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
				(held.max(0).unsigned_abs().saturating_add(size) <= budget)
					.then(|| held.saturating_add(size.min(i64::MAX.unsigned_abs()).cast_signed()))
			})
			.is_ok()
	}

	/// Release a reservation [`Self::reserve_pins`] made.
	pub(super) fn unreserve_pins(&self, size: u64) {
		if self.inner.pin_budget.is_some() {
			self.inner
				.pins
				.fetch_sub(size.min(i64::MAX.unsigned_abs()).cast_signed(), Ordering::Relaxed);
		}
	}

	/// Whether what fills hold fits the capacity beside the pins, so eviction spares it. Past
	/// that, a held group is evicted like any other: holds never keep the pool past its
	/// capacity.
	pub(super) fn holds_fit(&self) -> bool {
		self.pinned().saturating_add(self.held()) <= self.inner.capacity.load(Ordering::Relaxed)
	}

	/// Whether a fill could hold one more group of `size` bytes: it fits the capacity beside
	/// the pins and every hold.
	pub(super) fn hold_room(&self, size: u64) -> bool {
		self.pinned().saturating_add(self.held()).saturating_add(size) <= self.inner.capacity.load(Ordering::Relaxed)
	}

	/// What eviction spares: the pins, and the holds while they fit.
	fn spared(&self) -> u64 {
		match self.holds_fit() {
			true => self.pinned().saturating_add(self.held()),
			false => self.pinned(),
		}
	}

	/// What eviction could ever free: everything it does not spare.
	pub(super) fn reclaimable(&self) -> u64 {
		self.used().saturating_sub(self.spared())
	}

	/// How far readers' records and tails, beside what eviction spares, are past the target:
	/// the most their debt stands for. The rest of any excess is cached groups, however
	/// fresh, which their tracks pay by evicting as they age, never by ending a reader.
	fn records_over(&self) -> u64 {
		let recorded = self.inner.recorded.load(Ordering::Relaxed);
		self.spared().saturating_add(recorded).saturating_sub(self.target())
	}

	/// What readers' records and tails bill in all.
	#[cfg(test)]
	pub(super) fn recorded(&self) -> u64 {
		self.inner.recorded.load(Ordering::Relaxed)
	}

	/// What usage converges toward: the capacity, or what pressure always spares when that is
	/// more, since nothing can reclaim it. Holds and unbudgeted floors never raise it: they fit
	/// within the capacity.
	fn target(&self) -> u64 {
		self.inner.capacity.load(Ordering::Relaxed).max(self.kept())
	}

	/// How far usage is past [`Self::target`], if it is: all that eviction, shedding, and
	/// readers folding could still free toward it.
	pub(super) fn excess(&self) -> Option<u64> {
		self.used().checked_sub(self.target()).filter(|excess| *excess > 0)
	}

	/// Change the capacity. `None` makes the pool unbounded.
	///
	/// A capacity below what is cached evicts the stalest unprotected groups before
	/// returning, tracks idle or not, until usage is back within the target or nothing
	/// evictable is left: every live track's newest group stays, as do consumer [`Pin`]s and
	/// floors (unbudgeted ones only while they fit the new capacity). A resize to the same
	/// capacity retries what aged since. Only tracks opened while the pool had a capacity
	/// or an expiry are reached; the rest pay as they write. Bounding a pool with no expiry
	/// wakes the drivers collecting it to start sampling recency. Takes track locks: call with none held.
	pub fn resize(&self, capacity: impl Into<Option<u64>>) {
		let capacity = capacity.into().unwrap_or(u64::MAX);
		let unbounded = self.inner.capacity.swap(capacity, Ordering::Relaxed) == u64::MAX;
		// A driver re-reads the capacity after it registers, so it either sees this bound or
		// is woken here to arm sampling.
		if unbounded && capacity != u64::MAX && self.expiry().is_none() {
			let mut drivers = std::mem::take(&mut self.inner.wall.lock().drivers);
			drivers.wake();
		}
		self.reclaim();
	}

	/// Evict toward [`Self::target`] across every registered track, without waiting for a
	/// write: what a shrink owes is paid even while publishers are idle.
	///
	/// Each round splits the excess among the tracks that paid in the last and offers every
	/// track that share, paid stalest first and only with whole groups past the pool's mean
	/// access time, never readers' records, frames being read, or a live edge. Every track
	/// stays in the rounds: evicting raises the mean, so a track with nothing stale in one
	/// round may have some in the next. Pinned groups and floors are passed over as live edges
	/// are. A track's last victim may overshoot its share, but
	/// each pays at most what is still owed and the pass stops at the first track that finds
	/// the pool within its target, so the whole pass overshoots by at most one group. Once a
	/// round frees nothing, what remains is fresh or protected, and writes pay it as they come.
	fn reclaim(&self) {
		if self.excess().is_none() {
			return;
		}
		self.reclaim_held();
		let tracks: Vec<_> = self.inner.tracks.lock().values().filter_map(Weak::upgrade).collect();
		let mut payers = tracks.len();
		while payers > 0
			&& let Some(excess) = self.excess()
			&& self.reclaimable() > 0
		{
			let share = excess.div_ceil(u64::try_from(payers).unwrap_or(u64::MAX));
			payers = 0;
			for track in &tracks {
				let Some(owed) = self.excess() else {
					return;
				};
				if track.reclaim(share.min(owed)) > 0 {
					payers += 1;
				}
			}
		}
	}

	/// How much recent history each local track keeps past pressure; see [`Config::with_floor`].
	pub(super) fn floor(&self) -> Duration {
		self.inner.floor
	}

	/// The wall-clock LRU window, or `None` when idle content is never reclaimed.
	pub fn expiry(&self) -> Option<Duration> {
		match self.inner.expiry {
			u64::MAX => None,
			ms => Some(Duration::from_millis(ms)),
		}
	}

	/// The LRU window in coarse ticks; effectively infinite when disabled.
	pub(super) fn expiry_ticks(&self) -> u64 {
		match self.inner.expiry {
			u64::MAX => u64::MAX,
			ms => ms / TICK_MS,
		}
	}

	/// Sample recency periodically while either cache policy is enabled.
	///
	/// Activity is dated on the following cleanup pass. See [`Config::with_expiry`]
	/// for the retention bound when passes run every half window.
	pub(super) fn sweep_interval(&self) -> Option<Duration> {
		self.expiry()
			.or_else(|| self.capacity().map(|_| DEFAULT_EXPIRY))
			.map(|window| window / 2)
	}

	/// Have the pool drop `handoff`'s held head under capacity pressure, oldest first, or
	/// once its idle window passes.
	pub(super) fn hold_head(&self, handoff: &Arc<group::Handoff>) {
		let mut held = self.inner.held.lock().unwrap_or_else(PoisonError::into_inner);
		// Forget the hand-offs done with before growing, so a burst of failed groups whose
		// heads recovery adopts at once grows the registry no further than the heads held.
		if held.len() == held.capacity() {
			self.prune_held(&mut held);
		}
		held.push(Arc::downgrade(handoff));
	}

	/// Drop held heads, oldest first, while the pool is past its target.
	pub(super) fn reclaim_held(&self) {
		if self.excess().is_some() {
			let mut held = self.inner.held.lock().unwrap_or_else(PoisonError::into_inner);
			self.prune_held(&mut held);
		}
	}

	/// Drop the held heads past the idle window, then the oldest while the pool is past its
	/// target, and forget the hand-offs holding none.
	fn prune_held(&self, held: &mut Vec<Weak<group::Handoff>>) {
		held.retain(|handoff| {
			let Some(handoff) = handoff.upgrade() else {
				return false;
			};
			!handoff.expire(self.excess().is_some())
		});
	}

	/// Have the sweep empty `carry` once the pool's idle window passes with no change to it.
	pub(super) fn expire_carry(&self, carry: Weak<track::Carry>) {
		let mut carries = self.inner.carries.lock().unwrap_or_else(PoisonError::into_inner);
		if carries.len() == carries.capacity() {
			Self::prune_carries(&mut carries);
		}
		carries.push(carry);
	}

	/// Empty the carries idle past the window, and forget those holding nothing.
	fn prune_carries(carries: &mut Vec<Weak<track::Carry>>) {
		carries.retain(|carry| carry.upgrade().is_some_and(|carry| !carry.expire()));
	}

	#[cfg(test)]
	pub(super) fn held_capacity(&self) -> usize {
		self.inner
			.held
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.capacity()
	}

	/// Expire idle groups and held heads across the registered tracks.
	pub(super) fn sweep(&self) {
		{
			let mut held = self.inner.held.lock().unwrap_or_else(PoisonError::into_inner);
			self.prune_held(&mut held);
			// Give back what a burst of held heads grew it to, which the pool no longer bills.
			let len = held.len();
			held.shrink_to(len * 2);
		}
		{
			let mut carries = self.inner.carries.lock().unwrap_or_else(PoisonError::into_inner);
			Self::prune_carries(&mut carries);
			let len = carries.len();
			carries.shrink_to(len * 2);
		}
		// Upgrade outside each track's lock: dropping its last account unregisters it.
		let tracks: Vec<_> = self.inner.tracks.lock().values().filter_map(Weak::upgrade).collect();
		for track in tracks {
			track.sweep();
		}
	}

	/// Collect idle cache entries and return the next cleanup time, like
	/// [`Driver::poll`](crate::clock::Driver::poll).
	///
	/// Call at the returned deadline, and again whenever `waiter` wakes, including when
	/// idle. Calls before that deadline only advance the pool's sampled clock. A due
	/// pass dates accesses since the last pass and reclaims eligible idle groups.
	/// Delayed calls extend retention. Shared pools use the latest supplied instant.
	///
	/// `None` means both cache policies are disabled and no read waits on a wall-clock
	/// deadline; enabling a capacity with [`Self::resize`] wakes `waiter` to resume
	/// periodic clock sampling.
	///
	/// It also releases reads parked on a wall-clock deadline (a group's successor
	/// arriving plus the reader's budget), so the returned deadline includes the earliest
	/// of those, and `waiter` wakes when a read arms one earlier than it. Until a pool is
	/// first collected, no deadline fires; that first collection wakes the reads waiting
	/// on one so they arm it.
	pub fn poll(&self, now: crate::clock::Instant, waiter: &kio::Waiter) -> Option<crate::clock::Instant> {
		self.advance(now, true, Some(waiter))
	}

	fn advance(
		&self,
		now: crate::clock::Instant,
		sweep: bool,
		driver: Option<&kio::Waiter>,
	) -> Option<crate::clock::Instant> {
		let first;
		let next = {
			// Shared origins must not run overlapping collection passes.
			let mut clock = self.inner.clock.lock().unwrap_or_else(PoisonError::into_inner);
			let clock = clock.get_or_insert(Clock {
				epoch: now,
				now,
				sweep: None,
			});
			let now = now.max(clock.now);
			let tick = u64::try_from(now.duration_since(clock.epoch).as_millis() / u128::from(TICK_MS))
				.expect("cache clock overflow");
			self.inner.tick.store(tick, Ordering::Relaxed);
			clock.now = now;
			// Collection passes are serialized by the clock lock, so only one sees the first.
			first = self.inner.wall_epoch.get().is_none();
			let epoch = *self.inner.wall_epoch.get_or_init(|| now);
			let micros = u64::try_from(now.duration_since(epoch).as_micros()).unwrap_or(u64::MAX);
			// The clock lock already orders drivers and clamps their supplied time.
			self.inner.wall_micros.store(micros, Ordering::Relaxed);
			if self.sweep_interval().is_none() {
				clock.sweep = None;
			} else if sweep && clock.sweep.is_none_or(|at| at <= now) {
				self.sweep();
				clock.sweep = self.sweep_interval().and_then(|interval| now.checked_add(interval));
			}
			clock.sweep
		};
		if first {
			let mut undriven = self.inner.wall.lock().undriven.take();
			undriven.wake();
		}
		let wall = self.release_due(driver);
		// A resize that bounded the pool after sampling was decided but before `driver`
		// registered found no driver to wake: collect again at once to arm sampling.
		if next.is_none() && self.sweep_interval().is_some() {
			return Some(now);
		}
		next.into_iter().chain(wall).min()
	}

	/// Wake every read whose wall-clock deadline has passed, returning the
	/// earliest left and registering `driver` to hear of an earlier one.
	fn release_due(&self, driver: Option<&kio::Waiter>) -> Option<crate::clock::Instant> {
		let mut wall = self.inner.wall.lock();
		if wall.due.is_empty() {
			if let Some(driver) = driver {
				driver.register(&mut wall.drivers);
			}
			return None;
		}
		// With no parked read there is nothing to age. Otherwise the ambient clock
		// still matters, even when a caller supplies an instant behind its deadline.
		// Keep one sample across tracks that rearm while this pass releases them.
		let now = self.now_wall();
		loop {
			let mut due = Vec::new();
			while let Some(entry) = wall.due.first_entry()
				&& entry.key().0 <= now
			{
				due.push(entry.remove());
			}
			if due.is_empty() {
				if let Some(driver) = driver {
					driver.register(&mut wall.drivers);
				}
				return wall.due.first_key_value().map(|((at, _), _)| *at);
			}
			drop(wall);
			// Outside the lock: a track re-arms its next deadline here.
			for track in due.iter().filter_map(Weak::upgrade) {
				if let Some(next) = track.wakes.release_wall(now) {
					self.schedule(next, None, &track);
				}
			}
			wall = self.inner.wall.lock();
		}
	}

	/// The instant wall-clock staleness is judged at: the model's clock, never behind the
	/// latest instant a driver collected this pool at.
	///
	/// Both, because the clock alone runs behind a driver that is supplied time some other
	/// way (a paused test runtime), which would leave a read woken at a deadline judging
	/// it not yet reached and parking on it again.
	pub(super) fn now_wall(&self) -> crate::clock::Instant {
		let wall = super::clock::wall();
		match self.inner.wall_epoch.get() {
			Some(epoch) => {
				let driven =
					epoch.saturating_add(Duration::from_micros(self.inner.wall_micros.load(Ordering::Relaxed)));
				wall.max(driven)
			}
			None => wall,
		}
	}

	/// Whether a driver collects this pool, so a wall-clock deadline armed in it fires.
	/// If not, `waiter` wakes on the first collection, to arm its deadline then.
	fn watch_driven(&self, waiter: &kio::Waiter) -> bool {
		// Checked under the lock the first collection drains under, so none slips between.
		let mut wall = self.inner.wall.lock();
		if self.inner.wall_epoch.get().is_some() {
			return true;
		}
		waiter.register(&mut wall.undriven);
		false
	}

	/// Index `track`'s earliest wall-clock deadline `at` in place of `replaced`, waking the
	/// drivers if it is now the pool's earliest.
	fn schedule(&self, at: crate::clock::Instant, replaced: Option<crate::clock::Instant>, track: &Arc<Track>) {
		let mut wall = self.inner.wall.lock();
		if let Some(replaced) = replaced {
			wall.due.remove(&(replaced, track.id));
		}
		let key = (at, track.id);
		wall.due.insert(key, Arc::downgrade(track));
		if wall.due.first_key_value().is_some_and(|(first, _)| *first == key) {
			let mut drivers = std::mem::take(&mut wall.drivers);
			drop(wall);
			drivers.wake();
		}
	}

	/// Move the pool's sampled clock forward by `duration`, dating accesses on either
	/// side without collecting, as if that much time passed between two passes.
	#[cfg(test)]
	pub(super) fn step(&self, duration: Duration) {
		let now = self
			.inner
			.clock
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.as_ref()
			.map(|clock| clock.now);
		let now = now.unwrap_or_else(super::clock::wall);
		self.date(now);
		self.date(now.saturating_add(duration));
	}

	#[cfg(test)]
	fn date(&self, now: crate::clock::Instant) {
		self.advance(now, false, None);
		let tracks: Vec<_> = self.inner.tracks.lock().values().filter_map(Weak::upgrade).collect();
		for track in tracks {
			if let Some(state) = track.track() {
				state.read().date_cache_accesses(self.now());
			}
		}
	}

	/// Enter a track account into the sweep registry, which only a pool with a capacity or an
	/// expiry keeps, so a bare pool stays free of bookkeeping.
	fn register(&self, track: &Arc<Track>) {
		self.inner.tracks.lock().insert(track.id, Arc::downgrade(track));
	}

	/// Drop a track account from the sweep registry.
	fn unregister(&self, id: Id) {
		self.inner.tracks.lock().remove(&id);
	}

	/// Returns true if both handles share the same underlying pool.
	#[cfg(test)]
	pub(super) fn same_pool(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.inner, &other.inner)
	}

	/// A handle that reaches this budget without keeping it alive.
	pub fn downgrade(&self) -> PoolWeak {
		PoolWeak {
			inner: Arc::downgrade(&self.inner),
		}
	}

	/// Charge `n` more cached bytes.
	pub(super) fn add(&self, n: u64) {
		self.inner.used.fetch_add(n, Ordering::Relaxed);
		// SeqCst pairs with `poll_charged`: either this sees its threshold, or it sees this total.
		let charged = self.inner.charged.fetch_add(n, Ordering::SeqCst).saturating_add(n);
		if charged >= self.inner.charge_wake.load(Ordering::SeqCst) {
			self.inner.wake_charged();
		}
	}

	/// Every byte ever charged into the pool, never decremented as groups go: what
	/// [`PoolWeak::poll_charged`] waits on.
	pub fn charged(&self) -> u64 {
		self.inner.charged.load(Ordering::SeqCst)
	}

	/// Release `n` cached bytes.
	pub(super) fn sub(&self, n: u64) {
		self.inner.used.fetch_sub(n, Ordering::Relaxed);
	}

	/// Coarse ticks since the first cleanup call.
	pub(super) fn now(&self) -> u64 {
		self.inner.tick.load(Ordering::Relaxed)
	}

	/// Encode the current clock tick and an access-priority tie breaker.
	fn stamp(&self, boost: u64) -> u64 {
		self.now()
			.saturating_mul(1 << ACCESS_SHIFT)
			.saturating_add(boost)
			.min(STAMP_MASK)
	}

	/// Mean last-access tick across the evictable population, or `None` when it is
	/// empty. The sum and count are read separately, so the mean is approximate
	/// under concurrent updates; eviction only needs a rough frontier.
	pub(super) fn average(&self) -> Option<u64> {
		let count = self.inner.access_count.load(Ordering::Relaxed);
		// A group removed between a racing access's stamp and its sum update briefly takes out
		// more than it put in. The sum stays below 2^63 (see [`TICK_MS`]), so a wrapped one
		// reads as negative: protect every group for that instant rather than none.
		let sum = i64::try_from(self.inner.access_sum.load(Ordering::Relaxed)).unwrap_or(0);
		sum.unsigned_abs().checked_div(count)
	}

	/// A group with last-access tick `ts` joined the evictable population.
	pub(super) fn access_insert(&self, ts: u64) {
		self.inner.access_sum.fetch_add(ts, Ordering::Relaxed);
		self.inner.access_count.fetch_add(1, Ordering::Relaxed);
	}

	/// A group with last-access tick `ts` left the evictable population.
	pub(super) fn access_remove(&self, ts: u64) {
		self.inner.access_sum.fetch_sub(ts, Ordering::Relaxed);
		self.inner.access_count.fetch_sub(1, Ordering::Relaxed);
	}

	/// An evictable group's last-access tick moved from `old` to `new` (a FETCH hit).
	fn access_refresh(&self, old: u64, new: u64) {
		// A single wrapping add keeps the sum exact even under racing refreshes.
		self.inner
			.access_sum
			.fetch_add(new.wrapping_sub(old), Ordering::Relaxed);
	}

	/// The eviction debt a track takes on by writing `written` bytes, or `None` while
	/// the pool is within its [`Self::target`] (the caller should forget any outstanding
	/// debt).
	///
	/// The debt is `written * used / target`, so paying it evicts slightly more
	/// than was written and the overshoot decays toward the target. Tracks double
	/// it when their oldest content is staler than [`Self::average`]. Saturates: a
	/// tiny capacity must not wrap a huge debt into a small one.
	pub(super) fn accrue(&self, written: u64) -> Option<u64> {
		let used = self.used();
		let target = self.target();
		if used <= target {
			return None;
		}
		let debt = written as u128 * used as u128 / target.max(1) as u128;
		Some(u64::try_from(debt).unwrap_or(u64::MAX))
	}
}

impl std::fmt::Debug for Pool {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Pool")
			.field("used", &self.used())
			.field("capacity", &self.capacity())
			.field("expiry", &self.expiry())
			.finish()
	}
}

/// A handle to a [`Pool`] that does not keep the budget alive.
///
/// [`upgrade`](Self::upgrade) stops returning a [`Pool`] once every strong handle has
/// dropped, which is how a background resizer learns the budget it manages is gone and
/// nothing can cache into it any more.
#[derive(Clone)]
pub struct PoolWeak {
	inner: std::sync::Weak<SendCell<Inner>>,
}

impl PoolWeak {
	/// Recover a [`Pool`], or `None` once every strong handle has dropped.
	pub fn upgrade(&self) -> Option<Pool> {
		self.inner.upgrade().map(|inner| Pool { inner })
	}

	/// Wait until [`Pool::charged`] reaches `at`, resolving to the total then, or to `None`
	/// once every strong handle has dropped.
	///
	/// Waits without keeping the pool alive, so a background resizer can wake on the pool's
	/// growth and still stop with it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_charged(&self, waiter: &kio::Waiter, at: u64) -> Poll<Option<u64>> {
		let Some(inner) = self.inner.upgrade() else {
			return Poll::Ready(None);
		};
		let charged = inner.charged.load(Ordering::SeqCst);
		if charged >= at {
			return Poll::Ready(Some(charged));
		}
		{
			let mut waiters = inner.charge_waiters.lock().unwrap_or_else(PoisonError::into_inner);
			waiter.register(&mut waiters);
			inner.charge_wake.fetch_min(at, Ordering::SeqCst);
		}
		// A charge that crossed `at` before the threshold was stored never saw it.
		let charged = inner.charged.load(Ordering::SeqCst);
		if charged >= at {
			return Poll::Ready(Some(charged));
		}
		Poll::Pending
	}
}

impl Inner {
	/// Wake every [`PoolWeak::poll_charged`] waiter, which re-arms the least threshold it
	/// still waits for.
	fn wake_charged(&self) {
		let mut waiters = {
			let mut waiters = self.charge_waiters.lock().unwrap_or_else(PoisonError::into_inner);
			self.charge_wake.store(u64::MAX, Ordering::SeqCst);
			waiters.take()
		};
		waiters.wake();
	}
}

impl Drop for Inner {
	fn drop(&mut self) {
		// A waiter holds only a weak handle: tell it the pool is gone.
		self.wake_charged();
	}
}

impl std::fmt::Debug for PoolWeak {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self.upgrade() {
			Some(pool) => pool.fmt(f),
			None => f.debug_struct("PoolWeak").finish_non_exhaustive(),
		}
	}
}

/// Entries the live-edge order keeps for edges that moved on before it drops them.
const EDGE_SLACK: usize = 64;

/// What one session's tracks may keep of their live edges, which the [`Pool`] never evicts.
///
/// Each track a session ingests bills its live edge here: the newest group, which a live
/// track keeps whatever the pool's budget, so a publisher holding many quiet tracks would
/// otherwise hold one group each past any capacity. A frame write that leaves the session
/// past its limit sheds its live edges in the order delivery would give up on them: the
/// lowest priority first, as delivery ranks a track (its subscriber's priority, then its
/// publisher's), and among equals the edge that moved longest ago, so the cost stays with
/// the session causing it. Each edge first sheds the frames its readers took, then
/// everything; the one being written keeps its newest frame. Where no handler refills a
/// track, as for a local publisher's, a taken frame is gone for later readers too, so its
/// session's edges nobody reads go before it. The default is unbounded and costs nothing.
///
/// The session's floors bill here too: before shedding any live edge, a session past its
/// limit gives up its floors' protection, leaving their groups to eviction.
#[derive(Clone, Default)]
pub(crate) struct Edges {
	budget: Option<Arc<EdgesInner>>,
	// The link the tracks entered on: only a local one keeps the pool's floor.
	link: Link,
}

/// Where a live edge pays in its session's order, lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct EdgeKey {
	turn: Turn,
	// The track's rank.
	rank: i64,
	// The session's count of edge moves when the edge last moved, so the oldest pays first.
	seq: u64,
}

/// Which whole-edge pass of a reclaim sheds a live edge, the first one first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Turn {
	/// No handler refills the track and nobody reads it: pays before the frames readers took
	/// of such tracks, which nothing brings back for a later reader.
	Unread,
	/// Pays once no taken frame is left.
	Owed,
}

struct EdgesInner {
	limit: u64,
	// Bytes billed by the live edges of this session's tracks. Signed: a footprint that flips
	// while one of its bytes is mid-update bills the session an instant early or late, which
	// may dip it below zero, never a reason to reclaim.
	used: AtomicI64,
	// The tracks in the order their live edges pay, each with the move it was queued at. An
	// entry whose track moved on or changed rank since is stale, and skipped.
	order: Mutex<BTreeMap<EdgeKey, (Weak<Track>, u64)>>,
	// The moves of every live edge in this session, ordering edges of equal rank.
	moves: AtomicU64,
	// The tracks billing here, so the order knows how many of its entries can be current.
	tracks: AtomicUsize,
	// The tracks whose readers took a frame their groups still hold, in the order their edges
	// pay, each listed once until a reclaim visits it: what a reclaim's first pass sheds,
	// without looking at an edge that has nothing taken. A track's entry moves with its
	// rank and age, under this lock. The tracks a handler refills come first.
	taken: Mutex<BTreeMap<TakenKey, Weak<Track>>>,
	// Held through a reclaim, so one that finds no taken frame listed never sheds a whole
	// edge while another is still shedding the taken frames it popped.
	reclaiming: Mutex<()>,
	// The tracks with a floor billing here, which a reclaim releases before it sheds
	// any live edge.
	floors: Mutex<BTreeMap<Id, Weak<Track>>>,
	// Run once when a reclaim's whole-edge pass starts, so a test can move edges mid-pass.
	#[cfg(test)]
	started: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// A track's place among its session's edges with taken frames: whether nothing refills it,
/// its rank and age as in its [`EdgeKey`], then its account's id, which keeps two tracks at one
/// key apart.
type TakenKey = (bool, i64, u64, Id);

impl Edges {
	/// A budget of `limit` bytes, or unbounded for `None`.
	pub(crate) fn new(limit: Option<u64>) -> Self {
		let budget = limit.map(|limit| {
			Arc::new(EdgesInner {
				limit,
				used: AtomicI64::new(0),
				order: Mutex::default(),
				moves: AtomicU64::new(0),
				tracks: AtomicUsize::new(0),
				taken: Mutex::default(),
				reclaiming: Mutex::default(),
				floors: Mutex::default(),
				#[cfg(test)]
				started: Mutex::default(),
			})
		});
		Self {
			budget,
			link: Link::Local,
		}
	}

	/// The same budget for tracks that entered on `link`: only a local one keeps a floor.
	pub(crate) fn with_link(mut self, link: Link) -> Self {
		self.link = link;
		self
	}

	/// Whether a budget bounds the session, which its floors then bill.
	fn bounded(&self) -> bool {
		self.budget.is_some()
	}

	/// Whether `size` more bytes fit the session's budget.
	fn room(&self, size: u64) -> bool {
		self.budget.as_ref().is_none_or(|inner| {
			let used = inner.used.load(Ordering::Relaxed).max(0).unsigned_abs();
			used.saturating_add(size) <= inner.limit
		})
	}

	/// List `track` as holding a floor, for a reclaim to release.
	fn floored(&self, track: &Arc<Track>) {
		if let Some(inner) = &self.budget {
			inner
				.floors
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.insert(track.id, Arc::downgrade(track));
		}
	}

	/// Release floors, one track at a time, until the session is back within its budget.
	/// Takes track locks: call with none held.
	fn release_floors(&self) {
		let Some(inner) = &self.budget else {
			return;
		};
		while self.excess().is_some() {
			let track = inner.floors.lock().unwrap_or_else(PoisonError::into_inner).pop_first();
			let Some((_, track)) = track else {
				return;
			};
			if let Some(track) = track.upgrade() {
				track.release_floor();
			}
		}
	}

	/// Whether a reclaim holds the session's reclaim lock now.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn reclaiming(&self) -> bool {
		self.budget
			.as_ref()
			.is_some_and(|inner| inner.reclaiming.try_lock().is_err())
	}

	/// Run `hook` once the next reclaim's whole-edge pass starts.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn on_pass(&self, hook: impl FnOnce() + Send + 'static) {
		if let Some(inner) = &self.budget {
			*inner.started.lock().unwrap() = Some(Box::new(hook));
		}
	}

	/// Bytes the session's live edges bill now.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(super) fn used(&self) -> u64 {
		self.budget
			.as_ref()
			.map_or(0, |inner| inner.used.load(Ordering::Relaxed).max(0).unsigned_abs())
	}

	#[cfg(test)]
	pub(super) fn raw_used(&self) -> i64 {
		self.budget
			.as_ref()
			.map_or(0, |inner| inner.used.load(Ordering::Relaxed))
	}

	fn add(&self, n: u64) {
		if let Some(inner) = &self.budget {
			inner.used.fetch_add(n.cast_signed(), Ordering::Relaxed);
		}
	}

	fn sub(&self, n: u64) {
		if let Some(inner) = &self.budget {
			inner.used.fetch_sub(n.cast_signed(), Ordering::Relaxed);
		}
	}

	/// How far past its limit the session is, if it is.
	fn excess(&self) -> Option<u64> {
		let inner = self.budget.as_ref()?;
		let used = inner.used.load(Ordering::Relaxed).max(0).unsigned_abs();
		used.checked_sub(inner.limit).filter(|excess| *excess > 0)
	}

	/// Pay the session's excess with its floors' protection, then its live edges, each step
	/// lowest rank and oldest first and only once the last left nothing to shed:
	///
	/// 1. The frames readers took of tracks a handler refills, which cost no reader for good.
	/// 2. Every frame of the edges nobody reads on tracks nothing refills.
	/// 3. The frames readers took of those tracks.
	/// 4. Every frame of any edge.
	///
	/// A taken step visits only the edges a reader took a frame of since a reclaim last visited
	/// them. A whole-edge step aborts a copy still receiving a frame, and the edge then leaves
	/// the order until it grows again. `writer`'s edge, being written, instead sheds its older
	/// frames in its turn and stays queued.
	///
	/// Takes track locks: call with none held.
	fn reclaim(&self, writer: &Track) {
		let Some(inner) = &self.budget else {
			return;
		};
		// Opened first, so it drops last: a shed's wakes go out once the lock is released,
		// since a woken task polled inline may settle a write here and reclaim again.
		let _hold = kio::hold();
		let _reclaiming = inner.reclaiming.lock().unwrap_or_else(PoisonError::into_inner);
		// Floors go first: giving up their protection costs no reader anything now.
		self.release_floors();
		self.shed_listed(inner, false);
		// The writer pays in its turn, or after every queued edge when it has no entry.
		let mut paid = self.shed_edges(inner, writer, Turn::Unread);
		self.shed_listed(inner, true);
		paid |= self.shed_edges(inner, writer, Turn::Owed);
		if !paid {
			writer.shed_own(self);
		}
	}

	/// Shed the taken frames of the listed tracks while the session is past its budget, only
	/// those a handler refills unless `all`.
	fn shed_listed(&self, inner: &EdgesInner, all: bool) {
		while self.excess().is_some() {
			let track = {
				let mut taken = inner.taken.lock().unwrap_or_else(PoisonError::into_inner);
				let Some(first) = taken.first_entry().filter(|first| all || !first.key().0) else {
					break;
				};
				let Some(track) = first.remove().upgrade() else {
					continue;
				};
				// Unlisted before the shed, so a frame a reader takes during it lists the
				// track again.
				*track.listed.lock().unwrap_or_else(PoisonError::into_inner) = None;
				track.taken.store(false, Ordering::SeqCst);
				track
			};
			track.shed_taken();
		}
	}

	/// Shed the edges of `turn` in order while the session is past its budget, returning
	/// whether `writer`'s was among them.
	fn shed_edges(&self, inner: &EdgesInner, writer: &Track, turn: Turn) -> bool {
		let mut paid = false;
		// Each step resumes after the last key, so an entry is visited once. The pass covers
		// only the edges that last moved before it started: one a publisher moves meanwhile
		// sorts after its own, so publishing faster than this pass could otherwise keep it, and
		// the lock, going, or use up its visits on empty new groups. Visits are also bounded by
		// the entries present now, since a rerank requeues an edge at its old age.
		let (mut offers, start) = {
			let order = inner.order.lock().unwrap_or_else(PoisonError::into_inner);
			(order.len(), inner.moves.load(Ordering::Relaxed))
		};
		#[cfg(test)]
		if let Some(hook) = inner.started.lock().unwrap().take() {
			hook();
		}
		let mut from = Bound::Included(EdgeKey {
			turn,
			rank: i64::MIN,
			seq: 0,
		});
		while offers > 0
			&& self.excess().is_some()
			&& let Some((key, track, moves)) = self.next(from)
			&& key.turn == turn
		{
			// Moved since the pass started, as has every later edge at its rank.
			if key.seq >= start {
				from = Bound::Included(EdgeKey {
					rank: key.rank + 1,
					seq: 0,
					..key
				});
				continue;
			}
			offers -= 1;
			from = Bound::Excluded(key);
			// Nothing tells the order as a handler or a reader of the group alone comes, so an
			// edge is moved out of the unread ones here, once each time it is queued.
			if turn == Turn::Unread && track.is_read(moves) {
				self.queue_as(&track, Turn::Owed);
				continue;
			}
			if std::ptr::eq(Arc::as_ptr(&track), writer) {
				paid = true;
				writer.shed_own(self);
				continue;
			}
			let Some(state) = track.track() else {
				continue;
			};
			let Ok(mut state) = state.write() else {
				continue;
			};
			// Unqueued before the shed, so whatever the edge bills after it queues it again.
			inner.order.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
			track.queued.store(false, Ordering::Relaxed);
			state.shed_edge_all(moves);
		}
		paid
	}

	/// List `track` as having taken frames to shed, or with `again`, move its entry to its
	/// current rank and age if it has one. Its `taken` flag changes only here, with the entry,
	/// so the two always agree. Drops the entries of tracks gone since once they clearly
	/// outnumber the live ones, as [`Self::queue`] does.
	fn list(&self, track: &Arc<Track>, again: bool) {
		let Some(inner) = &self.budget else {
			return;
		};
		let mut taken = inner.taken.lock().unwrap_or_else(PoisonError::into_inner);
		let mut listed = track.listed.lock().unwrap_or_else(PoisonError::into_inner);
		match (*listed, again) {
			(Some(key), true) => {
				taken.remove(&key);
			}
			(None, false) => {}
			_ => return,
		}
		let EdgeKey { rank, seq, .. } = track.key();
		let key = (!track.refill.any(), rank, seq, track.id);
		taken.insert(key, Arc::downgrade(track));
		*listed = Some(key);
		track.taken.store(true, Ordering::SeqCst);
		drop(listed);
		if taken.len() > 2 * inner.tracks.load(Ordering::Relaxed) + EDGE_SLACK {
			taken.retain(|_, track| track.strong_count() > 0);
		}
	}

	/// The first current entry in the order from `from` on, dropping the stale ones before it.
	fn next(&self, mut from: Bound<EdgeKey>) -> Option<(EdgeKey, Arc<Track>, u64)> {
		let inner = self.budget.as_ref()?;
		let mut order = inner.order.lock().unwrap_or_else(PoisonError::into_inner);
		loop {
			let (key, (weak, moves)) = order.range((from, Bound::Unbounded)).next()?;
			let (key, moves) = (*key, *moves);
			match weak.upgrade().filter(|track| track.queued_at(key, moves)) {
				Some(track) => return Some((key, track, moves)),
				None => {
					order.remove(&key);
					from = Bound::Excluded(key);
				}
			}
		}
	}

	/// Queue `track`'s live edge at its rank and last move, replacing nothing: an entry it
	/// left at another rank or move turns stale.
	fn queue(&self, track: &Arc<Track>) {
		self.queue_as(track, track.turn());
	}

	/// [`Self::queue`] in `turn`, which turns an entry in the other stale.
	fn queue_as(&self, track: &Arc<Track>, turn: Turn) {
		let Some(inner) = &self.budget else {
			return;
		};
		let mut order = inner.order.lock().unwrap_or_else(PoisonError::into_inner);
		// Read under the lock a move updates them under, so the two always match.
		let moves = track.moves.load(Ordering::Relaxed);
		track.unread.store(turn == Turn::Unread, Ordering::Relaxed);
		let key = track.key();
		order.insert(key, (Arc::downgrade(track), moves));
		// Each move or rank change leaves its track's earlier entry behind: drop those once
		// they clearly outnumber the current ones, which costs a constant per change.
		if order.len() > 2 * inner.tracks.load(Ordering::Relaxed) + EDGE_SLACK {
			order.retain(|key, (track, moves)| track.upgrade().is_some_and(|track| track.queued_at(*key, *moves)));
		}
		drop(order);
		// A listed edge with taken frames moves with it, so they pay in its new turn.
		if track.taken.load(Ordering::SeqCst) {
			self.list(track, true);
		}
	}

	/// Move `track`'s live edge to a newer group, queued as the session's newest.
	fn moved(&self, track: &Arc<Track>) {
		let Some(inner) = &self.budget else {
			track.moves.fetch_add(1, Ordering::Relaxed);
			return;
		};
		// Under the order's lock, so a concurrent queue never pairs this move with the last one's
		// age, or overwrites this entry with the last move's.
		let order = inner.order.lock().unwrap_or_else(PoisonError::into_inner);
		track
			.seq
			.store(inner.moves.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
		track.moves.fetch_add(1, Ordering::Relaxed);
		drop(order);
		self.unlist(track);
		self.queue(track);
	}

	/// Drop `track`'s listing, if it has one: the edge whose readers took frames left it.
	fn unlist(&self, track: &Arc<Track>) {
		let Some(inner) = &self.budget else {
			return;
		};
		if !track.taken.load(Ordering::SeqCst) {
			return;
		}
		let mut taken = inner.taken.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(key) = track.listed.lock().unwrap_or_else(PoisonError::into_inner).take() {
			taken.remove(&key);
		}
		track.taken.store(false, Ordering::SeqCst);
	}
}

impl std::fmt::Debug for Edges {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match &self.budget {
			Some(inner) => f
				.debug_struct("Edges")
				.field("used", &inner.used.load(Ordering::Relaxed))
				.field("limit", &inner.limit)
				.finish(),
			None => f.debug_struct("Edges").finish_non_exhaustive(),
		}
	}
}

/// Tells a group's session when its readers take frames it still holds, while the copy is
/// itself the live edge, so a reclaim past the session's budget visits only edges with taken
/// frames: a sibling that bills the edge from outside its slot is never visited.
pub(super) struct Report {
	track: Arc<Track>,
	footprint: Arc<Footprint>,
}

impl Report {
	pub(super) fn update(&self, change: impl FnOnce(&mut Window)) {
		self.footprint.update_window(&self.track, change);
	}

	/// Count the copy's unread window as pinned.
	pub(super) fn open(&self) {
		self.footprint.window.get_or_init(Default::default);
	}

	/// A reader took a frame the group still holds.
	pub(super) fn took(&self) {
		if self.track.edges.bounded() && self.footprint.slot() {
			self.track.took();
		}
	}

	/// The group's inflated copy grew, which a sibling that is the live edge shares. A copy that
	/// is itself the edge reports it through [`Self::took`] instead, as its readers' progress
	/// decides whether it has anything to shed.
	pub(super) fn decoded(&self) {
		if !self.footprint.slot() {
			self.track.took();
		}
	}
}

/// Gross bytes a track writes before a frame write settles its eviction debt itself,
/// so a track appending frames to open groups (never inserting another group) still
/// pays. Coarse: the cost is one track-state lock per threshold crossing.
pub(super) const WRITE_CHARGE_THRESHOLD: u64 = 256 * 1024;

/// Maximum cadence for write-driven expiry scans, in the pool's coarse ticks.
///
/// Byte debt settles only after enough data accumulates, but expiry is a time
/// policy and must also run for low-bitrate tracks. Limiting that extra track lock
/// to once per second keeps the write hot path cheap while a bounded scan drains
/// stale backlogs steadily.
const EXPIRY_SCAN_TICKS: u64 = 1000 / TICK_MS;

/// A track account's identity, unique within the process: each one made, the default
/// included, takes the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Id(u64);

impl Default for Id {
	fn default() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		Self(NEXT.fetch_add(1, Ordering::Relaxed))
	}
}

/// One track's account against the [`Pool`], shared with every group it creates.
///
/// Groups charge their bytes here (through a [`Charge`]) rather than straight into the
/// pool, so the track can drain what its own groups wrote into eviction debt and pay it
/// off by evicting them. The link back to the track is a [`kio::Weak`] because the track
/// owns its cached groups and each of those owns this account: anything stronger would
/// make a track's cache immortal.
///
/// The default account is detached: an unbounded pool and no track, so every operation
/// is a no-op.
#[derive(Default)]
pub(super) struct Track {
	pub(super) produced: crate::stats::Produced,
	pool: Pool,

	// Gross bytes charged by this track's groups (payload plus overhead), never
	// decremented here: the track swaps it out as it accrues debt.
	written: AtomicU64,
	// Advisory only: demoted bytes in the access mean and whether eviction reached flights.
	cold: AtomicU64,
	flight_pressure: AtomicBool,

	// Earliest coarse tick when a frame write may run another expiry scan.
	next_expiry: AtomicU64,

	// Rotating position of the expiry scan over the track's eviction order.
	expiry_cursor: AtomicUsize,

	// Only a cached copy has groups to reclaim. A front charges its readers directly.
	state: Option<kio::Weak<TrackState>>,

	// What keys this account in the pool's deadlines, sweep registry, and edge lists.
	id: Id,
	// Whether this account is in the pool's sweep registry: not when the pool had neither a
	// capacity nor an expiry as the track opened (nothing is registered) or for the
	// detached default account.
	swept: bool,

	// The track's reads parked on their drift budget. Here because this account is the
	// link every group's frame writes already follow back to the track.
	wakes: expiry::Wakes,

	// Here rather than on the track state so a frame write advances it without the track
	// lock, and wakes only the readers following it.
	largest: kio::Shared<Largest>,

	// Whether the track ever declared an end, set under the track lock and never cleared,
	// so a reader looking for one skips that lock until there is one to read.
	declared: AtomicBool,

	// A failed successor can restart the clock below it without taking the track's write lock.
	loosened: Mutex<Changes>,
	expiry: Mutex<ExpiryChanges>,

	// What the frames this track's groups are still receiving may allocate up front,
	// shared with every track minted from the same origin handle.
	frames: super::frame::Budget,

	// What the session ingesting this track may keep of its tracks' live edges, which this
	// track's undemoted groups bill.
	edges: Edges,
	// How many times the live edge moved to a newer group, naming its entry in `edges`.
	moves: AtomicU64,
	// The session's count of edge moves when this live edge last moved, its age in `edges`.
	seq: AtomicU64,
	// The most urgent priority a subscriber asks with, `i8::MIN` while none does, and the
	// publisher's: the track's rank in `edges`, as delivery ranks it.
	subscriber: AtomicI8,
	publisher: AtomicI8,
	// Whether any subscriber asks for the track, whatever its priority.
	subscribed: AtomicBool,
	// Whether the live edge's entry in its session's order is [`Turn::Unread`], changed only
	// under the order's lock.
	unread: AtomicBool,
	// Whether the live edge has an entry in its session's order, so one that a reclaim shed
	// queues again once it grows.
	queued: AtomicBool,
	// Whether the session lists this track among its edges with taken frames, so a reader
	// lists it once. Changed only under that list's lock, with `listed`.
	taken: AtomicBool,
	// Where the session lists this track among its edges with taken frames, if it does.
	// Changed only under that list's lock.
	listed: Mutex<Option<TakenKey>>,

	// What this track's readers' records and tail ledgers bill, and the eviction debt the
	// track could not pay itself, which those readers pay; see [`Reader`].
	readers: Readers,

	// What the track's cursors admit, which a group's paced writer asks without the track
	// lock.
	admits: track::Admits,

	// The spans the track's groups hold, which a group's frame writes and end check and raise
	// without the track lock.
	spans: Mutex<track::Spans>,

	// What the track's fill handlers bring back once shed, kept by the track's fills.
	refill: Arc<Refill>,

	// The relays the track comes through, on a copy a session feeds.
	pub(super) via: super::via::Slot,
}

/// What a track's fill handlers bring back once the cache sheds it, read without the track lock.
#[derive(Default)]
pub(super) struct Refill {
	any: AtomicBool,
	partial: AtomicBool,
}

impl Refill {
	/// Record whether `any` handler serves the track's fills, and one of them `partial` groups.
	pub(super) fn set(&self, any: bool, partial: bool) {
		self.any.store(any, Ordering::Relaxed);
		self.partial.store(partial, Ordering::Relaxed);
	}

	/// Whether a handler fetches a shed group again, as a relay's does from its upstream.
	fn any(&self) -> bool {
		self.any.load(Ordering::Relaxed)
	}
}

/// What a track's readers bill for their records, and the debt they owe.
#[derive(Default)]
struct Readers {
	bytes: AtomicU64,
	debt: AtomicU64,
}

/// The greatest location a track has written or its source reported, followed by the track
/// handles' `largest`: each new group at its head, then each frame written to it.
#[derive(Default)]
struct Largest {
	position: Option<Position>,
	reported: Option<Position>,
	status: LargestGroup,
	// The track ended, so no newer position can follow.
	ended: bool,
}

#[derive(Default, PartialEq, Eq)]
enum LargestGroup {
	// An aborted copy stays open, since the group can be recreated or fetched.
	#[default]
	Open,
	Finished,
	Skipped,
}

impl Largest {
	fn advance(&mut self, position: Position) {
		// A later report about a skipped group cannot reopen it.
		if self.status != LargestGroup::Skipped || self.position.is_none_or(|current| current.group != position.group) {
			self.status = LargestGroup::Open;
		}
		self.position = Some(position);
	}
}

/// Recent changes that can undo a ranked verdict or a fill's expiry. Keep a small batch inline
/// so a relay can receive several streams between picks without storing a log per reader.
/// A reader further behind simply judges its backlog again.
#[derive(Clone, Copy)]
pub(super) struct Changes<const N: usize = 8> {
	pub(super) count: usize,
	pub(super) keys: [u64; N],
}

impl<const N: usize> Default for Changes<N> {
	fn default() -> Self {
		Self { count: 0, keys: [0; N] }
	}
}

impl<const N: usize> Changes<N> {
	fn push(&mut self, key: u64) {
		self.keys[self.count % N] = key;
		self.count = self.count.wrapping_add(1);
	}
}

// Expiry also depends on ends and departure records. Keep these out of ranked seeks.
#[derive(Default)]
struct ExpiryChanges {
	recent: Changes<64>,
	waiters: kio::WaiterList,
	// Only coalesce writes that no reader has observed yet.
	pending: Option<u64>,
}

impl Track {
	/// Raise the track's largest location to `position`, waking only its own waiters.
	pub(super) fn advance_largest(&self, position: Position) {
		let mut largest = self.largest.lock();
		if largest.position.is_none_or(|current| position > current) {
			largest.advance(position);
		}
	}

	/// Group `key` holds every frame it will have: a whole copy finished. A group name
	/// fixes its content, so no legal write raises the largest past it.
	pub(super) fn finish_largest(&self, key: u64) {
		let mut largest = self.largest.lock();
		if largest.status == LargestGroup::Open && largest.position.is_some_and(|position| position.group == key) {
			largest.status = LargestGroup::Finished;
		}
	}

	/// Permanently settle a skipped largest group while keeping Largest Ended clear on the wire.
	pub(super) fn skip_largest(&self, groups: &std::ops::Range<u64>) {
		let mut largest = self.largest.lock();
		if largest.status == LargestGroup::Open
			&& largest
				.position
				.is_some_and(|position| groups.contains(&position.group))
		{
			largest.status = LargestGroup::Skipped;
		}
	}

	/// The greatest location written or reported, without waiting.
	pub(super) fn largest(&self) -> Option<Position> {
		self.largest.read().position
	}

	/// The source's greatest reported frame position, independent of cached writes.
	pub(super) fn reported_largest(&self) -> Option<Position> {
		self.largest.read().reported
	}

	/// Whether the largest group's content may still grow.
	pub(super) fn largest_open(&self) -> bool {
		let largest = self.largest.read();
		largest.position.is_some() && largest.status == LargestGroup::Open
	}

	/// Whether `position` is the largest and its group ended there; see [`Self::finish_largest`].
	pub(super) fn largest_finished(&self, position: Position) -> bool {
		let largest = self.largest.read();
		largest.position == Some(position) && largest.status == LargestGroup::Finished
	}

	/// The source reported `position` as its largest, its group ended there when `finished`.
	/// Returns whether that raised [`Self::reported_largest`] to another group.
	pub(super) fn report_largest(&self, position: Position, finished: bool, skipped: bool) -> bool {
		let mut largest = self.largest.lock();
		let raised = largest.reported.is_none_or(|reported| position.group > reported.group);
		largest.reported = largest.reported.max(Some(position));
		if largest.position.is_none_or(|current| position > current) {
			largest.advance(position);
		}
		if largest.position == Some(position) && largest.status == LargestGroup::Open {
			if skipped {
				largest.status = LargestGroup::Skipped;
			} else if finished {
				largest.status = LargestGroup::Finished;
			}
		}
		raised
	}

	/// End the largest stream once the track ends: no newer frame can follow.
	pub(super) fn end_largest(&self) {
		self.largest.lock().ended = true;
	}

	/// Poll for a largest location within `bounds` newer than `seen`, recording it there.
	/// `None` once the track ended with nothing newer.
	pub(super) fn poll_largest(
		&self,
		seen: &mut Option<Position>,
		bounds: track::Bounds,
		waiter: &kio::Waiter,
	) -> Poll<Option<Position>> {
		let newer = |largest: &Largest| {
			largest
				.position
				.filter(|position| bounds.contains(position.group) && seen.is_none_or(|seen| *position > seen))
		};
		let largest = ready!(
			self.largest
				.poll(waiter, |largest| match newer(largest).is_some() || largest.ended {
					true => Poll::Ready(()),
					false => Poll::Pending,
				})
		);
		let next = newer(&largest);
		if next.is_some() {
			*seen = next;
		}
		Poll::Ready(next)
	}

	/// The largest frame within `bounds` newer than `seen` without waiting, recording it there.
	pub(super) fn take_largest(&self, seen: &mut Option<Position>, bounds: track::Bounds) -> Option<Position> {
		let next = self
			.largest
			.read()
			.position
			.filter(|position| bounds.contains(position.group) && seen.is_none_or(|seen| *position > seen));
		if next.is_some() {
			*seen = next;
		}
		next
	}

	/// A logical track has no groups, edges or expiry work to register with the pool.
	pub(super) fn routed(pool: Pool) -> Arc<Self> {
		Self::unregistered(pool, Default::default(), Edges::default())
	}

	/// A standalone account for tests and benchmarks.
	#[cfg(any(test, all(feature = "async", feature = "_fuzz")))]
	pub(super) fn new(
		pool: Pool,
		frames: super::frame::Budget,
		edges: Edges,
		state: kio::Weak<TrackState>,
	) -> Arc<Self> {
		let mut track = Self::unregistered(pool, frames, edges);
		track.attach(state);
		track
	}

	/// Allocate the account before the channel it will point back to exists.
	pub(super) fn unregistered(pool: Pool, frames: super::frame::Budget, edges: Edges) -> Arc<Self> {
		if let Some(inner) = &edges.budget {
			inner.tracks.fetch_add(1, Ordering::Relaxed);
		}
		Arc::new(Self {
			pool,
			frames,
			edges,
			moves: AtomicU64::new(0),
			loosened: Mutex::default(),
			expiry: Mutex::default(),
			seq: AtomicU64::new(0),
			subscriber: AtomicI8::new(i8::MIN),
			publisher: AtomicI8::new(0),
			subscribed: AtomicBool::new(false),
			unread: AtomicBool::new(false),
			queued: AtomicBool::new(false),
			taken: AtomicBool::new(false),
			listed: Mutex::default(),
			written: AtomicU64::new(0),
			cold: AtomicU64::new(0),
			flight_pressure: AtomicBool::new(false),
			next_expiry: AtomicU64::new(0),
			expiry_cursor: AtomicUsize::new(0),
			state: None,
			id: Id::default(),
			swept: false,
			wakes: Default::default(),
			largest: Default::default(),
			produced: Default::default(),
			declared: AtomicBool::new(false),
			readers: Readers::default(),
			admits: track::Admits::default(),
			spans: Mutex::default(),
			refill: Arc::default(),
			via: Default::default(),
		})
	}

	/// Install the back link before the sweep registry can reach the account.
	pub(super) fn attach(self: &mut Arc<Self>, state: kio::Weak<TrackState>) {
		let track = Arc::get_mut(self).expect("a new account is unshared");
		track.state = Some(state);
		// A capacity can shrink under an idle track, which `Pool::resize` then reaches here.
		track.swept = track.pool.expiry().is_some() || track.pool.capacity().is_some();
		if self.swept {
			self.pool.register(self);
		}
	}

	/// What the track's cursors admit.
	pub(super) fn admits(&self) -> &track::Admits {
		&self.admits
	}

	/// The spans the track's groups hold, locked: after the track lock, before any group's.
	pub(super) fn spans(&self) -> MutexGuard<'_, track::Spans> {
		self.spans.lock().unwrap_or_else(PoisonError::into_inner)
	}

	#[cfg(test)]
	pub(super) fn spans_locked(&self) -> bool {
		self.spans.try_lock().is_err()
	}

	/// What the track's fills keep up to date as their handlers come and go.
	pub(super) fn refill(&self) -> Arc<Refill> {
		self.refill.clone()
	}

	/// Whether a fill handler can refly part of a live group: an origin's own, or a relay's
	/// over a wire that asks for part of one. What the cache sheds of one is then a performance
	/// choice, which it makes more freely.
	pub(super) fn reflyable(&self) -> bool {
		self.refill.partial.load(Ordering::Relaxed)
	}

	/// Leave room for one unsettled batch of writes and the double debt a stale track
	/// accrues. Cold history can pay first, unless recent payments had to skip it.
	pub(super) fn flight_window(&self, window: u64) -> u64 {
		let spare = self.pool.target().saturating_sub(self.pool.used());
		if spare >= window || self.flight_pressure.load(Ordering::Relaxed) {
			return window.min(spare);
		}
		let cold = self.cold.load(Ordering::Relaxed);
		window.min(spare.saturating_add((cold / 2).saturating_sub(WRITE_CHARGE_THRESHOLD)))
	}

	/// A hint for read-ahead only. Eviction always judges the actual candidates again.
	pub(super) fn flight_pressure(&self, reached: bool) {
		self.flight_pressure.store(reached, Ordering::Relaxed);
	}

	/// The pool this track caches into.
	pub(super) fn pool(&self) -> &Pool {
		&self.pool
	}

	/// What this track's frames may allocate up front.
	pub(super) fn frames(&self) -> &super::frame::Budget {
		&self.frames
	}

	/// Read retained history even after the last producer closed the track.
	pub(super) fn read_track<R>(&self, read: impl FnOnce(&TrackState) -> R) -> Option<R> {
		self.state.as_ref()?.read(read)
	}

	/// The track holding this account's groups, while it is still open.
	pub(super) fn track(&self) -> Option<kio::Producer<TrackState>> {
		self.state.as_ref()?.upgrade()
	}

	/// This account's process-unique number, which names its track in diagnostics.
	pub(super) fn id(&self) -> u64 {
		self.id.0
	}

	/// How much recent history the track keeps past pressure as a floor behind its live edge,
	/// zero for none: the pool's for a track that entered on a local link, none for a copy.
	pub(super) fn floor(&self) -> Duration {
		match self.edges.link {
			Link::Local => self.pool.floor(),
			Link::Peer | Link::Upstream => Duration::ZERO,
		}
	}

	/// Admit `size` bytes more to the track's floor: always while its session has no budget, in
	/// which case the pool decides what fits ([`Pool::floors_fit`]), and otherwise only while
	/// they fit that budget, so a floor never costs a live edge. Lists the track for a reclaim
	/// past the budget to release its floor.
	pub(super) fn floor_admit(self: &Arc<Self>, size: u64, listed: bool) -> bool {
		if !self.edges.room(size) {
			return false;
		}
		if !listed {
			self.edges.floored(self);
		}
		true
	}

	/// Whether the track's floor is spared now: always within its session's budget, and
	/// otherwise only while the pool's unbudgeted floors fit its capacity.
	pub(super) fn floor_kept(&self) -> bool {
		self.edges.bounded() || self.pool.floors_fit()
	}

	/// Give up the track's floor, its session past its budget. Takes the track lock: call
	/// with none held.
	fn release_floor(&self) {
		if let Some(state) = self.track()
			&& let Ok(mut state) = state.write()
		{
			state.release_floor();
		}
	}

	/// The live edge moved to a newer group: queue it as its session's newest. Called under
	/// the track lock, which orders the moves.
	pub(super) fn edge_moved(self: &Arc<Self>) {
		self.queued.store(true, Ordering::Relaxed);
		self.edges.moved(self);
	}

	/// The live edge billed more: queue it again, at the age it had, if a reclaim took its
	/// entry.
	fn edge_grew(self: &Arc<Self>) {
		if self.edges.bounded() && !self.queued.swap(true, Ordering::Relaxed) {
			self.edges.queue(self);
		}
	}

	/// The most urgent priority the track's subscribers ask with now, `None` with none.
	pub(super) fn set_subscriber(self: &Arc<Self>, priority: Option<i8>) {
		self.subscribed.store(priority.is_some(), Ordering::Relaxed);
		self.rerank(&self.subscriber, priority.unwrap_or(i8::MIN));
	}

	/// The publisher's priority for the track.
	pub(super) fn set_publisher(self: &Arc<Self>, priority: i8) {
		self.rerank(&self.publisher, priority);
	}

	/// Store one half of the rank, moving the live edge to its new place in the session's
	/// order if it has one. Queued even if a reclaim took its entry: an edge with nothing
	/// left to shed costs that reclaim one look.
	fn rerank(self: &Arc<Self>, half: &AtomicI8, priority: i8) {
		if half.swap(priority, Ordering::Relaxed) != priority && self.moves.load(Ordering::Relaxed) > 0 {
			self.edges.queue(self);
		}
	}

	/// The track's rank among its session's live edges, packed as delivery ranks its
	/// subscription (the subscriber's priority always dominates the publisher's): higher
	/// pays later.
	fn rank(&self) -> i64 {
		i64::from(self.subscriber.load(Ordering::Relaxed)) * 256 + i64::from(self.publisher.load(Ordering::Relaxed))
	}

	/// The turn the live edge queues in, as far as the track tells: [`Self::is_read`] also
	/// asks the edge itself.
	fn turn(&self) -> Turn {
		match self.refill.any() || self.subscribed.load(Ordering::Relaxed) {
			true => Turn::Owed,
			false => Turn::Unread,
		}
	}

	/// Where the live edge sits in its session's order, in the turn it was last queued in.
	fn key(&self) -> EdgeKey {
		EdgeKey {
			turn: match self.unread.load(Ordering::Relaxed) {
				true => Turn::Unread,
				false => Turn::Owed,
			},
			rank: self.rank(),
			seq: self.seq.load(Ordering::Relaxed),
		}
	}

	/// Whether the live edge still sits at `key` after its `moves`th move.
	fn queued_at(&self, key: EdgeKey, moves: u64) -> bool {
		self.edge_is(moves) && self.key() == key
	}

	/// Whether a handler refills the track, or a reader follows it or holds the live edge its
	/// `moves`th move queued. Takes the track lock: call with none held.
	fn is_read(&self, moves: u64) -> bool {
		self.turn() == Turn::Owed
			|| self
				.track()
				.is_some_and(|state| state.read().edge_copies(moves).any(group::Handle::owed))
	}

	/// Pay the session's excess with this track's own live edge, being written: its older
	/// frames, keeping the newest of an open group.
	fn shed_own(&self, edges: &Edges) {
		let Some(excess) = edges.excess() else {
			return;
		};
		let Some(state) = self.track() else {
			return;
		};
		let Ok(mut state) = state.write() else {
			return;
		};
		state.shed_edge(excess);
	}

	/// A reader took a frame the live edge still holds: list the track with its session, once
	/// until a reclaim visits it or the edge moves.
	fn took(self: &Arc<Self>) {
		// SeqCst pairs with the fence in `shed_taken`: either this sees the track unlisted,
		// or that shed sees the reader's progress.
		if !self.taken.load(Ordering::SeqCst) {
			self.edges.list(self, false);
		}
	}

	/// Shed the frames readers took of this track's live edge, which a reclaim unlisted first.
	fn shed_taken(&self) {
		std::sync::atomic::fence(Ordering::SeqCst);
		let Some(state) = self.track() else {
			return;
		};
		let Ok(mut state) = state.write() else {
			return;
		};
		state.shed_edge_taken(self.moves.load(Ordering::Relaxed));
	}

	/// Whether the session lists this track as having taken frames to shed.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn listed(&self) -> bool {
		self.taken.load(Ordering::SeqCst)
	}

	/// How many times the live edge moved.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn moves(&self) -> u64 {
		self.moves.load(Ordering::Relaxed)
	}

	/// Whether the live edge is still the one its `moves`th move queued.
	pub(super) fn edge_is(&self, moves: u64) -> bool {
		self.moves.load(Ordering::Relaxed) == moves
	}

	/// Remember a key whose arrival, failure, end or removal can move a verdict judged on it or
	/// below it.
	pub(super) fn record_change(&self, key: u64) {
		let mut expiry = self.expiry.lock().unwrap_or_else(PoisonError::into_inner);
		if expiry.pending == Some(key) {
			return;
		}
		expiry.pending = Some(key);
		expiry.recent.push(key);
		let mut wake = expiry.waiters.take();
		drop(expiry);
		wake.wake();
	}

	/// Invalidate all expiry stretches after replacing track metadata or tearing down.
	pub(super) fn record_reset(&self) {
		let mut expiry = self.expiry.lock().unwrap_or_else(PoisonError::into_inner);
		expiry.pending = None;
		expiry.recent.count = expiry.recent.count.wrapping_add(expiry.recent.keys.len() + 1);
		let mut wake = expiry.waiters.take();
		drop(expiry);
		wake.wake();
	}

	/// Subscribe and snapshot atomically so no change slips between the two.
	pub(super) fn watch_changes(&self, waiter: &kio::Waiter) -> Changes<64> {
		let mut expiry = self.expiry.lock().unwrap_or_else(PoisonError::into_inner);
		waiter.register(&mut expiry.waiters);
		expiry.pending = None;
		expiry.recent
	}

	/// A ranked verdict can become fresh again.
	pub(super) fn group_loosened(&self, key: u64) {
		self.loosened.lock().unwrap_or_else(PoisonError::into_inner).push(key);
	}

	/// Snapshot before judging, never holding this lock while consulting a group.
	pub(super) fn changes(&self) -> Changes {
		*self.loosened.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The track's reads parked on their drift budget.
	pub(super) fn wakes(&self) -> &expiry::Wakes {
		&self.wakes
	}

	/// The track declared an end. Called under the track lock.
	pub(super) fn declare_end(&self) {
		self.declared.store(true, Ordering::Release);
	}

	/// Whether the track ever declared an end, so the end may be worth the track lock.
	pub(super) fn end_declared(&self) -> bool {
		self.declared.load(Ordering::Acquire)
	}

	/// Park `waiter` until the pool's wall clock reaches `at`. While no driver collects the
	/// pool, nothing would release it, so `waiter` parks on the first collection instead.
	pub(super) fn watch_wall(self: &Arc<Self>, at: crate::clock::Instant, waiter: &kio::Waiter) {
		if !self.pool.watch_driven(waiter) {
			return;
		}
		if let Some(replaced) = self.wakes.watch_wall(at, waiter) {
			self.pool.schedule(at, replaced, self);
		}
	}

	/// Observe reader progress only for session budgets or reflyable windows: a writer that
	/// turns out to pace asks for [`Self::watch`] then.
	pub(super) fn report(self: &Arc<Self>, charge: &Charge, refly: bool) -> Option<Report> {
		if refly {
			charge.footprint.refly(self);
		} else {
			self.edges.budget.as_ref()?;
		}
		self.watch(charge)
	}

	/// Observe reader progress on `charge`'s copy, or `None` for one no account bills.
	pub(super) fn watch(self: &Arc<Self>, charge: &Charge) -> Option<Report> {
		charge.track.as_ref()?;
		Some(Report {
			track: self.clone(),
			footprint: charge.footprint.clone(),
		})
	}

	/// Charge a new group's fixed overhead, returning its [`Charge`].
	pub(super) fn charge(self: &Arc<Self>) -> Charge {
		self.pool.add(ENTRY_OVERHEAD);
		self.written.fetch_add(ENTRY_OVERHEAD, Ordering::Relaxed);
		let access = Arc::new(Access::new(self.pool.stamp(0)));
		Charge {
			track: Some(self.clone()),
			bytes: ENTRY_OVERHEAD,
			access,
			demoted: false,
			footprint: Arc::new(Footprint {
				content: AtomicU64::new(0),
				fixed: AtomicU64::new(ENTRY_OVERHEAD),
				slot: AtomicBool::new(false),
				window: OnceLock::new(),
			}),
			content: 0,
			whole: false,
			marks: AtomicU8::new(0),
		}
	}

	/// Open an empty bill against this account, for bookkeeping the track keeps beside its
	/// groups, such as its drop set.
	pub(super) fn extra(self: &Arc<Self>) -> Extra {
		Extra {
			track: Some(self.clone()),
			footprint: None,
			bytes: AtomicU64::new(0),
			state: AtomicU64::new(0),
		}
	}

	/// Open an empty bill against this account for one reader's record, or a subscription's
	/// tail ledger.
	pub(super) fn reader(self: &Arc<Self>) -> Reader {
		Reader {
			track: self.clone(),
			bytes: 0,
		}
	}

	/// Hand the part of `debt` this track could not pay to its readers, up to what their
	/// records and tails bill beyond what they already owe.
	pub(super) fn owe_readers(&self, debt: &mut u64) {
		let readers = &self.readers;
		let over = self.pool.records_over();
		let mut shifted = 0;
		let _ = readers.debt.try_update(Ordering::Relaxed, Ordering::Relaxed, |owed| {
			let billed = readers.bytes.load(Ordering::Relaxed);
			shifted = billed.min(over).saturating_sub(owed).min(*debt);
			(shifted > 0).then_some(owed + shifted)
		});
		*debt -= shifted;
	}

	/// Whether the pool has room for `bytes` more within its target; see [`Self::hold`].
	pub(super) fn fits(&self, bytes: u64) -> bool {
		self.pool.used().saturating_add(bytes) <= self.pool.target()
	}

	/// Bill `bytes` of a failed group's head while a hand-off holds it for a successor route.
	///
	/// Readers that stop polling can hold a hand-off indefinitely, so the head is billed
	/// like cached content and bounded the same way: `None` when it would take the pool past
	/// its target, and [`Pool::hold_head`] has the pool reclaim it like idle content.
	pub(super) fn hold(self: &Arc<Self>, bytes: u64) -> Option<Bill> {
		if !self.fits(bytes) {
			return None;
		}
		self.pool.add(bytes);
		Some(Bill {
			track: self.clone(),
			bytes,
			at: self.pool.now(),
		})
	}

	/// Take everything written since the last call, to be turned into eviction debt.
	pub(super) fn take_written(&self) -> u64 {
		self.written.swap(0, Ordering::Relaxed)
	}

	/// Settle eviction debt and expire idle groups from a frame write.
	///
	/// Called with no group lock held (locks are ordered track then group). Cheap
	/// until the byte or time gate crosses: relaxed atomics plus a coarse clock read
	/// when expiry is enabled. This is what makes a track that only appends frames to
	/// open groups, never inserting another group, still pay its debt and age its
	/// idle content out.
	///
	/// `now` is the coarse tick a cache access on this path just sampled (see
	/// [`Charge::add`]), reused so a frame write reads the clock once instead of
	/// twice. `None` leaves the gate to sample it, and only if it needs it.
	pub(super) fn settle(&self, now: Option<u64>) {
		self.settle_inner(now, false);
	}

	/// Settle eviction debt now if the pool is past its target, without waiting for the
	/// write threshold: a reader's record grows by runs, never by enough bytes to cross it.
	/// Takes the track lock: call with none held.
	pub(super) fn charge_over(&self) {
		if self.pool.excess().is_none() {
			return;
		}
		if let Some(copy) = &self.state {
			if let Some(state) = copy.upgrade()
				&& let Ok(mut state) = state.write()
			{
				state.charge_debt();
			}
		} else {
			// A front has no cold groups to evict. Its retained skips settle their own
			// bill, so pass only current pressure to its readers and carry no remainder.
			let written = self.take_written();
			self.pool.reclaim_held();
			if written > 0
				&& let Some(accrued) = self.pool.accrue(written)
			{
				let mut debt = accrued.min(self.pool.reclaimable());
				self.owe_readers(&mut debt);
			}
		}
	}

	/// Pay up to `share` bytes of the pool's excess with this track's stale whole groups,
	/// without waiting for a write. Returns what it freed. An ended track pays nothing: its
	/// channel no longer grants the lock, and the sweep expires what stale consumers still
	/// hold. Takes the track lock: call with none held.
	pub(super) fn reclaim(&self, share: u64) -> u64 {
		let Some(state) = self.track() else {
			return self.kept(|mut state| state.reclaim(share)).unwrap_or(0);
		};
		let Ok(mut state) = state.write() else {
			return 0;
		};
		state.reclaim(share)
	}

	/// Write an ended track its broadcast keeps for later lookups (see `TrackState::retained`),
	/// whose groups pay the pool's pressure as an open track's do, rather than outlast every
	/// budget until they expire.
	pub(super) fn kept<R>(&self, f: impl FnOnce(kio::Mut<'_, TrackState>) -> R) -> Option<R> {
		self.state
			.as_ref()?
			.write_any(|state| state.retained().then(|| f(state)))
			.flatten()
	}

	/// Settle from [`Pool::sweep`], dating activity and expiring every idle candidate.
	pub(super) fn sweep(&self) {
		self.settle_inner(None, true);
	}

	fn settle_inner(&self, now: Option<u64>, full: bool) {
		if self.edges.excess().is_some() {
			self.edges.reclaim(self);
		}
		let settle_debt = self.written.load(Ordering::Relaxed) >= WRITE_CHARGE_THRESHOLD;
		let scan_expiry = if full {
			self.pool.expiry().is_some()
		} else {
			self.expiry_due(now)
		};
		if !settle_debt && !scan_expiry {
			return;
		}
		// Counts as a producer while it lives, which is why `track::Producer` gates
		// its teardown on its own clone count rather than the state's.
		let Some(state) = self.track() else {
			// One kept for later lookups may still take fills, which pay their debt.
			if settle_debt {
				self.kept(|mut state| state.charge_debt());
			}
			// An ended track's channel is closed, but a stale consumer can still hold its
			// groups: the sweep expires them in place, or they would never go.
			if full
				&& scan_expiry
				&& let Some(state) = &self.state
			{
				state.read(|state| state.expire_closed(state.expiry_scan_drain()));
			}
			return;
		};
		let expiry = if scan_expiry {
			let state = state.read();
			let scan = if full {
				state.expiry_scan_drain()
			} else {
				state.expiry_scan()
			};
			state.expiry_mutation_due(scan).then_some(scan)
		} else {
			None
		};
		if !settle_debt && expiry.is_none() {
			return;
		}
		if let Ok(mut state) = state.write() {
			if settle_debt {
				state.charge_debt();
			}
			if let Some(scan) = expiry {
				state.evict_expired_scan(scan);
			}
		}
	}

	/// Claim the next rotating window in the track's eviction order.
	pub(super) fn next_expiry_scan(&self, width: usize) -> usize {
		self.expiry_cursor.fetch_add(width, Ordering::Relaxed)
	}

	/// Claim the next write-driven expiry scan when its time gate is due.
	fn expiry_due(&self, now: Option<u64>) -> bool {
		let expiry = self.pool.expiry_ticks();
		if expiry == u64::MAX {
			return false;
		}

		// Sampled here, below the gate: a pool with no expiry window returns above
		// without ever reading the clock, whether or not a caller had a tick.
		let now = now.unwrap_or_else(|| self.pool.now());
		let interval = expiry.clamp(1, EXPIRY_SCAN_TICKS);
		let deadline = now.saturating_add(interval);
		let next = self.next_expiry.load(Ordering::Relaxed);
		if now < next {
			return false;
		}

		self.next_expiry
			.compare_exchange(next, deadline, Ordering::Relaxed, Ordering::Relaxed)
			.is_ok()
	}
}

impl Drop for Track {
	fn drop(&mut self) {
		if let Some(inner) = &self.edges.budget {
			inner.tracks.fetch_sub(1, Ordering::Relaxed);
			inner
				.floors
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.remove(&self.id);
		}
		if self.swept {
			self.pool.unregister(self.id);
		}
		// Its deadline would otherwise linger in a shared pool until it came due.
		if let Some(at) = self.wakes.wall_armed() {
			self.pool.inner.wall.lock().due.remove(&(at, self.id));
		}
	}
}

/// A consumer's hold on cached groups of one track, which pressure eviction passes over until
/// this drops or the track ends.
///
/// Made by [`crate::track::Consumer::pin`]. It protects the groups only in this process's
/// cache, never on the relays upstream. Idle expiry still reclaims a pinned group nobody
/// touches for the pool's window, so a consumer pinning what it is about to read loses nothing
/// to it. Pinned bytes count toward [`Pool::pinned`] and the pool's pin budget
/// ([`Config::with_pins`]).
#[must_use = "dropping a pin releases it"]
pub struct Pin {
	track: Arc<Track>,
	id: u64,
}

impl Pin {
	pub(super) fn new(track: Arc<Track>, id: u64) -> Self {
		Self { track, id }
	}
}

impl Drop for Pin {
	fn drop(&mut self) {
		// An ended track takes no write: its groups go with their consumers, pins and all.
		if let Some(state) = self.track.track()
			&& let Ok(mut state) = state.write()
		{
			state.unpin(self.id);
		}
	}
}

impl std::fmt::Debug for Pin {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Pin").field("id", &self.id).finish_non_exhaustive()
	}
}

/// The bytes a held head of a failed group bills to its track's
/// pool, released on drop.
pub(super) struct Bill {
	track: Arc<Track>,
	bytes: u64,
	// The coarse tick it was billed at.
	at: u64,
}

impl Bill {
	/// Whether the pool's idle window passed since it was billed.
	pub(super) fn expired(&self) -> bool {
		let pool = &self.track.pool;
		pool.now().saturating_sub(self.at) >= pool.expiry_ticks()
	}
}

impl Drop for Bill {
	fn drop(&mut self) {
		self.track.pool.sub(self.bytes);
	}
}

/// The flag bit in a [`Footprint`]'s counts: set while its bytes are its track's live edge.
const EDGE: u64 = 1 << 63;
/// The flag bit in a [`Footprint`]'s content: set once its group finished.
const FINAL: u64 = 1 << 62;
/// The flag bit in a [`Footprint`]'s counts: set while a fill holds its group for a reader.
const HELD: u64 = 1 << 61;
/// The flag bit in a [`Footprint`]'s counts: set while a consumer [`Pin`] holds its group.
const PIN: u64 = 1 << 59;
/// The flag bit in a [`Footprint`]'s counts: set while its group is in its track's floor.
const FLOOR: u64 = 1 << 58;
/// The flag bit in a [`Footprint`]'s content: set for a copy whose shed frames a flight
/// brings back, so even its finished live edge is evictable by tier rather than pinned.
const REFLY: u64 = 1 << 57;
/// The byte count under a [`Footprint`]'s flags.
const BYTES: u64 = !(EDGE | FINAL | HELD | PIN | FLOOR | REFLY);

/// Why eviction passes over a cached group beside its being the live edge, which a group's
/// copies share through their [`Siblings`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
	/// A fill holds it for a reader: spared only while the holds fit.
	Held,
	/// A consumer [`Pin`] holds it.
	Pinned,
	/// It is in its track's floor.
	Floor,
}

impl Mark {
	pub(super) const ALL: [Self; 3] = [Self::Held, Self::Pinned, Self::Floor];

	/// Its bit in a set of marks.
	fn bit(self) -> u8 {
		match self {
			Self::Held => 1,
			Self::Pinned => 2,
			Self::Floor => 4,
		}
	}

	/// Its flag in a [`Footprint`]'s counts.
	fn flag(self) -> u64 {
		match self {
			Self::Held => HELD,
			Self::Pinned => PIN,
			Self::Floor => FLOOR,
		}
	}
}

/// Which of the [`Pool`]'s counters a byte counts in, if any.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
	/// A live edge's, a consumer pin's, or the floor of a session whose budget bounds it: no
	/// eviction reclaims it while its track lives.
	Pinned,
	/// The floor of a session with no budget, spared only while such floors fit.
	Floor,
	/// A group a fill holds for a reader, spared only while the holds fit.
	Held,
	/// Anything eviction may take.
	Free,
}

/// Which part of a group's bytes a [`Footprint`] count holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
	/// Its frames, which a live edge sheds as it grows.
	Content,
	/// Its entry overhead and codec state.
	Fixed,
}

impl Part {
	/// Which counter bytes of this part counted under `flags` fall in, for a track whose session
	/// has a budget when `bounded`: a live edge's fixed bytes and a whole one's content are
	/// pinned (unless a flight refills what it sheds), as are a consumer's pin and a budgeted
	/// floor, then an unbudgeted floor and a fill's hold, in that order. The pin budget counts pinned bytes apart (see
	/// [`Pool::count_pins`]).
	fn class(self, flags: u64, bounded: bool) -> Class {
		let edge = match self {
			Self::Content => flags & (EDGE | FINAL | REFLY) == EDGE | FINAL,
			Self::Fixed => flags & EDGE != 0,
		};
		let floor = flags & FLOOR != 0;
		if edge || flags & PIN != 0 || (floor && bounded) {
			Class::Pinned
		} else if floor {
			Class::Floor
		} else if flags & HELD != 0 {
			Class::Held
		} else {
			Class::Free
		}
	}

	/// Whether bytes of this part counted under `flags` bill the session's budget: a live
	/// edge's content, and every byte of a floor. A live edge's fixed costs never do: they
	/// scale with the tracks a session holds, which its stream credit bounds, and shedding can
	/// never free them. A floor's scale with its groups, so the budget bounds them.
	fn billed(self, flags: u64) -> bool {
		flags & FLOOR != 0 || (self == Self::Content && flags & EDGE != 0)
	}
}

/// Only the fastest reader advances the protected front. Serialize its progress with
/// appends, cursor churn and mark changes, so racing updates cannot publish stale deltas.
#[derive(Default)]
pub(super) struct Window {
	pub readers: usize,
	released: u64,
	pub written: u64,
	pub front: u64,
	billed: u64,
	// A hold or floating floor already counts these bytes until the window takes them.
	displaced: Option<Class>,
}

/// The bytes one cached group bills, across its [`Charge`] and the [`Extra`]s it hands out
/// (shared content, inflated copies, codec state), and whether they are its track's live
/// edge, which its session's [`Edges`] bill and the [`Pool`] pins.
///
/// Its content bills the session, and is pinned once its group finished: a live edge still
/// growing sheds its front under pool debt, all but the [`Window`] its fastest reader has yet
/// to take, while a whole one is what a new reader starts from. Its fixed costs, the [`ENTRY_OVERHEAD`] and codec state, are always pinned; see
/// [`Part`] for what else counts where.
///
/// Each count is one atomic holding its flags in its top bits (no group bills 2^57 bytes),
/// so a byte added while a flag flips is counted exactly once, by whichever came last.
#[derive(Default)]
pub(super) struct Footprint {
	content: AtomicU64,
	fixed: AtomicU64,
	// Whether this copy is itself its track's cached live edge, not billed for a sibling that
	// is. Atomic so a reader's progress can check it outside the group's lock.
	slot: AtomicBool,
	window: OnceLock<Box<Mutex<Window>>>,
}

impl Footprint {
	fn update_window(&self, track: &Track, change: impl FnOnce(&mut Window)) {
		let Some(window) = self.window.get() else { return };
		let mut window = window.lock().unwrap_or_else(PoisonError::into_inner);
		let was_reading = window.readers > 0;
		change(&mut window);
		if window.readers > 0 {
			window.released = 0;
		} else if was_reading {
			window.released = window.billed;
		}
		let content = self.content.load(Ordering::Relaxed);
		let class = Part::Content.class(content, track.edges.bounded());
		// Pacing prices slots conservatively. Only retained bytes can move between pool counters.
		let retained = content & BYTES;
		let bytes = if self.slot() && window.readers > 0 && class != Class::Pinned {
			window
				.written
				.saturating_sub(window.front)
				.min(super::pace::AHEAD)
				.min(retained)
		} else {
			0
		};
		let displaced = (bytes > 0 && class != Class::Free).then_some(class);
		if bytes != window.billed || displaced != window.displaced {
			if let Some(old) = window.displaced {
				track.pool.count(old, window.billed, true);
			}
			if let Some(new) = displaced {
				track.pool.count(new, bytes, false);
			}
			track
				.pool
				.count(Class::Pinned, bytes.abs_diff(window.billed), bytes > window.billed);
			window.billed = bytes;
			window.displaced = displaced;
		}
	}

	/// Whether this copy is itself its track's cached live edge.
	fn slot(&self) -> bool {
		self.slot.load(Ordering::Relaxed)
	}

	fn count(&self, part: Part) -> &AtomicU64 {
		match part {
			Part::Content => &self.content,
			Part::Fixed => &self.fixed,
		}
	}

	/// Count `n` bytes of `part` counted under `flags` in, or out of, the session and pool.
	fn tally(track: &Track, part: Part, flags: u64, n: u64, add: bool) {
		if part.billed(flags) {
			match add {
				true => track.edges.add(n),
				false => track.edges.sub(n),
			}
		}
		if flags & PIN != 0 {
			track.pool.count_pins(n, add);
		}
		track.pool.count(part.class(flags, track.edges.bounded()), n, add);
	}

	/// Count `n` more content bytes, returning whether they are the live edge's.
	fn add(&self, track: &Track, n: u64) -> bool {
		let prior = self.content.fetch_add(n, Ordering::Relaxed);
		Self::tally(track, Part::Content, prior, n, true);
		prior & EDGE != 0
	}

	/// Count `n` fewer content bytes, no more than it holds.
	fn sub(&self, track: &Track, n: u64) {
		let (prior, taken) = Self::take(&self.content, n);
		if taken > 0 {
			// Return displaced bytes before debiting the hold or floor they came from.
			self.update_window(track, |_| {});
			Self::tally(track, Part::Content, prior, taken, false);
		}
	}

	/// Count `n` more fixed bytes.
	fn add_fixed(&self, track: &Track, n: u64) {
		let prior = self.fixed.fetch_add(n, Ordering::Relaxed);
		Self::tally(track, Part::Fixed, prior, n, true);
	}

	/// Count `n` fewer fixed bytes, no more than it holds.
	fn sub_fixed(&self, track: &Track, n: u64) {
		let (prior, taken) = Self::take(&self.fixed, n);
		Self::tally(track, Part::Fixed, prior, taken, false);
	}

	/// The group finished, so its content no longer grows.
	fn finish(&self, track: &Track) {
		self.flag_part(track, Part::Content, FINAL, true);
		// Pinned whole now, so its unread window no longer counts apart.
		self.update_window(track, |_| {});
	}

	/// A flight refills what this copy sheds, so its content is pinned only within the unread window.
	fn refly(&self, track: &Track) {
		self.flag_part(track, Part::Content, REFLY, true);
		self.window.get_or_init(Default::default);
	}

	fn promote(&self, track: &Track) {
		self.flag(track, EDGE, true);
	}

	fn demote(&self, track: &Track) {
		self.flag(track, EDGE, false);
	}

	/// Count every byte as `mark` says, or stop.
	fn mark(&self, track: &Track, mark: Mark, on: bool) {
		self.flag(track, mark.flag(), on);
		self.update_window(track, |_| {});
	}

	/// Set or clear `flag` on both counts, moving their bytes between the session's edges and
	/// the pool's counters as they change.
	fn flag(&self, track: &Track, flag: u64, on: bool) {
		self.flag_part(track, Part::Content, flag, on);
		self.flag_part(track, Part::Fixed, flag, on);
	}

	fn flag_part(&self, track: &Track, part: Part, flag: u64, on: bool) {
		let prior = match on {
			true => self.count(part).fetch_or(flag, Ordering::Relaxed),
			false => self.count(part).fetch_and(!flag, Ordering::Relaxed),
		};
		let now = match on {
			true => prior | flag,
			false => prior & !flag,
		};
		let bytes = prior & BYTES;
		match (part.billed(prior), part.billed(now)) {
			(false, true) => track.edges.add(bytes),
			(true, false) => track.edges.sub(bytes),
			_ => {}
		}
		match (prior & PIN != 0, now & PIN != 0) {
			(false, true) => track.pool.count_pins(bytes, true),
			(true, false) => track.pool.count_pins(bytes, false),
			_ => {}
		}
		let bounded = track.edges.bounded();
		let (from, to) = (part.class(prior, bounded), part.class(now, bounded));
		if from != to {
			track.pool.count(from, bytes, false);
			track.pool.count(to, bytes, true);
		}
	}

	/// Take up to `n` from `count`, returning its prior value and what it took.
	fn take(count: &AtomicU64, n: u64) -> (u64, u64) {
		let take = |prior| n.min(prior & BYTES);
		let prior = count.update(Ordering::Relaxed, Ordering::Relaxed, |prior| prior - take(prior));
		(prior, take(prior))
	}
}

/// The [`Footprint`]s of every copy of one group that shares its content, which bill one
/// another's frames: a frame bills whichever copy wrote it first, and any copy may hold it.
///
/// So they bill the session together: while one copy is itself its track's cached live
/// edge, they all do, a copy that aborted included, since its frames may still be what the
/// live copy holds; once none is, none does. Once one finished the whole group, they are all
/// whole. While a fill holds one, a consumer pins one, or a floor keeps one, they all are, for
/// the same reason.
#[derive(Default)]
pub(super) struct Siblings(kio::Mutex<Vec<Sibling>>);

struct Sibling {
	track: Arc<Track>,
	footprint: Arc<Footprint>,
	// Whether this copy is itself the live edge, not billed for a sibling.
	edge: bool,
	// Whether this copy finished the whole group, not just a range a transport bound cut.
	whole: bool,
	// The [`Mark`]s on this copy itself, not on a sibling.
	marks: u8,
}

impl Siblings {
	#[cfg(feature = "_fuzz")]
	pub(super) fn heap(&self) -> usize {
		self.0.lock().capacity() * size_of::<Sibling>()
	}

	/// Record whether `charge`'s copy is itself the live edge, adding it if new, and bill
	/// every copy to match: after a copy joins, is promoted, leaves the cache, or is cleared.
	pub(super) fn update(&self, charge: &Charge) {
		let Some(track) = &charge.track else {
			return;
		};
		let mut siblings = self.0.lock();
		match siblings
			.iter_mut()
			.find(|sibling| Arc::ptr_eq(&sibling.footprint, &charge.footprint))
		{
			Some(sibling) => {
				sibling.edge = charge.footprint.slot();
				sibling.whole = charge.whole;
				sibling.marks = charge.marks();
			}
			None => siblings.push(Sibling {
				track: track.clone(),
				footprint: charge.footprint.clone(),
				edge: charge.footprint.slot(),
				whole: charge.whole,
				marks: charge.marks(),
			}),
		}
		Self::bill(&mut siblings);
	}

	/// Stop billing every copy to the session: one leaving the live edge, as its slot does,
	/// takes them all.
	pub(super) fn demote(&self) {
		let mut siblings = self.0.lock();
		for sibling in siblings.iter_mut() {
			sibling.edge = false;
		}
		Self::bill(&mut siblings);
	}

	/// Bill every copy while any is the live edge, pin every copy's content once any finished
	/// the whole group, and mark every copy as any is marked, since a copy's frames may be what
	/// that sibling holds. Forgets copies nothing bills any more.
	fn bill(siblings: &mut Vec<Sibling>) {
		siblings.retain(|sibling| Arc::strong_count(&sibling.footprint) > 1);
		let edge = siblings.iter().any(|sibling| sibling.edge);
		let marks = siblings.iter().fold(0, |marks, sibling| marks | sibling.marks);
		if siblings.iter().any(|sibling| sibling.whole) {
			for sibling in siblings.iter() {
				sibling.footprint.finish(&sibling.track);
			}
		}
		for sibling in siblings.iter() {
			match edge {
				true => sibling.footprint.promote(&sibling.track),
				false => sibling.footprint.demote(&sibling.track),
			}
			for mark in Mark::ALL {
				sibling.footprint.mark(&sibling.track, mark, marks & mark.bit() != 0);
			}
		}
	}
}

/// The RAII byte accounting for one cached group, owned by the group's state.
///
/// `add`/`sub` mirror the group's cached payload bytes into the pool with plain
/// atomics, and every charged byte (overhead included) is also accumulated into the
/// track's account, which the track drains into eviction debt on its next write. The
/// charge also owns the group's sample in the pool's access mean, so the sample lives
/// exactly as long as the cached bytes do: aborting or dropping the group removes both,
/// no matter who does it or when. The default charge is detached: it belongs to no
/// account and every operation is a no-op.
#[derive(Default)]
pub(super) struct Charge {
	track: Option<Arc<Track>>,
	// Bytes currently charged, including ENTRY_OVERHEAD, released on drop.
	bytes: u64,
	// The group's last-access stamp, shared with the handles that read it during a
	// track scan and the readers that advance it, neither under the group's state lock.
	// Also says whether the group is a sample in the pool's access mean: it is in the
	// evictable population and pressure does not always spare it (a consumer pin, or a floor
	// its session's budget bounds), so old kept groups never drag the mean below every group
	// pressure may take. An unbudgeted floor or a fill's hold stays sampled: each is spared
	// only while it fits, and evicted against the mean like any other group past that. Only
	// this charge changes that, through `&mut self`.
	access: Arc<Access>,
	// Whether the group entered the evictable population: demoted from the live edge, or
	// inserted behind it.
	demoted: bool,
	// Every byte the group bills, its extras' included, and whether they bill its session's
	// live edges.
	footprint: Arc<Footprint>,
	// The part of `bytes` in `footprint`: content, its fixed overhead left out.
	content: u64,
	// Whether this copy finished the whole group, which makes its siblings whole too.
	whole: bool,
	// The [`Mark`]s on this copy, which mark its siblings too. Atomic, since a mark goes
	// through a shared guard.
	marks: AtomicU8,
}

/// The tick of one cached group's last cache access: its creation, every write, and
/// every read (group delivery, frame reads, FETCH hits, a fetched backfill's birth).
/// Eviction protection and age expiry both key off it.
///
/// Shared, so a track scan can read it without entering the group's state. The
/// eviction and expiry walks run under the track lock and weigh every candidate
/// against [`Pool::average`], so reaching this through the group lock would nest one
/// lock inside the other once per candidate.
///
/// Atomic for a second reason on the write side: a kio write guard's release notifies
/// every parked consumer, and a mere cache access must not wake anyone. Readers record
/// theirs here with no guard at all, on every frame they send.
#[derive(Default)]
pub(super) struct Access {
	// The last access's tick and boost, and the [`COUNTED`] flag.
	stamp: AtomicU64,
	expires: AtomicU64,
}

impl Access {
	fn new(stamp: u64) -> Self {
		Self {
			stamp: AtomicU64::new(stamp),
			expires: AtomicU64::new(u64::MAX),
		}
	}

	/// The stamp, tie-breaking bits included.
	pub(super) fn get(&self) -> u64 {
		self.stamp.load(Ordering::Relaxed) & STAMP_MASK
	}

	/// Clear the expiration timestamp until a cleanup pass observes this access.
	fn touch(&self) {
		// Already clear for most frames: leave the line shared among readers.
		if self.expires.load(Ordering::Relaxed) != u64::MAX {
			self.expires.store(u64::MAX, Ordering::Relaxed);
		}
	}

	/// The last access tick, assigning undated activity only during cleanup.
	pub(super) fn tick(&self, now: Option<u64>) -> Option<u64> {
		let tick = match now {
			Some(now) => match self
				.expires
				.compare_exchange(u64::MAX, now, Ordering::Relaxed, Ordering::Relaxed)
			{
				Ok(_) => now,
				Err(tick) => tick,
			},
			None => self.expires.load(Ordering::Relaxed),
		};
		(tick != u64::MAX).then_some(tick)
	}

	/// Record a cache read in `pool`, which the group's charge bills, without the group's lock.
	pub(super) fn refresh(&self, pool: &Pool) {
		self.advance(pool, READ_BOOST);
	}

	/// Restart the idle clock and advance the stamp to `pool`'s current tick with `boost`
	/// priority, moving the group's sample in the access mean along. Returns the tick.
	///
	/// The boost breaks ties within one coarse tick: written content outranks
	/// merely-inserted content, and explicitly read content outranks both, so a
	/// same-tick access still reads as strictly newer than the population mean of
	/// weaker accesses. Idempotent within a tick (monotone, never regressing).
	fn advance(&self, pool: &Pool, boost: u64) -> u64 {
		// Cleanup assigns the next supplied timestamp to this access.
		self.touch();
		let target = pool.stamp(boost);
		// Most frames share a tick. Avoid a write to the stamp readers share.
		let mut current = self.stamp.load(Ordering::Relaxed);
		while current & STAMP_MASK < target {
			let counted = current & COUNTED;
			match self
				.stamp
				.compare_exchange_weak(current, counted | target, Ordering::Relaxed, Ordering::Relaxed)
			{
				// The swap saw whether the group was sampled and at what stamp, so exactly one
				// access or transition accounts for each move.
				Ok(_) => {
					if counted != 0 {
						pool.access_refresh(current & STAMP_MASK, target);
					}
					break;
				}
				Err(actual) => current = actual,
			}
		}
		target >> ACCESS_SHIFT
	}

	/// Whether the group is a sample in the pool's access mean.
	fn counted(&self) -> bool {
		self.stamp.load(Ordering::Relaxed) & COUNTED != 0
	}

	/// Sample the group into `pool`'s access mean, at the stamp the flag was set over.
	/// Transitions are serialized by the owning [`Charge`]; only accesses race them.
	fn count(&self, pool: &Pool) {
		let prior = self.stamp.fetch_or(COUNTED, Ordering::Relaxed);
		debug_assert_eq!(prior & COUNTED, 0, "sampled twice");
		pool.access_insert(prior & STAMP_MASK);
	}

	/// Take the sample back out, at the stamp the flag was cleared from.
	fn uncount(&self, pool: &Pool) {
		let prior = self.stamp.fetch_and(!COUNTED, Ordering::Relaxed);
		debug_assert_ne!(prior & COUNTED, 0, "never sampled");
		pool.access_remove(prior & STAMP_MASK);
	}
}

impl Charge {
	/// Charge `n` more payload bytes, counting them as written.
	///
	/// A write is also an access: it restarts the retention clock and keeps an
	/// actively-growing group (a straggler or backfill still being filled) from
	/// being evicted or expired mid-write, even within the same coarse tick as
	/// content that was merely inserted.
	///
	/// Returns the coarse tick it stamped, which the caller hands to
	/// [`Track::settle`] so the write path reads the clock once rather than twice.
	/// `None` when the charge is detached and stamped nothing.
	pub(super) fn add(&mut self, n: u64) -> Option<u64> {
		if let Some(track) = &self.track {
			track.pool.add(n);
			track.written.fetch_add(n, Ordering::Relaxed);
			if self.footprint.add(track, n) {
				track.edge_grew();
			}
			if self.access.counted() {
				track.cold.fetch_add(n, Ordering::Relaxed);
			}
			self.bytes += n;
			self.content += n;
		}
		self.touch(WRITE_BOOST)
	}

	/// Release `n` charged bytes the group dropped while still cached, without an access.
	pub(super) fn sub(&mut self, n: u64) {
		if let Some(track) = &self.track {
			let n = n.min(self.bytes);
			track.pool.sub(n);
			let content = n.min(self.content);
			self.footprint.sub(track, content);
			self.footprint.sub_fixed(track, n - content);
			self.content -= content;
			if self.access.counted() {
				track.cold.fetch_sub(n, Ordering::Relaxed);
			}
			self.bytes -= n;
		}
	}

	/// The group's full cached footprint: payload bytes plus overhead.
	pub(super) fn size(&self) -> u64 {
		self.bytes
	}

	/// Move already-accounted payload to a shared content owner without recording a write.
	pub(super) fn transfer(&mut self, bytes: u64) -> Extra {
		let Some(track) = &self.track else {
			return Extra::default();
		};
		self.bytes = self
			.bytes
			.checked_sub(bytes)
			.expect("transferred payload must already be charged");
		if self.access.counted() {
			track.cold.fetch_sub(bytes, Ordering::Relaxed);
		}
		// Still in the footprint, now through the extra.
		self.content = self.content.saturating_sub(bytes);
		Extra {
			track: self.track.clone(),
			footprint: Some(self.footprint.clone()),
			bytes: AtomicU64::new(bytes),
			state: AtomicU64::new(0),
		}
	}

	/// The shared handle to this group's last-access stamp, so the group can read it
	/// without taking the state lock this charge lives behind.
	pub(super) fn access(&self) -> Arc<Access> {
		self.access.clone()
	}

	/// An [`Extra`] against this charge's account, detached when the charge is.
	pub(super) fn extra(&self) -> Extra {
		Extra {
			track: self.track.clone(),
			footprint: Some(self.footprint.clone()),
			bytes: AtomicU64::new(0),
			state: AtomicU64::new(0),
		}
	}

	/// Tick of the group's last cache access.
	#[cfg(test)]
	pub(super) fn accessed(&self) -> u64 {
		self.access.get()
	}

	/// Enter the group into the evictable population (demoted from the live edge,
	/// or inserted behind it), sampling its access time into the pool's mean.
	/// Idempotent.
	pub(super) fn demote(&mut self) {
		if self.track.is_some() {
			self.demoted = true;
			self.resample();
		}
		self.leave_edge();
	}

	/// Sample the group into the pool's access mean while it is evictable and pressure does not
	/// always spare it, or take the sample out.
	fn resample(&mut self) {
		let Some(track) = &self.track else {
			return;
		};
		let marks = self.marks();
		let kept = marks & Mark::Pinned.bit() != 0 || (marks & Mark::Floor.bit() != 0 && track.edges.bounded());
		let counted = self.demoted && !kept;
		match (self.access.counted(), counted) {
			(false, true) => {
				track.cold.fetch_add(self.bytes, Ordering::Relaxed);
				self.access.count(&track.pool);
			}
			(true, false) => {
				track.cold.fetch_sub(self.bytes, Ordering::Relaxed);
				self.access.uncount(&track.pool);
			}
			_ => {}
		}
	}

	/// Stop billing the session, as the group leaves the cache, without entering the
	/// evictable population it is no longer part of.
	pub(super) fn leave_edge(&mut self) {
		if let Some(track) = &self.track {
			self.footprint.demote(track);
			self.footprint.slot.store(false, Ordering::Relaxed);
			self.footprint.update_window(track, |_| {});
		}
	}

	/// Bill the group, its extras included, to its session's [`Edges`] as its track's cached
	/// live edge, which eviction never takes while the track lives. Idempotent; a no-op once
	/// demoted.
	pub(super) fn promote(&mut self) {
		if let Some(track) = &self.track
			&& !self.demoted
		{
			self.footprint.promote(track);
			self.footprint.slot.store(true, Ordering::Relaxed);
			self.footprint.update_window(track, |_| {});
		}
	}

	/// Count every byte the group bills as `mark` says, or stop: held while a fill holds it for
	/// a reader, pinned by a consumer, or in its track's floor, each of which eviction and
	/// shedding pass over (see [`Part::class`]). A pinned group, or one in a floor its session's
	/// budget bounds, also leaves the pool's access mean while marked. Frames a sibling copy wrote first bill that copy, so
	/// update its [`Siblings`] after.
	pub(super) fn mark(&mut self, mark: Mark, on: bool) {
		self.flag(mark, on);
		self.resample();
	}

	/// [`Self::mark`] a fill's hold through a shared guard, which wakes no reader: a held
	/// group stays in the access mean, so no sample moves.
	pub(super) fn hold(&self, held: bool) {
		self.flag(Mark::Held, held);
	}

	fn flag(&self, mark: Mark, on: bool) {
		match on {
			true => self.marks.fetch_or(mark.bit(), Ordering::Relaxed),
			false => self.marks.fetch_and(!mark.bit(), Ordering::Relaxed),
		};
		if let Some(track) = &self.track {
			self.footprint.mark(track, mark, on);
		}
	}

	/// Whether this copy itself carries `mark`.
	pub(super) fn marked(&self, mark: Mark) -> bool {
		self.marks() & mark.bit() != 0
	}

	/// The marks on this copy.
	fn marks(&self) -> u8 {
		self.marks.load(Ordering::Relaxed)
	}

	/// This copy finished, the `whole` group or only a range a transport bound cut: pin its
	/// content while it is the live edge, which no longer grows.
	pub(super) fn finish(&mut self, whole: bool) {
		if let Some(track) = &self.track {
			self.footprint.finish(track);
		}
		self.whole |= whole;
	}

	/// A window its last reader left becomes reclaimable all at once. Let the next
	/// payment shed up to that much of this copy, but only toward actual pool excess.
	pub(super) fn released_window(&self) -> u64 {
		let Some(window) = self.footprint.window.get() else {
			return 0;
		};
		let released = std::mem::take(&mut window.lock().unwrap_or_else(PoisonError::into_inner).released);
		released.min(
			self.track
				.as_ref()
				.and_then(|track| track.pool.excess())
				.unwrap_or_default(),
		)
	}

	/// Dropping a warm head cannot bring a window that alone exceeds capacity back under it.
	pub(super) fn window_over_capacity(&self) -> bool {
		self.track
			.as_ref()
			.and_then(|track| track.pool.capacity())
			.is_some_and(|capacity| {
				self.footprint
					.window
					.get()
					.is_some_and(|window| window.lock().unwrap_or_else(PoisonError::into_inner).billed > capacity)
			})
	}

	/// Whether this copy finished the whole group.
	#[cfg(test)]
	pub(super) fn is_whole(&self) -> bool {
		self.whole
	}

	/// Record a cache read: a delivered or fetched group, a frame read, or a
	/// fetched backfill's birth. `&self` so the read paths can stamp through a
	/// shared guard without waking parked consumers.
	pub(super) fn refresh(&self) {
		self.touch(READ_BOOST);
	}

	/// Record a write that charges no new bytes (a chunk written into an
	/// already-charged in-flight frame): restarts the retention clock like any
	/// other write. `&mut self` deliberately: reaching it through a kio write
	/// guard marks the guard modified, so its release wakes parked readers. Returns
	/// the stamped tick like [`Self::add`].
	pub(super) fn record_write(&mut self) -> Option<u64> {
		self.touch(WRITE_BOOST)
	}

	/// Advance the last-access stamp to the current clock tick with `boost` priority, returning
	/// the tick, or `None` when the charge is detached.
	fn touch(&self, boost: u64) -> Option<u64> {
		let track = self.track.as_ref()?;
		Some(self.access.advance(&track.pool, boost))
	}

	/// The track account this charge bills, unless it is detached.
	pub(super) fn account(&self) -> Option<&Arc<Track>> {
		self.track.as_ref()
	}

	/// Release everything this charge holds: bytes, overhead, its marks, and the access
	/// sample. Idempotent; used when the group aborts and clears its frames.
	pub(super) fn clear(&mut self) {
		self.leave_edge();
		// Out of the evictable population first, so clearing the marks samples nothing back.
		self.demoted = false;
		self.resample();
		for mark in Mark::ALL {
			self.mark(mark, false);
		}
		if let Some(track) = &self.track {
			self.footprint.sub(track, self.content);
			self.footprint.sub_fixed(track, self.bytes - self.content);
			self.content = 0;
			track.pool.sub(self.bytes);
			self.bytes = 0;
		}
	}
}

impl Drop for Charge {
	fn drop(&mut self) {
		self.clear();
	}
}

/// What one reader's record, or one subscription's tail ledger, bills to its track's account,
/// and its share of the debt the track could not pay, which each pays by folding. Released
/// on drop.
pub(crate) struct Reader {
	track: Arc<Track>,
	bytes: u64,
}

impl Reader {
	/// Bill `bytes` in all, settling the track's debt after a growth: call with no track lock
	/// held.
	pub(crate) fn set(&mut self, bytes: u64) {
		if bytes == self.bytes {
			return;
		}
		let readers = &self.track.readers;
		let billed = &readers.bytes;
		if bytes > self.bytes {
			let grown = bytes - self.bytes;
			billed.fetch_add(grown, Ordering::Relaxed);
			self.track.pool.inner.recorded.fetch_add(grown, Ordering::Relaxed);
			self.track.pool.add(grown);
			self.track.written.fetch_add(grown, Ordering::Relaxed);
			self.bytes = bytes;
			self.track.charge_over();
		} else {
			// Whatever a record frees pays toward its readers' debt, however it shrank.
			let shrunk = self.bytes - bytes;
			billed.fetch_sub(shrunk, Ordering::Relaxed);
			let _ = readers.debt.try_update(Ordering::Relaxed, Ordering::Relaxed, |debt| {
				(debt > 0).then_some(debt.saturating_sub(shrunk))
			});
			self.track.pool.inner.recorded.fetch_sub(shrunk, Ordering::Relaxed);
			self.track.pool.sub(shrunk);
			self.bytes = bytes;
		}
	}

	/// The debt the track's readers owe, never more than records and tails are over the
	/// target, and forgiven once they are not: nothing needs the room from them any more.
	pub(crate) fn debt(&self) -> u64 {
		let readers = &self.track.readers;
		let over = self.track.pool.records_over();
		if over == 0 {
			readers.debt.store(0, Ordering::Relaxed);
			return 0;
		}
		readers.debt.load(Ordering::Relaxed).min(over)
	}
}

impl std::fmt::Debug for Reader {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Reader")
			.field("bytes", &self.bytes)
			.finish_non_exhaustive()
	}
}

impl Drop for Reader {
	fn drop(&mut self) {
		self.set(0);
	}
}

/// Bytes a group keeps beside its cached frames, billed to the same pool and account as
/// its [`Charge`] but reachable outside the group's write lock: a compressed group's
/// inflated copy, which its readers build, and its codec state. Released on [`Self::clear`] or drop.
///
/// Its owner serializes the changes; the count is atomic so the eviction walk can size
/// the group without that owner's lock.
#[derive(Default)]
pub(super) struct Extra {
	track: Option<Arc<Track>>,
	// The footprint of the group it was opened from, so its bytes bill that group's live
	// edge; `None` for the track's own bookkeeping.
	footprint: Option<Arc<Footprint>>,
	bytes: AtomicU64,
	// The part of `bytes` that is codec state rather than content, kept out of the footprint:
	// a fixed cost per group, like its entry overhead, so it bills the pool but not the
	// session's live edges, which shedding could never bring back under budget.
	state: AtomicU64,
}

impl Extra {
	/// Count `n` content bytes in, or out of, the owning group's footprint.
	fn footprint(&self, track: &Arc<Track>, n: u64, add: bool) {
		if let Some(footprint) = &self.footprint {
			match add {
				true => {
					if footprint.add(track, n) {
						track.edge_grew();
					}
				}
				false => footprint.sub(track, n),
			}
		}
	}

	/// Count `n` bytes of codec state in, or out of, the owning group's footprint.
	fn footprint_fixed(&self, track: &Track, n: u64, add: bool) {
		if let Some(footprint) = &self.footprint {
			match add {
				true => footprint.add_fixed(track, n),
				false => footprint.sub_fixed(track, n),
			}
		}
	}

	/// Take one of the pool's spare encoders with its charge, or bill a new one.
	pub(super) fn take_encoder(&self) -> flate::Encoder {
		if let Some(track) = &self.track {
			let encoder = track
				.pool
				.inner
				.encoders
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.pop();
			if let Some(mut encoder) = encoder {
				// Moving existing heap is not a write and must not accrue eviction debt.
				self.bytes.fetch_add(flate::ENCODER_HEAP, Ordering::Relaxed);
				self.state.fetch_add(flate::ENCODER_HEAP, Ordering::Relaxed);
				track.pool.count(Class::Pinned, flate::ENCODER_HEAP, false);
				self.footprint_fixed(track, flate::ENCODER_HEAP, true);
				encoder.reset();
				return encoder;
			}
		}
		self.add_state(flate::ENCODER_HEAP);
		flate::Encoder::new()
	}

	/// Park a finished encoder and its charge in the pool, dropping it if the pool holds
	/// [`SPARE_ENCODERS`] already.
	pub(super) fn park_encoder(&self, encoder: flate::Encoder) {
		if let Some(track) = &self.track {
			let mut spares = track.pool.inner.encoders.lock().unwrap_or_else(PoisonError::into_inner);
			if spares.len() < SPARE_ENCODERS {
				self.bytes.fetch_sub(flate::ENCODER_HEAP, Ordering::Relaxed);
				self.state.fetch_sub(flate::ENCODER_HEAP, Ordering::Relaxed);
				self.footprint_fixed(track, flate::ENCODER_HEAP, false);
				// Eviction never frees a spare; only a group taking it or the pool's drop does.
				track.pool.count(Class::Pinned, flate::ENCODER_HEAP, true);
				spares.push(encoder);
				return;
			}
		}
		self.sub_state(flate::ENCODER_HEAP);
	}

	/// Bill `n` more bytes of codec state, which the session's live edges do not count.
	pub(super) fn add_state(&self, n: u64) {
		if let Some(track) = &self.track {
			track.pool.add(n);
			track.written.fetch_add(n, Ordering::Relaxed);
			self.bytes.fetch_add(n, Ordering::Relaxed);
			self.state.fetch_add(n, Ordering::Relaxed);
			self.footprint_fixed(track, n, true);
		}
	}

	/// Release `n` billed bytes of codec state.
	pub(super) fn sub_state(&self, n: u64) {
		if let Some(track) = &self.track {
			let prior = self
				.state
				.update(Ordering::Relaxed, Ordering::Relaxed, |prior| prior.saturating_sub(n));
			self.bytes.fetch_sub(prior.min(n), Ordering::Relaxed);
			track.pool.sub(prior.min(n));
			self.footprint_fixed(track, prior.min(n), false);
		}
	}

	/// Bill `n` more bytes.
	pub(super) fn add(&self, n: u64) {
		if let Some(track) = &self.track {
			track.pool.add(n);
			track.written.fetch_add(n, Ordering::Relaxed);
			self.bytes.fetch_add(n, Ordering::Relaxed);
			self.footprint(track, n, true);
		}
	}

	/// Count `n` more bytes that what an eviction freed paid for already, so they accrue no
	/// debt of their own.
	pub(super) fn add_paid(&self, n: u64) {
		if let Some(track) = &self.track {
			track.pool.add(n);
			self.bytes.fetch_add(n, Ordering::Relaxed);
			self.footprint(track, n, true);
		}
	}

	/// Settle the track's eviction debt, taking its lock: call with no group lock held.
	pub(super) fn settle(&self) {
		if let Some(track) = &self.track {
			track.settle(None);
		}
	}

	/// Bytes currently billed.
	pub(super) fn size(&self) -> u64 {
		self.bytes.load(Ordering::Relaxed)
	}

	/// Release `n` billed bytes.
	pub(super) fn sub(&self, n: u64) {
		if let Some(track) = &self.track {
			let prior = self
				.bytes
				.update(Ordering::Relaxed, Ordering::Relaxed, |prior| prior.saturating_sub(n));
			track.pool.sub(prior.min(n));
			self.footprint(track, prior.min(n), false);
		}
	}

	/// Release every billed byte.
	pub(super) fn clear(&self) {
		if let Some(track) = &self.track {
			let bytes = self.bytes.swap(0, Ordering::Relaxed);
			let state = self.state.swap(0, Ordering::Relaxed);
			track.pool.sub(bytes);
			self.footprint(track, bytes.saturating_sub(state), false);
			self.footprint_fixed(track, state, false);
		}
	}
}

impl Drop for Extra {
	fn drop(&mut self) {
		self.clear();
	}
}

#[cfg(test)]
mod test;
