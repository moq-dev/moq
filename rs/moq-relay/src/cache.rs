//! Relay-side cache pool configuration.
//!
//! The pool itself lives in [`moq_net::cache`]; this module resolves the relay's
//! size knobs (absolute bytes, a percentage of memory, or a dynamic headroom
//! governor, each a [`Size`]) into a [`cache::Pool`] shared by every session, plus
//! what pressure never evicts beside each live edge: the budget in-process consumers
//! pin within and the floor kept for every track this relay originates.

use std::time::Duration;

use futures::FutureExt;
use moq_net::cache;
use serde::{Deserialize, Serialize};

use crate::Size;

mod budget;
mod cgroup;
#[cfg(target_os = "linux")]
mod psi;

/// The headroom a relay targets when `headroom` is unset, so an authenticated
/// publisher opening tracks is held toward a memory target instead of growing the
/// cache freely. Only a target: see [`governor`].
const DEFAULT_HEADROOM: &str = "10%";

/// What in-process consumers may pin past pressure when `pins` is unset: a bounded
/// overshoot past the target, which a shrink cannot reclaim until their pins drop.
const DEFAULT_PINS: &str = "1%";

/// The recent history kept past pressure behind the live edge of every track a client or
/// in-process publisher sends this relay: a couple of typical groups, enough for a segment
/// or a short rewind to survive pressure. A peer's copy keeps none, since it can be fetched
/// again.
const FLOOR: Duration = Duration::from_secs(5);

/// How often the headroom governor re-samples system memory where no memory pressure
/// trigger watches this process's own cgroup (any host but Linux with PSI, or a cgroup
/// it may not arm one on).
const FALLBACK_INTERVAL: Duration = Duration::from_secs(5);

/// Bounds on the bytes charged into the pool between two governor samples, a quarter
/// of the headroom between them: small enough that a burst of writes cannot overshoot
/// a small headroom by much before the governor looks again, large enough that
/// sampling memory stays a rounding error beside the writes that trigger it.
const STEP_MIN: u64 = 1 << 20;
const STEP_MAX: u64 = 64 << 20;

/// Configuration for the relay's group cache.
///
/// The relay reclaims groups after a wall-clock idle window (`duration`, 30s
/// by default) or under byte pressure.
/// With none of the knobs set the pool targets 10% of system memory free
/// (`DEFAULT_HEADROOM`); `headroom = "none"` with no `capacity` leaves it unbounded in
/// bytes, so only the LRU window bounds memory.
#[derive(usage_rs::Args, Clone, Debug, Default, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Target bytes of cached group payload, e.g. "8GiB", "512MB", or a
	/// percentage of memory like "75%" (respecting the tightest cgroup memory limit when set).
	/// Unbounded when unset or "none", apart from what `headroom` frees; "0" targets
	/// nothing past each track's newest group.
	///
	/// A target that usage converges toward as tracks write, not a hard limit, and it
	/// counts cached group bytes (payload plus a fixed cost per group), not process
	/// RSS; leave some slack below physical memory. `headroom` still applies on top.
	#[usage(long = "cache-capacity", env = "MOQ_CACHE_CAPACITY", setting = "cache.capacity")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub capacity: Option<Size>,

	/// Target at least this much system memory available, e.g. "2GiB" or "10%".
	/// Defaults to "10%" (respecting the tightest cgroup memory limit when set); "none" disables it,
	/// and a zero is refused.
	///
	/// Runs a background governor that re-sizes the cache as it grows (every
	/// quarter of the headroom charged, between 1 MiB and 64 MiB) and, on Linux
	/// with PSI, when memory pressure stalls this cgroup or the host; where it can't
	/// arm a trigger on its own cgroup, it also re-samples every five seconds. The cache soaks up idle memory but is the
	/// first thing reclaimed when the rest of the system needs it: a shrink evicts
	/// idle groups at once. It is a target, not a guarantee: memory taken outside
	/// the cache between samples can overshoot it, and the newest group of every
	/// live track is kept past it, bounded per session by `limits.*.live_edges` instead,
	/// as are the 5 s floors behind the tracks this relay originates and consumer pins
	/// (bounded by `pins`).
	/// `capacity` caps that target.
	/// "none" removes the governor, leaving the cache unbounded unless `capacity`
	/// is set: an authenticated publisher can then grow the relay without limit.
	#[usage(long = "cache-headroom", env = "MOQ_CACHE_HEADROOM", setting = "cache.headroom")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub headroom: Option<Size>,

	/// Idle window for cached groups, e.g. "30s" or "500ms".
	///
	/// The cache rounds whole milliseconds up to 100 ms ticks, with a 100 ms
	/// minimum. With sweeps on schedule, idle groups can stay cached for up to
	/// twice that window (60s by default), or 250 ms at the 100 ms minimum.
	/// Delayed sweeps can extend retention. Idle expiry spares the latest group
	/// of a live track and groups reserved for waiting readers within the byte
	/// budget.
	///
	/// Defaults to 30s. Tracks keep their advertised max age regardless of this window.
	#[usage(long = "cache-duration", env = "MOQ_CACHE_DURATION", setting = "cache.duration")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub duration: Option<moq_tokio::cli::Duration>,

	/// Bytes in-process consumers (a segmenter, a recorder) may pin past cache pressure in
	/// all, e.g. "1GiB" or "5%". Defaults to "1%"; "0" refuses every pin over cached groups,
	/// and "none" is refused: the budget must be finite.
	///
	/// A pin holds groups a consumer still needs until the consumer drops it, and a pin past
	/// this budget is refused. Pins never stop idle expiry (`duration`), so a stalled consumer
	/// keeps only what idle expiry spares anyway, such as a live track's latest group. Pinned bytes are a bounded overshoot past the target:
	/// a shrink evicts everything else and waits for pins to drop.
	#[usage(long = "cache-pins", env = "MOQ_CACHE_PINS", setting = "cache.pins")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pins: Option<Size>,
}

/// The relay's shared cache pool and optional headroom governor.
///
/// The headroom governor, when configured, moves into the
/// [`Driver`](crate::cluster::Driver) that [`Cluster::new`](crate::cluster::Cluster::new)
/// returns once this is handed to it, and starts sampling only while that driver is
/// polled ([`Relay::run`](crate::Relay::run) does). It is then owned by [`Self::pool`]: it holds only a [`cache::PoolWeak`] and stops
/// once every [`cache::Pool`] clone has dropped, which wakes it. Holding a clone of
/// [`Self::pool`] past the relay keeps the governor running, deliberately: as long as
/// anything can still cache into the budget, resizing it is still the right thing to do.
#[non_exhaustive]
pub struct Cache {
	/// The shared pool every session's groups register with: the byte budget plus
	/// the wall-clock LRU window that reclaims idle groups.
	///
	/// Also what owns the headroom governor; see the type docs.
	pub pool: cache::Pool,

	/// Explicitly configured idle window, before applying the default.
	#[deprecated(
		note = "The relay no longer caps track max_age. There is no replacement ceiling. Use pool.expiry() for idle reclamation."
	)]
	pub duration: Option<Duration>,

	/// The headroom governor, not yet running.
	pub(crate) governor: Option<futures::future::BoxFuture<'static, ()>>,
}

impl Config {
	/// Resolve the size knobs into a shared [`cache::Pool`],
	/// plus the headroom governor when configured.
	///
	/// The governor starts only once the [`Cache`] is attached to a cluster and
	/// that cluster's [`Driver`](crate::cluster::Driver) is polled, so a caller that
	/// drops it first (a setup step failing after this point, say) leaves nothing
	/// sampling memory behind.
	///
	/// Refuses a zero `headroom`: "none" is what turns the governor off.
	#[expect(
		deprecated,
		reason = "Keep the explicitly configured duration available to embedders"
	)]
	pub fn init(&self) -> anyhow::Result<Cache> {
		let headroom = match self.headroom {
			Some(headroom) => headroom,
			None => DEFAULT_HEADROOM.parse().expect("the default headroom parses"),
		};
		let headroom = headroom.resolve_nonzero("cache.headroom")?;
		let capacity = self.capacity.map(|capacity| capacity.resolve()).transpose()?.flatten();
		let duration = self.duration.map(Into::into);
		let pins = match self.pins {
			Some(pins) => pins,
			None => DEFAULT_PINS.parse().expect("the default pin budget parses"),
		};
		let pins = pins
			.resolve()?
			.ok_or_else(|| anyhow::anyhow!("cache.pins = none is refused: the pin budget must be finite"))?;
		let config = cache::Config::default()
			.with_capacity(capacity)
			.with_expiry(duration.unwrap_or(cache::DEFAULT_EXPIRY))
			.with_pins(pins)
			.with_floor(FLOOR);
		let pool = cache::Pool::new(config);

		let mut governed = None;
		if let Some(headroom) = headroom {
			let pressure = Pressure::arm()?;
			tracing::info!(?capacity, headroom, ?pressure, "cache governor enabled");
			let mut sys = system()?;
			let memory = move || available(&mut sys);
			governed = Some(governor(memory, pool.downgrade(), capacity, headroom, pressure).boxed());
		} else if let Some(capacity) = capacity {
			tracing::info!(capacity, "cache capacity set");
		} else {
			tracing::warn!("cache headroom is none and no capacity is set: the cache is unbounded");
		}

		if let Some(duration) = duration {
			tracing::info!(?duration, "cache idle window set");
		}

		Ok(Cache {
			pool,
			duration,
			governor: governed,
		})
	}
}

impl Cache {
	/// A pool with no byte budget, reclaiming groups only after the standard idle window,
	/// for an embedder or test that bounds memory some other way
	#[expect(deprecated, reason = "the deprecated field still has to be set")]
	pub fn unbounded() -> Self {
		Self {
			pool: cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY)),
			duration: None,
			governor: None,
		}
	}
}

/// Total memory this process can use: the tightest cgroup limit when confined (e.g. a
/// container or a systemd unit's `MemoryMax=` or `MemoryHigh=`), otherwise physical memory.
pub(crate) fn total_memory() -> anyhow::Result<u64> {
	let mut sys = system()?;
	sys.refresh_memory();
	Ok(match cgroup_limit(&mut sys) {
		Some(limit) => limit.total.min(sys.total_memory()),
		None => sys.total_memory(),
	})
}

/// The tightest memory limit on this process's own cgroup or its ancestors, such as a
/// systemd unit's `MemoryMax=` or `MemoryHigh=`.
///
/// cgroup v2 is read directly ([`cgroup::lookup`]); sysinfo answers only when that finds no
/// limit and `/proc/self/cgroup` lists a cgroup v1 `memory` controller. Not
/// [`sysinfo::System::cgroup_limits`], which reads the cgroup root this process can see:
/// that is the container's own only under a private cgroup namespace, so a service limited
/// by its parent cgroup would be sized against the whole host.
fn cgroup_limit(sys: &mut sysinfo::System) -> Option<cgroup::Limit> {
	match cgroup::lookup() {
		cgroup::Lookup::V2(limit) => return Some(limit),
		cgroup::Lookup::None => return None,
		cgroup::Lookup::V1Candidate => {}
	}
	let pid = sysinfo::get_current_pid().ok()?;
	sys.refresh_processes_specifics(
		sysinfo::ProcessesToUpdate::Some(&[pid]),
		false,
		sysinfo::ProcessRefreshKind::nothing(),
	);
	let limits = sys.process(pid)?.cgroup_limits()?;
	Some(cgroup::Limit {
		total: limits.total_memory,
		available: limits.free_memory,
	})
}

/// Memory this process could still take: its cgroups' room under `memory.max` and
/// `memory.high`, unless the host as a whole has less.
fn available(sys: &mut sysinfo::System) -> u64 {
	sys.refresh_memory();
	match cgroup_limit(sys) {
		Some(limit) => limit.available.min(sys.available_memory()),
		None => sys.available_memory(),
	}
}

fn system() -> anyhow::Result<sysinfo::System> {
	sysinfo::System::new().map_err(|err| anyhow::anyhow!("failed to read system memory: {err}"))
}

/// What wakes the headroom governor besides the pool's own growth, chosen once at
/// startup.
enum Pressure {
	/// PSI triggers on this process's cgroup and the host, which fire when memory
	/// pressure stalls tasks there. When only the host's armed (a cgroup it may not
	/// write, such as systemd's `ProtectControlGroups=yes`), the governor also re-samples
	/// every [`FALLBACK_INTERVAL`]: the host weights stalls by its own busy CPUs, so it can
	/// miss a stall in the relay's cgroup.
	#[cfg(target_os = "linux")]
	Psi(psi::Watch),
	/// No trigger could be armed (not Linux, no PSI, or not permitted to arm one):
	/// re-sample every [`FALLBACK_INTERVAL`] instead.
	Interval,
}

impl Pressure {
	/// Watch PSI triggers where the host offers them, or fall back to the interval.
	fn arm() -> anyhow::Result<Self> {
		// A simulator has no host memory-pressure timeline. Keeping the fallback on its
		// clock also keeps every governor wake scheduler-local, so the cross-thread wake
		// probe continues to cover the simulated relay rather than an OS poll thread.
		#[cfg(any(test, feature = "test-support"))]
		if kio::clock::sim::is_running() {
			return Ok(Self::Interval);
		}
		#[cfg(target_os = "linux")]
		if let Some(watch) =
			psi::Watch::start().map_err(|err| anyhow::anyhow!("failed to watch memory pressure: {err}"))?
		{
			return Ok(Self::Psi(watch));
		}
		Ok(Self::Interval)
	}

	/// Resolve once memory may have tightened outside the pool.
	async fn fired(&mut self) {
		match self {
			#[cfg(target_os = "linux")]
			Self::Psi(watch) => {
				let interval = !watch.covers_cgroup();
				let fired = async {
					#[expect(
						clippy::panic,
						reason = "losing the cgroup trigger requires a driver restart to re-arm it"
					)]
					if let Err(err) = watch.fired().await {
						// A trigger is lost only with its cgroup, which cannot go while this
						// process is in it; a process moved out watches the wrong cgroup anyway.
						// Fail the driver, so a restart re-arms, rather than leave the target fixed.
						panic!("memory pressure trigger failed: {err}");
					}
				};
				if interval {
					tokio::select! {
						() = fired => {}
						() = kio::clock::sleep(FALLBACK_INTERVAL) => {}
					}
				} else {
					fired.await;
				}
			}
			Self::Interval => kio::clock::sleep(FALLBACK_INTERVAL).await,
		}
	}
}

impl std::fmt::Debug for Pressure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			#[cfg(target_os = "linux")]
			Self::Psi(watch) if watch.covers_cgroup() => watch.fmt(f),
			#[cfg(target_os = "linux")]
			Self::Psi(watch) => write!(f, "{watch:?} and every {FALLBACK_INTERVAL:?}"),
			Self::Interval => write!(f, "every {FALLBACK_INTERVAL:?}"),
		}
	}
}

/// The bytes charged into the pool between two samples, for a given `headroom`.
fn step(headroom: u64) -> u64 {
	(headroom / 4).clamp(STEP_MIN, STEP_MAX)
}

/// Re-size the pool to leave at least `headroom` bytes of system memory available,
/// re-sampling memory whenever the pool has charged another [`step`] of bytes and
/// whenever `pressure` fires. A target, not a guarantee: memory taken outside the
/// pool between samples can overshoot it, and the live edge of every track is kept
/// past it. The cache grows into idle memory and, when the rest of the system needs
/// it, [`cache::Pool::resize`] evicts its stalest groups at once.
///
/// Weak on purpose. The pool is the one handle that reaches everything charging
/// into the budget, so tying the task to it means the task ends when the last
/// thing that could use the budget does, with no guard to route through the
/// relay's construction shapes. The pool's drop wakes it to return.
///
/// `memory` samples the memory available to this process (see [`available`]).
async fn governor(
	mut memory: impl FnMut() -> u64 + Send,
	pool: cache::PoolWeak,
	capacity: Option<u64>,
	headroom: u64,
	mut pressure: Pressure,
) {
	let step = step(headroom);

	loop {
		let Some(strong) = pool.upgrade() else {
			tracing::debug!("cache pool dropped; stopping governor");
			return;
		};

		// Marked before sampling, so what writes charge during the sample and the resize's
		// eviction counts toward the next wake rather than vanishing into this one.
		let next = strong.charged().saturating_add(step);
		let available = memory();

		// Whatever is free beyond the headroom is the cache's to grow into; a
		// deficit shrinks the target below the current usage, evicting until the
		// headroom is restored.
		let used = strong.used();
		let target = budget::target(used, available, headroom, capacity);

		tracing::trace!(used, available, target, "cache governor sample");
		strong.resize(target);

		drop(strong);

		tokio::select! {
			charged = kio::wait(|waiter| pool.poll_charged(waiter, next)) => {
				if charged.is_none() {
					tracing::debug!("cache pool dropped; stopping governor");
					return;
				}
			}
			() = pressure.fired() => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{
		Arc,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	};

	use super::*;

	#[test]
	fn default_config_enables_expiry() {
		let cache = Config::default().init().unwrap();
		assert_eq!(cache.pool.expiry(), Some(cache::DEFAULT_EXPIRY));
	}

	/// A stock relay is governed; only `none` leaves the pool unbounded, and a zero,
	/// which once meant that, is refused rather than read as zero bytes free.
	#[test]
	fn headroom_defaults_to_a_governor_and_none_disables_it() {
		assert!(Config::default().init().unwrap().governor.is_some());

		let none = Config {
			headroom: Some(Size::NONE),
			..Default::default()
		};
		assert!(none.init().unwrap().governor.is_none());

		for zero in ["0", "0%", "0GiB"] {
			let config = Config {
				headroom: Some(zero.parse().unwrap()),
				..Default::default()
			};
			let err = config.init().err().expect("a zero headroom is refused").to_string();
			assert!(err.contains("\"none\""), "headroom {zero:?}: {err}");
		}

		let capped = Config {
			capacity: Some("1GiB".parse().unwrap()),
			..Default::default()
		};
		assert!(
			capped.init().unwrap().governor.is_some(),
			"an explicit capacity keeps the default headroom"
		);
	}

	#[test]
	fn explicit_duration_sets_the_idle_window() {
		let duration = Duration::from_secs(5);
		let config = Config {
			duration: Some((duration).into()),
			..Default::default()
		};
		let cache = config.init().unwrap();
		assert_eq!(cache.pool.expiry(), Some(duration));
	}

	/// In-process consumers pin within a finite budget, and a zero budget refuses every pin
	/// over cached groups.
	#[test]
	fn pins_need_a_finite_budget() {
		let none = Config {
			pins: Some(Size::NONE),
			..Default::default()
		};
		let err = none
			.init()
			.err()
			.expect("an unbounded pin budget is refused")
			.to_string();
		assert!(err.contains("cache.pins"), "{err}");

		let off = Config {
			pins: Some(Size::from(0)),
			capacity: Some(Size::from(1 << 30)),
			headroom: Some(Size::NONE),
			..Default::default()
		};
		let cache = off.init().unwrap();
		let (_broadcast, track) = track(&cache.pool);
		append(&track, 0, 1_000);
		assert!(track.consume().pin(..).is_none(), "a zero budget refuses every pin");
	}

	/// A zero capacity is zero bytes, and `none` is no capacity.
	#[test]
	fn capacity_zero_is_zero_and_none_is_unbounded() {
		let zero = Config {
			capacity: Some(Size::from(0)),
			headroom: Some(Size::NONE),
			..Default::default()
		};
		assert_eq!(zero.init().unwrap().pool.capacity(), Some(0));

		let none = Config {
			capacity: Some(Size::NONE),
			headroom: Some(Size::NONE),
			..Default::default()
		};
		assert_eq!(none.init().unwrap().pool.capacity(), None);
	}

	/// A config whose only knob is the headroom governor.
	fn governed() -> Config {
		Config {
			headroom: Some("10%".parse().unwrap()),
			..Default::default()
		}
	}

	/// Spawned tasks currently alive in this test's runtime.
	fn spawned() -> usize {
		tokio::runtime::Handle::current().metrics().num_alive_tasks()
	}

	/// Let every parked governor wake, from its fallback interval if nothing else, and
	/// finish stopping.
	async fn settle() {
		for _ in 0..3 {
			tokio::time::advance(FALLBACK_INTERVAL).await;
			tokio::task::yield_now().await;
		}
	}

	/// The prefix of [`crate::Relay::load`] that owns the cache: resolve it, then
	/// hand it to a cluster whose construction can still fail.
	fn attach(
		cache: &Config,
		cluster: crate::cluster::Config,
	) -> anyhow::Result<(crate::cluster::Cluster, crate::cluster::Driver)> {
		let cache = cache.init()?;
		crate::cluster::Cluster::new(crate::cluster::Options::new(cluster).with_cache(cache))
	}

	/// Drive `driver` on its own task, reporting how many of its tasks still run.
	fn drive(mut driver: crate::cluster::Driver) -> Arc<AtomicUsize> {
		let running = Arc::new(AtomicUsize::new(driver.len()));
		let report = running.clone();
		tokio::spawn(crate::task::boxed(kio::wait(move |waiter| {
			let poll = driver.poll(waiter);
			report.store(driver.len(), Ordering::SeqCst);
			poll
		})));
		running
	}

	/// The governor runs in the cluster's driver: its panic fails the driver, which
	/// stops [`Relay::run`](crate::Relay::run), rather than leaving the budget fixed.
	#[tokio::test(start_paused = true)]
	async fn governor_panic_fails_the_driver() {
		let mut cache = governed().init().unwrap();
		cache.governor = Some(async { panic!("injected") }.boxed());
		let (_cluster, driver) =
			crate::cluster::Cluster::new(crate::cluster::Options::default().with_cache(cache)).unwrap();

		let err = driver.run().await.expect_err("the driver kept running");
		assert_eq!(err.to_string(), "cache governor panicked: injected");
	}

	/// A memory sampler the test controls, counting its samples.
	#[derive(Clone, Default)]
	struct Memory {
		available: Arc<AtomicU64>,
		samples: Arc<AtomicUsize>,
	}

	impl Memory {
		fn new(available: u64) -> Self {
			let memory = Self::default();
			memory.available.store(available, Ordering::SeqCst);
			memory
		}

		fn sampler(&self) -> impl FnMut() -> u64 + Send + 'static {
			let memory = self.clone();
			move || {
				memory.samples.fetch_add(1, Ordering::SeqCst);
				memory.available.load(Ordering::SeqCst)
			}
		}

		fn samples(&self) -> usize {
			self.samples.load(Ordering::SeqCst)
		}
	}

	/// A track caching into `pool`, kept with its broadcast.
	fn track(pool: &cache::Pool) -> (moq_net::broadcast::Producer, moq_net::track::Producer) {
		let mut info = moq_net::broadcast::Info::default();
		info.pool = pool.clone();
		let broadcast = moq_net::broadcast::Producer::new(info);
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = broadcast.create_track("t", info).expect("a new track");
		(broadcast, track)
	}

	/// Append one finished group of `size` payload bytes at `key` ms.
	fn append(track: &moq_net::track::Producer, key: u64, size: usize) {
		let at = moq_net::Timestamp::from_millis(key).unwrap();
		let frame = moq_net::frame::Frame::new(at, vec![0u8; size]);
		track.append_group(frame).unwrap().finish().unwrap();
	}

	/// Let the governor run what it is woken for, without moving the clock.
	async fn run() {
		for _ in 0..3 {
			tokio::task::yield_now().await;
		}
	}

	/// The governor re-samples memory once the pool has charged another step, with no
	/// timer: writes short of the step leave it asleep.
	#[tokio::test(start_paused = true)]
	async fn governor_samples_on_each_step_of_growth() {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
		let memory = Memory::new(1 << 40);
		let headroom = 4 * STEP_MIN;
		let governor = tokio::spawn(crate::task::boxed(governor(
			memory.sampler(),
			pool.downgrade(),
			None,
			headroom,
			Pressure::Interval,
		)));
		run().await;
		assert_eq!(memory.samples(), 1, "the governor samples once at start");

		let (_broadcast, track) = track(&pool);
		append(&track, 0, (STEP_MIN / 2) as usize);
		run().await;
		assert_eq!(memory.samples(), 1, "half a step wakes nothing");

		append(&track, 1, (STEP_MIN / 2) as usize);
		run().await;
		assert_eq!(memory.samples(), 2, "a whole step re-samples");

		drop((_broadcast, track));
		drop(pool);
		governor.await.expect("governor should stop, not panic");
	}

	/// A sample finding memory short shrinks the pool, which evicts idle groups at once:
	/// the track never writes again.
	#[tokio::test(start_paused = true)]
	async fn governor_shrink_evicts_idle_groups() {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
		let memory = Memory::new(1 << 40);
		let governor = tokio::spawn(crate::task::boxed(governor(
			memory.sampler(),
			pool.downgrade(),
			None,
			1 << 20,
			Pressure::Interval,
		)));
		run().await;

		let (_broadcast, track) = track(&pool);
		for key in 0..8 {
			append(&track, key, 64 * 1024);
		}
		let cached = pool.used();
		assert!(cached >= 8 * 64 * 1024, "everything cached: {cached}");

		// Memory a quarter MiB short of the headroom: the next sample wants that back.
		memory.available.store((1 << 20) - (256 << 10), Ordering::SeqCst);
		tokio::time::advance(FALLBACK_INTERVAL).await;
		run().await;
		let target = cached - (256 << 10);
		assert_eq!(pool.capacity(), Some(target), "the governor shrank the target");
		assert!(pool.used() <= target, "used {} past the target {target}", pool.used());

		memory.available.store(0, Ordering::SeqCst);
		tokio::time::advance(FALLBACK_INTERVAL).await;
		run().await;
		let used = pool.used();
		assert!(
			(64 * 1024..2 * 64 * 1024).contains(&used),
			"only the live edge stays: {used}"
		);

		drop((_broadcast, track));
		drop(pool);
		governor.await.expect("governor should stop, not panic");
	}

	/// With only the host's PSI trigger armed, the governor still re-samples on the
	/// interval, since the host trigger can miss a stall in the relay's own cgroup. With
	/// the cgroup's trigger armed, PSI alone wakes it.
	#[cfg(target_os = "linux")]
	#[tokio::test(start_paused = true)]
	async fn governor_keeps_the_interval_without_a_cgroup_trigger() {
		for (covers_cgroup, resampled) in [(false, true), (true, false)] {
			let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
			let memory = Memory::new(1 << 40);
			let pressure = Pressure::Psi(psi::Watch::idle(covers_cgroup));
			let governor = tokio::spawn(crate::task::boxed(governor(
				memory.sampler(),
				pool.downgrade(),
				None,
				1 << 20,
				pressure,
			)));
			run().await;
			assert_eq!(memory.samples(), 1, "the governor samples once at start");

			tokio::time::advance(FALLBACK_INTERVAL).await;
			run().await;
			assert_eq!(
				memory.samples(),
				if resampled { 2 } else { 1 },
				"covers_cgroup {covers_cgroup}"
			);

			drop(pool);
			governor.await.expect("governor should stop, not panic");
		}
	}

	#[tokio::test(start_paused = true)]
	async fn governor_stops_when_pool_drops() {
		let pool = cache::Pool::unbounded();
		let governor = tokio::spawn(crate::task::boxed(governor(
			|| 1 << 30,
			pool.downgrade(),
			None,
			1024,
			Pressure::Interval,
		)));

		settle().await;
		assert!(!governor.is_finished(), "governor should run while the pool lives");

		drop(pool);
		governor.await.expect("governor should stop, not panic");
	}

	#[tokio::test(start_paused = true)]
	async fn governor_runs_while_any_pool_clone_lives() {
		let pool = cache::Pool::unbounded();
		let clone = pool.clone();
		let governor = tokio::spawn(crate::task::boxed(governor(
			|| 1 << 30,
			pool.downgrade(),
			None,
			1024,
			Pressure::Interval,
		)));

		drop(pool);
		settle().await;
		assert!(!governor.is_finished(), "a retained pool keeps the governor running");

		drop(clone);
		governor.await.expect("governor should stop, not panic");
	}

	#[tokio::test(start_paused = true)]
	async fn setup_failure_stops_governor() {
		let before = spawned();

		// `--cluster-max-hops 0` is rejected, so the cache is dropped before it is attached.
		let cluster = crate::cluster::Config {
			max_hops: Some(0),
			..Default::default()
		};
		assert!(attach(&governed(), cluster).is_err(), "a hop limit of 0 is rejected");

		settle().await;
		assert_eq!(spawned(), before, "a failed setup should not strand the governor");
	}

	/// The governor and the origin driver both run until the last cluster handle drops.
	#[tokio::test(start_paused = true)]
	async fn last_owner_drop_stops_governor() {
		let (cluster, driver) = attach(&governed(), crate::cluster::Config::default()).unwrap();
		let running = drive(driver);

		settle().await;
		assert_eq!(
			running.load(Ordering::SeqCst),
			2,
			"the cluster should keep the governor running"
		);

		drop(cluster);
		settle().await;
		assert_eq!(
			running.load(Ordering::SeqCst),
			0,
			"the last cluster handle should stop the governor"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn extra_cluster_handle_keeps_governor() {
		let (cluster, driver) = attach(&governed(), crate::cluster::Config::default()).unwrap();
		let running = drive(driver);
		let session = cluster.clone();

		drop(cluster);
		settle().await;
		assert_eq!(
			running.load(Ordering::SeqCst),
			2,
			"a surviving cluster clone keeps the governor"
		);

		drop(session);
		settle().await;
		assert_eq!(
			running.load(Ordering::SeqCst),
			0,
			"the last cluster handle should stop the governor"
		);
	}
}
