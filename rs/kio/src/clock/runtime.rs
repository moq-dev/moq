//! The runtime backend: tokio's clock, paused tokio included. The only module, with
//! the simulator, that reads a host clock.
//!
//! On wasm or without the `runtime` feature there are no tokio timers, and reads fall back to std.
#![expect(
	clippy::disallowed_methods,
	clippy::disallowed_types,
	reason = "this backend is where the host clock is read"
)]

#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
use std::{future::Future, pin::Pin};
use std::{
	sync::OnceLock,
	task::{Context, Poll},
};

#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
use tokio::time as host;

use crate::clock::{Instant, Wall};

/// How far past [`Instant::ZERO`] a runtime clock reads at its origin.
///
/// Like std's since-boot `Instant`, so `now().checked_sub(d)` names a moment before the
/// process started instead of underflowing during its first seconds. 2^32 s
/// (~136 years) outlasts any lookback, and leaves ~448 years of range ahead.
const LEAD: std::time::Duration = std::time::Duration::from_secs(1 << 32);

/// Where every unpaused clock counts from, so instants read on any thread, in any
/// runtime or none, stay comparable.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
static ORIGIN: OnceLock<host::Instant> = OnceLock::new();
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
static ANCHOR: OnceLock<(Instant, Wall)> = OnceLock::new();

/// The origin this context counts from, and a reading of its clock.
///
/// The origin is a real instant captured before the reading, so an unpaused clock
/// never reads below it. A paused tokio runtime's clock starts at the runtime's
/// build, which can precede the origin; that runtime counts from its own first
/// reading instead (see [`paused`]).
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
fn read() -> (host::Instant, host::Instant) {
	let origin = *ORIGIN.get_or_init(|| host::Instant::from_std(std::time::Instant::now()));
	let reading = host::Instant::now();
	let origin = paused::origin(origin, reading);
	(origin, reading)
}

#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
pub(crate) fn now() -> Instant {
	let (origin, reading) = read();
	Instant::from_origin(LEAD + reading.duration_since(origin))
}

pub(crate) fn wall() -> Wall {
	let since = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.expect("the host wall clock reads before 1970");
	Wall::UNIX_EPOCH + since
}

/// The difference between a clock that counts sleep and the one std's `Instant` reads.
#[cfg(all(
	feature = "unsafe",
	any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
pub(crate) fn suspended() -> std::time::Duration {
	#[cfg(any(target_os = "linux", target_os = "android"))]
	let (sleeping, awake) = (libc::CLOCK_BOOTTIME, libc::CLOCK_MONOTONIC);
	// mach_continuous_time and mach_absolute_time, respectively.
	#[cfg(target_vendor = "apple")]
	let (sleeping, awake) = (libc::CLOCK_MONOTONIC_RAW, libc::CLOCK_UPTIME_RAW);

	// A preemption between reads would count as sleep, and callers keep the largest gap.
	// Bracket the sleeping clock and err short by at most the tightest bracket.
	let sample = |_| {
		let before = host_clock(awake);
		let ahead = host_clock(sleeping);
		let after = host_clock(awake);
		(after.saturating_sub(before), ahead.saturating_sub(after))
	};
	let (_, gap) = (0..3)
		.map(sample)
		.min_by_key(|&(bracket, _)| bracket)
		.expect("three samples");
	gap
}

/// The host clock `id`, since whatever moment it counts from.
#[cfg(all(
	feature = "unsafe",
	any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
pub(super) fn host_clock(id: libc::clockid_t) -> std::time::Duration {
	let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
	// SAFETY: `time` is writable, aligned storage for one `timespec`, which outlives the call.
	let status = unsafe { libc::clock_gettime(id, time.as_mut_ptr()) };
	assert_eq!(status, 0, "unsupported host clock: {}", std::io::Error::last_os_error());
	// SAFETY: `clock_gettime` returned success, so it filled in `time`.
	let time = unsafe { time.assume_init() };
	std::time::Duration::new(
		time.tv_sec.try_into().expect("the host clock reads below zero"),
		time.tv_nsec.try_into().expect("the host clock reads below zero"),
	)
}

/// Windows already counts sleep in `Instant`. Other hosts offer no clock that tells, and
/// reading one takes `unsafe`, so builds without that feature report none (0.23 drops the feature).
#[cfg(not(all(
	feature = "unsafe",
	any(target_os = "linux", target_os = "android", target_vendor = "apple")
)))]
pub(crate) fn suspended() -> std::time::Duration {
	std::time::Duration::ZERO
}

/// The wall time on the current runtime's clock.
///
/// A paused runtime maps its instants through one fixed anchor, so its wall time moves exactly
/// as they do. A running one counting from the shared origin follows the host's wall time,
/// corrections included, moved by however far an earlier pause or advance left its clock from the
/// host's. One counting from its own origin keeps its anchor even once resumed.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
pub(crate) fn runtime_wall() -> Wall {
	// Before the anchor: a resumed runtime counting from its own origin follows the host's too.
	guard::wall_read(WALL_READ);
	// Before a running clock's fresh anchor, so a later read never maps to an earlier wall time.
	let now = now();
	let (instant, wall) = match paused::anchor() {
		// A paused runtime counting from its own origin shares no scale with the host's instants.
		Some(own) => own,
		None if running() => (real_now(), wall()),
		// Pairing two host reads afresh would leak the time between them into a frozen clock.
		None => shared_anchor(),
	};
	match now.checked_duration_since(instant) {
		Some(ahead) => wall.saturating_add(ahead),
		None => wall.checked_sub(instant - now).unwrap_or(wall),
	}
}

/// Whether the calling runtime's tokio clock runs, as opposed to paused.
///
/// Tokio does not say, so this sees whether its clock moves, waiting for std's to tick if it
/// has not yet, which tells even a clock paused an instant ago.
///
/// A running clock, resumed included, moves with std's, so between two reads it moves by
/// no more than std's bracket around them. A paused clock moves only when an advance jumps
/// it to a timer deadline, which another thread reading a captured clock can observe
/// mid-read; such a jump is a whole timer tick, far wider than the bracket.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
fn running() -> bool {
	let start = std::time::Instant::now();
	let first = host::Instant::now();
	let mut moved = host::Instant::now().saturating_duration_since(first);
	if moved.is_zero() {
		let after = std::time::Instant::now();
		while std::time::Instant::now() == after {
			std::hint::spin_loop();
		}
		moved = host::Instant::now().saturating_duration_since(first);
	}
	!moved.is_zero() && moved <= start.elapsed()
}

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
pub(crate) fn runtime_wall() -> Wall {
	host_wall()
}

/// The host's wall time, read where a test asked for the ambient clock's.
///
/// Denied even on a paused runtime: a host capture reads the host's wall wherever it is read.
pub(crate) fn host_wall() -> Wall {
	guard::host_wall_read(WALL_READ);
	wall()
}

const WALL_READ: &str = "the wall time was read from the host clock";
/// An origin pins the host's wall time to an instant, so reading it maps instants onto the
/// host's wall time as a wall read does.
const ORIGIN_READ: &str = "the clock's origin was read from the host clock";

/// The ambient clock's origin: the paused runtime's own, or the one every unpaused clock shares.
///
/// Guarded as a wall read: a paused runtime's origin starts from the host's wall time but its
/// instants move only when told.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
pub(crate) fn anchor() -> (Instant, Wall) {
	guard::wall_read(ORIGIN_READ);
	if let Some(anchor) = paused::anchor() {
		return anchor;
	}
	shared_anchor()
}

/// The anchor every clock counting from [`ORIGIN`] shares.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
fn shared_anchor() -> (Instant, Wall) {
	*ANCHOR.get_or_init(|| (real_now(), wall()))
}

/// [`now`] from the host's real clock, so an advanced paused runtime sharing the
/// origin cannot skew the anchor every unpaused caller maps through.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
fn real_now() -> Instant {
	let origin = ORIGIN.get_or_init(|| host::Instant::from_std(std::time::Instant::now()));
	Instant::from_origin(LEAD + std::time::Instant::now().saturating_duration_since(origin.into_std()))
}

/// The host clock every unpaused runtime and plain thread shares, whichever runtime reads it.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
pub(crate) fn host_now() -> Instant {
	real_now()
}

/// Without the runtime there are no paused runtimes, so the clock is the host's.
#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
pub(crate) fn host_now() -> Instant {
	now()
}

/// The host origin even when the surrounding runtime is paused.
pub(super) fn host_anchor() -> (Instant, Wall) {
	#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
	{
		guard::host_wall_read(ORIGIN_READ);
		shared_anchor()
	}
	#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
	anchor()
}

pub(super) use guard::live_fired;

/// The std instant the runtime clock counts from, as [`read`] picks it.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
fn std_base() -> std::time::Instant {
	read().0.into_std()
}

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
fn std_base() -> std::time::Instant {
	std_origin().0
}

/// `at` on std's clock, through the origin the runtime clock counts from.
pub(crate) fn into_std(at: Instant) -> Option<std::time::Instant> {
	let base = std_base();
	match at.since_origin().checked_sub(LEAD) {
		Some(after) => base.checked_add(after),
		None => base.checked_sub(LEAD - at.since_origin()),
	}
}

/// The inverse of [`into_std`], saturating at the clock's range.
pub(crate) fn from_std(at: std::time::Instant) -> Instant {
	let base = std_base();
	let lead = Instant::from_origin(LEAD);
	match at.checked_duration_since(base) {
		Some(after) => lead.checked_add(after).unwrap_or(Instant::MAX),
		None => lead.checked_sub(base - at).unwrap_or(Instant::ZERO),
	}
}

/// A host timer for `at`, on the origin it was created with.
#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
pub(crate) struct Timer {
	origin: host::Instant,
	sleep: Pin<Box<host::Sleep>>,
	/// When it was last armed, so firing can tell whether it waited.
	armed: host::Instant,
}

#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
impl Timer {
	pub(crate) fn new(at: Instant) -> Self {
		let (origin, armed) = read();
		Self {
			origin,
			sleep: Box::pin(host::sleep_until(origin + at.since_origin().saturating_sub(LEAD))),
			armed,
		}
	}

	pub(crate) fn reset(&mut self, at: Instant) {
		self.armed = host::Instant::now();
		self.sleep
			.as_mut()
			.reset(self.origin + at.since_origin().saturating_sub(LEAD));
	}

	pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
		// Checked first, so a reached deadline fires at once rather than at the
		// host timer's next tick.
		if host::Instant::now() < self.sleep.deadline() {
			std::task::ready!(self.sleep.as_mut().poll(cx));
		}
		if let Some(waited) = self.sleep.deadline().checked_duration_since(self.armed)
			&& !waited.is_zero()
		{
			guard::fired(waited);
		}
		Poll::Ready(())
	}
}

/// Let timers wait on, and wall reads come from, the host clock in this process, as real I/O
/// does: real sockets, devices, or processes.
///
/// With `KIO_DENY_HOST_TIMERS=1` in the environment, a timer that waits on the host clock, and
/// with `KIO_DENY_HOST_WALL=1`, a read of the ambient wall time or origin that resolves to the
/// host's, exits the process with a failure unless it called this. It lasts for the process, which is one test under nextest.
pub fn host_time() {
	guard::ALLOWED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Fails a test that waits on, or reads the wall time of, the host clock, each switched on by
/// its own variable in the environment.
///
/// Live deadlines always use host time, even on paused tokio. Paused tokio's own timers,
/// the simulator, a [`Manual`](crate::clock::Manual) clock, and a [`Deadlines`](crate::clock::Deadlines)
/// queue all move only when told. A watchdog that its future beats never fires, so
/// only waits that ran out count: a negative proof, a settle sleep, a real interval.
/// A wall read counts whenever it reaches the host's wall clock, since it then moves with the
/// host rather than with the test's instants; a paused runtime's wall time starts from the host's
/// but moves only with its instants. A [`Deadlines`](crate::clock::Deadlines) queue with no
/// installed clock reads the host's too.
mod guard {
	use std::{
		io::Write,
		sync::{
			OnceLock,
			atomic::{AtomicBool, Ordering},
		},
	};

	/// The variable that denies waits on the host clock, which the repository's test runner sets.
	const TIMERS: &str = "KIO_DENY_HOST_TIMERS";
	/// The variable that denies reads of the host's wall time.
	const WALL: &str = "KIO_DENY_HOST_WALL";

	pub(super) static ALLOWED: AtomicBool = AtomicBool::new(false);

	/// Whether `var` is set, read once per process.
	fn set(var: &'static str, cell: &OnceLock<bool>) -> bool {
		*cell.get_or_init(|| match std::env::var_os(var) {
			None => false,
			Some(value) if value == "1" => true,
			Some(value) => panic!("{var} must be 1 or unset, not {value:?}"),
		})
	}

	/// Whether a use of the host clock that the environment `denied` fails this process.
	fn denies(denied: bool) -> bool {
		denied && !ALLOWED.load(Ordering::Relaxed)
	}

	fn wall_denied() -> bool {
		static DENIED: OnceLock<bool> = OnceLock::new();
		denies(set(WALL, &DENIED))
	}

	fn timers_denied() -> bool {
		static DENIED: OnceLock<bool> = OnceLock::new();
		denies(set(TIMERS, &DENIED))
	}

	/// A live queue only stores future arms, even inside a paused runtime.
	pub(in crate::clock) fn live_fired() {
		if timers_denied() {
			exit(
				TIMERS,
				"a live deadline fired on the host clock",
				"or await the event it waits for",
			);
		}
	}

	/// A host timer that waited `waited` fired.
	#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
	pub(super) fn fired(waited: std::time::Duration) {
		if timers_denied() && super::running() {
			exit(
				TIMERS,
				&format!("a {waited:?} timer fired on the host clock"),
				"or await the event it waits for",
			);
		}
	}

	/// The ambient wall time was read, which is the host's unless the runtime is paused.
	#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
	pub(super) fn wall_read(what: &str) {
		if wall_denied() && super::running() {
			wall_exit(what);
		}
	}

	/// The host's wall time was read.
	pub(super) fn host_wall_read(what: &str) {
		if wall_denied() {
			wall_exit(what);
		}
	}

	fn wall_exit(what: &str) -> ! {
		exit(
			WALL,
			what,
			"(a `Deadlines` queue needs its own, from `Deadlines::with_wall`, or one installed, and a \
			 `Clock` captured outside it reads the host's, so capture it inside), or take the wall time \
			 or origin from the caller",
		)
	}

	fn exit(var: &str, what: &str, instead: &str) -> ! {
		// Exit rather than panic: a panic in a spawned task never reaches the test. Exit rather
		// than abort: an abort hands the host's crash reporter (apport, systemd-coredump,
		// ReportCrash) a core dump, which costs about a second each and serializes.
		// Written to the handle, since libtest's capture of `eprintln!` dies with the process.
		let _ = writeln!(
			std::io::stderr(),
			"kio: {what}, which {var}=1 denies.\n\
			 Run the test on a mocked clock (`#[tokio::test(start_paused = true)]`, `#[kio::test]`, \
			 or `kio::clock::Manual`) {instead}. A test on \
			 real sockets, devices, or processes calls `kio::clock::host_time()`, and clears \
			 KIO_DENY_HOST_TIMERS and KIO_DENY_HOST_WALL from any process it spawns.\n{}",
			std::backtrace::Backtrace::force_capture()
		);
		// libtest's exit code for a failed run.
		std::process::exit(101);
	}
}

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
static STD_ORIGIN: OnceLock<(std::time::Instant, Wall)> = OnceLock::new();

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
fn std_origin() -> (std::time::Instant, Wall) {
	*STD_ORIGIN.get_or_init(|| (std::time::Instant::now(), wall()))
}

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
pub(crate) fn now() -> Instant {
	Instant::from_origin(LEAD + std_origin().0.elapsed())
}

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
pub(crate) fn anchor() -> (Instant, Wall) {
	guard::host_wall_read(ORIGIN_READ);
	(Instant::from_origin(LEAD), std_origin().1)
}

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
pub(crate) struct Timer;

#[cfg(any(not(feature = "runtime"), target_family = "wasm"))]
impl Timer {
	pub(crate) fn new(_: Instant) -> Self {
		panic!("the kio `runtime` feature is disabled")
	}

	pub(crate) fn reset(&mut self, _: Instant) {
		panic!("the kio `runtime` feature is disabled")
	}

	pub(crate) fn poll(&mut self, _: &mut Context<'_>) -> Poll<()> {
		panic!("the kio `runtime` feature is disabled")
	}
}

#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
mod paused {
	use std::{
		collections::HashMap,
		sync::{
			LazyLock, Mutex,
			atomic::{AtomicBool, Ordering},
		},
	};

	use super::host;
	use crate::clock::{Instant, Wall};

	/// A paused runtime counting from its own origin.
	struct Own {
		/// The first reading it counts from.
		origin: host::Instant,
		/// Its own [`anchor`], since its instants share no scale with [`ANCHOR`](super::ANCHOR).
		anchor: Option<(Instant, Wall)>,
	}

	/// Paused runtimes whose clock started before [`ORIGIN`](super::ORIGIN). Only test
	/// runtimes land here: an unpaused clock never reads below the origin. Never
	/// pruned; one entry per such runtime.
	static OWN: LazyLock<Mutex<HashMap<tokio::runtime::Id, Own>>> = LazyLock::new(Default::default);
	/// Whether [`OWN`] has any entry, so production reads skip its lock.
	static ANY: AtomicBool = AtomicBool::new(false);

	pub(super) fn origin(origin: host::Instant, reading: host::Instant) -> host::Instant {
		if reading >= origin && !ANY.load(Ordering::Acquire) {
			return origin;
		}
		let Ok(runtime) = tokio::runtime::Handle::try_current() else {
			assert!(reading >= origin, "a clock outside any runtime read before the origin");
			return origin;
		};
		let mut own = OWN.lock().unwrap();
		if let Some(own) = own.get(&runtime.id()) {
			return own.origin;
		}
		if reading >= origin {
			return origin;
		}
		own.insert(
			runtime.id(),
			Own {
				origin: reading,
				anchor: None,
			},
		);
		ANY.store(true, Ordering::Release);
		reading
	}

	/// The anchor of the calling runtime, if it counts from its own origin.
	pub(super) fn anchor() -> Option<(Instant, Wall)> {
		// Read first: it registers a runtime whose clock starts before the origin.
		let now = super::now();
		if !ANY.load(Ordering::Acquire) {
			return None;
		}
		let runtime = tokio::runtime::Handle::try_current().ok()?;
		let mut own = OWN.lock().unwrap();
		let own = own.get_mut(&runtime.id())?;
		Some(*own.anchor.get_or_insert_with(|| (now, super::wall())))
	}
}

#[cfg(all(test, feature = "runtime", not(target_family = "wasm")))]
pub(super) mod tests {
	use std::time::Duration;

	/// Paused tokio time moves `now()` and nothing else does, so measurements
	/// beside a tokio sleep agree with it.
	#[test]
	fn paused_tokio_drives_the_clock() {
		// Built before anything reads the clock, so in a fresh process its paused
		// clock starts before the origin and it counts from its own.
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap();
		let _ = crate::clock::now();
		runtime.block_on(async {
			let start = crate::clock::now();
			crate::clock::sleep(Duration::from_secs(5)).await;
			assert_eq!(crate::clock::now(), start.saturating_add(Duration::from_secs(5)));
			tokio::time::advance(Duration::from_secs(60)).await;
			assert_eq!(crate::clock::now(), start.saturating_add(Duration::from_secs(65)));
			let at = crate::clock::sleep_until(start.saturating_add(Duration::from_secs(70)));
			assert_eq!(at.deadline(), start.saturating_add(Duration::from_secs(70)));
			at.await;
			assert_eq!(crate::clock::now(), start.saturating_add(Duration::from_secs(70)));
		});
	}

	/// A paused runtime's wall time moves with its instants, and an unpaused one's is the host's.
	#[test]
	#[cfg_attr(miri, ignore = "reads the wall clock, which Miri's isolation refuses")]
	fn a_paused_runtimes_wall_time_moves_with_it() {
		let paused = || {
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
		};
		// In a fresh process the first starts before the shared origin and counts from its own.
		// The second starts after it, as any later test's runtime in the process does.
		let first = paused();
		let _ = crate::clock::now();
		for runtime in [first, paused()] {
			runtime.block_on(async {
				let clock = crate::clock::Clock::current();
				let start = crate::clock::wall();
				let (instant, wall) = crate::clock::origin();
				assert_eq!(
					start.saturating_duration_since(wall),
					crate::clock::now().saturating_duration_since(instant)
				);
				for hours in 0..3 {
					let expected = start + Duration::from_secs(3600 * hours);
					for _ in 0..1_000 {
						assert_eq!(crate::clock::wall(), expected);
						assert_eq!(clock.wall(), expected);
					}
					tokio::time::advance(Duration::from_secs(3600)).await;
				}
			});
		}

		// This half tests the host clock itself.
		crate::clock::host_time();
		let host = super::wall();
		let ambient = crate::clock::wall();
		assert!(ambient.saturating_duration_since(host) < Duration::from_secs(1));
		assert!(host.saturating_duration_since(ambient) < Duration::from_millis(1));
	}

	/// Pausing freezes the wall time from the very first read, while tokio's clock still reads
	/// within nanoseconds of the host's, and resuming follows the host again.
	#[test]
	#[cfg_attr(miri, ignore = "reads the wall clock, which Miri's isolation refuses")]
	fn pausing_mid_run_freezes_the_wall_time() {
		// The resumed half reads the host clock.
		crate::clock::host_time();
		// Built after the origin, so it counts from the shared origin.
		let _ = crate::clock::now();
		real().block_on(async {
			for _ in 0..1_000 {
				tokio::time::pause();
				let frozen = crate::clock::wall();
				for _ in 0..10 {
					assert_eq!(crate::clock::wall(), frozen);
				}
				tokio::time::resume();
				assert!(super::running());
			}
			tokio::time::pause();
			tokio::time::advance(Duration::from_secs(3600)).await;
			tokio::time::resume();
			let ahead = crate::clock::wall().saturating_duration_since(super::wall());
			assert!(
				ahead.abs_diff(Duration::from_secs(3600)) < Duration::from_secs(1),
				"{ahead:?}"
			);
		});
	}

	/// A paused runtime counting from its own origin anchors on its own clock, not
	/// on one another runtime advanced.
	#[test]
	#[cfg_attr(miri, ignore = "re-runs itself in a fresh process, which Miri cannot spawn")]
	fn paused_runtimes_own_their_anchors() {
		// A fresh process keeps other tests from taking the shared origin first.
		if !test_env::Env::default().set("MOQ_CLOCK_TEST_ORIGIN", "fresh").isolate() {
			return;
		}
		assert!(super::ORIGIN.get().is_none());
		let paused = || {
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
		};
		// Built before the shared origin, so each counts from its own origin.
		let first = paused();
		let second = paused();
		let _ = crate::clock::now();
		first.block_on(async {
			assert_eq!(crate::clock::now(), crate::clock::Instant::from_origin(super::LEAD));
			tokio::time::advance(Duration::from_secs(60)).await;
			let _ = crate::clock::origin();
		});
		second.block_on(async {
			assert_eq!(crate::clock::now(), crate::clock::Instant::from_origin(super::LEAD));
			let (instant, _) = crate::clock::origin();
			assert_eq!(instant, crate::clock::now());
		});
	}

	/// A paused runtime sharing the origin cannot skew the anchor of unpaused
	/// callers by advancing its clock before the anchor is first taken.
	#[test]
	#[cfg_attr(miri, ignore = "reads the wall clock, which Miri's isolation refuses")]
	fn a_later_paused_runtime_does_not_skew_the_anchor() {
		let _ = crate::clock::now();
		// Built after the origin, so it counts from the shared origin.
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap();
		runtime.block_on(async {
			let _ = crate::clock::now();
			tokio::time::advance(Duration::from_secs(3_600)).await;
			let _ = crate::clock::origin();
		});
		// The anchor unpaused callers read, without reading it on the host clock.
		let (instant, _) = *super::ANCHOR.get().expect("the paused read took the shared anchor");
		assert!(
			instant <= crate::clock::now(),
			"{instant:?} > {:?}",
			crate::clock::now()
		);
	}

	/// On a running clock, a converted instant is the same moment on std's clock.
	#[test]
	#[expect(clippy::disallowed_methods, reason = "the test compares against std's clock")]
	fn std_conversion_is_exact_on_a_running_clock() {
		let before = std::time::Instant::now();
		let now = crate::clock::now();
		let after = std::time::Instant::now();
		let host = now.into_std();
		assert!(before <= host && host <= after, "{before:?} <= {host:?} <= {after:?}");
		assert_eq!(crate::clock::Instant::from_std(host), now);
		let earlier = now.saturating_sub(Duration::from_secs(3_600));
		assert_eq!(crate::clock::Instant::from_std(earlier.into_std()), earlier);
	}

	/// On paused tokio, converted instants keep the time between them.
	#[test]
	fn std_conversion_keeps_paused_durations() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap();
		runtime.block_on(async {
			let start = crate::clock::now();
			let host = start.into_std();
			tokio::time::advance(Duration::from_secs(60)).await;
			let later = crate::clock::now();
			assert_eq!(later.into_std() - host, Duration::from_secs(60));
			assert_eq!(
				crate::clock::Instant::from_std(host + Duration::from_secs(5)),
				start.saturating_add(Duration::from_secs(5))
			);
		});
	}

	/// A std instant past the clock's range saturates instead of wrapping.
	#[test]
	fn std_conversion_saturates() {
		let now = crate::clock::now();
		let far = now.into_std() + Duration::from_secs(1 << 40);
		assert!(crate::clock::Instant::from_std(far) > now.saturating_add(Duration::from_secs(1 << 33)));
	}

	/// A fresh clock names moments before the process started, as std's does, so
	/// looking back from startup never underflows.
	#[test]
	fn startup_reads_can_look_back() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap();
		runtime.block_on(async {
			let now = crate::clock::now();
			assert!(now.checked_sub(Duration::from_secs(3_600)).is_some(), "{now:?}");
		});
		assert!(crate::clock::now().checked_sub(Duration::from_secs(3_600)).is_some());
	}

	/// Set in the child process [`guard`] starts, which runs the case itself.
	const GUARD_CHILD: &str = "KIO_GUARD_TEST_CHILD";

	const TIMERS: Option<&str> = Some("KIO_DENY_HOST_TIMERS");
	const WALL: Option<&str> = Some("KIO_DENY_HOST_WALL");

	/// Run `case` in a child process that denies host timers and wall reads, and assert which
	/// guard's variable exited it, if any. In that child, run `case` and return.
	///
	/// Call it from the test's own thread, which libtest names after the test.
	pub(in crate::clock) fn guard(exits: Option<&str>, case: fn()) {
		guard_with(exits, case, |_| {});
	}

	/// [`guard`] for a case that waits on the host clock on purpose, which a deterministic
	/// runner's preload would abort before the guard sees it.
	fn guard_host_wait(exits: Option<&str>, case: fn()) {
		guard_with(exits, case, strip_preload);
	}

	/// Start `command` without the libraries a test runner preloads into this process.
	fn strip_preload(command: &mut std::process::Command) {
		command.env_remove("LD_PRELOAD").env_remove("DYLD_INSERT_LIBRARIES");
	}

	fn guard_with(exits: Option<&str>, case: fn(), configure: fn(&mut std::process::Command)) {
		if std::env::var_os(GUARD_CHILD).is_some() {
			case();
			return;
		}
		let test = std::thread::current()
			.name()
			.expect("guard runs on the test's own thread")
			.to_owned();
		let mut command = std::process::Command::new(std::env::current_exe().unwrap());
		command
			.args([&test, "--exact", "--test-threads=1"])
			.env("KIO_DENY_HOST_TIMERS", "1")
			.env("KIO_DENY_HOST_WALL", "1")
			.env(GUARD_CHILD, "1");
		configure(&mut command);
		let output = command.output().unwrap();
		let stdout = String::from_utf8_lossy(&output.stdout);
		let stderr = String::from_utf8_lossy(&output.stderr);
		assert!(stdout.contains("running 1 test"), "no test named {test}: {stdout}");
		let exited = ["KIO_DENY_HOST_TIMERS", "KIO_DENY_HOST_WALL"]
			.into_iter()
			.find(|var| stderr.contains(&format!("{var}=1 denies")));
		// 101, not a signal: an abort would hand the host's crash reporter a core dump.
		let code = if exited.is_some() { 101 } else { 0 };
		assert_eq!(output.status.code(), Some(code), "{stdout}{stderr}");
		assert_eq!(exited, exits, "{stdout}{stderr}");
	}

	#[test]
	fn strip_preload_removes_only_the_preload() {
		let mut command = std::process::Command::new("unused");
		command
			.env("LD_PRELOAD", "preload.so")
			.env("DYLD_INSERT_LIBRARIES", "preload.dylib")
			.env("KIO_DENY_HOST_TIMERS", "1");
		strip_preload(&mut command);
		let envs: std::collections::BTreeMap<_, _> = command.get_envs().collect();
		let expected = [
			("DYLD_INSERT_LIBRARIES", None),
			("KIO_DENY_HOST_TIMERS", Some("1")),
			("LD_PRELOAD", None),
		]
		.map(|(key, value)| (key.as_ref(), value.map(std::ffi::OsStr::new)));
		assert_eq!(envs, std::collections::BTreeMap::from(expected));
	}

	fn real() -> tokio::runtime::Runtime {
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap()
	}

	/// Sleep on the host clock until a sleep waits. One descheduled past its deadline
	/// before it is armed fires without waiting, so returning means none did.
	async fn sleep_until_one_waits() {
		for _ in 0..1_000 {
			crate::clock::sleep(Duration::from_millis(1)).await;
		}
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_wait_on_the_host_clock_exits() {
		guard_host_wait(TIMERS, || {
			real().block_on(sleep_until_one_waits());
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_real_interval_exits() {
		guard_host_wait(TIMERS, || {
			real().block_on(async {
				let mut interval = crate::clock::interval(Duration::from_millis(1));
				interval.set_missed_tick_behavior(crate::clock::MissedTickBehavior::Delay);
				// A descheduled tick re-arms already due and fires without waiting, so tick
				// until one waits; returning means none did.
				for _ in 0..1_000 {
					interval.tick().await;
				}
			});
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_resumed_runtime_exits() {
		guard_host_wait(TIMERS, || {
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
				.block_on(async {
					tokio::time::advance(Duration::from_secs(3_600)).await;
					tokio::time::resume();
					sleep_until_one_waits().await;
				});
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_wait_in_a_spawned_task_exits() {
		guard_host_wait(TIMERS, || {
			let runtime = real();
			let task = runtime.spawn(sleep_until_one_waits());
			// The task's panic would reach the test only through its handle.
			let _ = runtime.block_on(task);
		});
	}

	/// A first interval tick, a zero sleep, and a watchdog its future beats.
	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn waits_that_never_run_out_pass() {
		guard(None, || {
			real().block_on(async {
				crate::clock::interval(Duration::from_secs(1)).tick().await;
				crate::clock::sleep(Duration::ZERO).await;
				let mut sleep = std::pin::pin!(crate::clock::sleep(Duration::from_secs(3_600)));
				sleep.as_mut().reset(crate::clock::now());
				sleep.await;
				crate::clock::timeout(Duration::from_secs(3_600), tokio::task::yield_now())
					.await
					.unwrap();
			});
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_paused_runtime_passes() {
		guard(None, || {
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
				.block_on(async { crate::clock::sleep(Duration::from_secs(3_600)).await });
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn an_allowed_wait_passes() {
		guard_host_wait(None, || {
			crate::clock::host_time();
			real().block_on(async { crate::clock::sleep(Duration::from_millis(1)).await });
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_host_wall_read_exits() {
		guard(WALL, || {
			let _ = crate::clock::wall();
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_host_wall_read_on_a_running_runtime_exits() {
		guard(WALL, || {
			let _ = real().block_on(async { crate::clock::Clock::current().wall() });
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_host_wall_read_through_a_capture_exits() {
		guard(WALL, || {
			let deadlines = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
			let clock = {
				let _entered = deadlines.enter();
				crate::clock::Clock::current()
			};
			let _ = clock.wall();
		});
	}

	/// A host capture reads the host's wall time even on a paused runtime.
	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_host_capture_read_on_a_paused_runtime_exits() {
		guard(WALL, || {
			let clock = crate::clock::Clock::current();
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
				.block_on(async {
					let _ = clock.wall();
				});
		});
	}

	/// A resumed runtime counting from its own origin follows the host's wall time.
	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_wall_read_on_a_resumed_runtime_exits() {
		guard(WALL, || {
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
				.block_on(async {
					let _ = crate::clock::now();
					tokio::time::resume();
					let _ = crate::clock::wall();
				});
		});
	}

	/// An origin maps instants onto the host's wall time, as a wall read does. A bare queue
	/// falls through every installed clock to the host's.
	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn an_origin_read_in_a_bare_queue_exits() {
		guard(WALL, || {
			let deadlines = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
			let _entered = deadlines.enter();
			let _ = crate::clock::origin();
		});
	}

	/// A queue with no installed clock reads the host's wall time.
	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_wall_read_in_a_bare_queue_exits() {
		guard(WALL, || {
			let deadlines = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
			let _entered = deadlines.enter();
			let _ = crate::clock::wall();
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_wall_read_on_a_paused_runtime_passes() {
		guard(None, || {
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
				.block_on(async {
					let _ = crate::clock::wall();
					let _ = crate::clock::Clock::current().wall();
					let _ = crate::clock::origin();
				});
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_wall_read_on_a_manual_clock_passes() {
		guard(None, || {
			let runtime = real();
			let _clock = crate::clock::Manual::new().install(runtime.handle());
			let deadlines = runtime.block_on(async {
				let _ = crate::clock::wall();
				crate::clock::Deadlines::new(crate::clock::now())
			});
			// A queue made on the runtime reads its installed clock from any thread.
			let _entered = deadlines.enter();
			let _ = crate::clock::wall();
			let _ = crate::clock::Clock::current().wall();
			let _ = crate::clock::origin();
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_wall_read_in_the_simulator_passes() {
		guard(None, || {
			crate::clock::sim::run(async {
				let _ = crate::clock::wall();
				let _ = crate::clock::Clock::current().wall();
				let _ = crate::clock::origin();
			});
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn an_allowed_wall_read_passes() {
		guard(None, || {
			crate::clock::host_time();
			let _ = crate::clock::wall();
			let _ = crate::clock::origin();
			let deadlines = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
			let _entered = deadlines.enter();
			let _ = crate::clock::wall();
		});
	}

	/// Every worker of a multi-thread runtime, and a thread outside any runtime,
	/// count from one origin.
	#[test]
	fn threads_share_one_origin() {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(4)
			.enable_time()
			.build()
			.unwrap();
		let before = crate::clock::now();
		let reads = runtime.block_on(async {
			let tasks: Vec<_> = (0..16).map(|_| tokio::spawn(async { crate::clock::now() })).collect();
			let mut reads = Vec::new();
			for task in tasks {
				reads.push(task.await.unwrap());
			}
			reads
		});
		let after = crate::clock::now();
		for read in reads {
			assert!(before <= read && read <= after, "{before:?} <= {read:?} <= {after:?}");
		}
	}
}
