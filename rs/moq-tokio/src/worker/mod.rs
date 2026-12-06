//! Thread-per-core QUIC workers.
//!
//! A `Server` on a work-stealing runtime serves every connection off one UDP
//! socket: every packet can cross threads, and every wakeup is a candidate
//! context switch. `Workers` is the opposite shape. Each member is a thread of
//! its own, optionally pinned to a core, running a `current_thread` runtime and
//! owning one socket in a `SO_REUSEPORT` group. A connection lands
//! on one worker and stays there, so the locks its driver and its session take
//! are uncontended and nothing is stolen.
//!
//! Packets reach their worker by connection ID rather than by address, so a
//! client that migrates (a NAT rebinding, a network change) stays with the
//! worker that owns its connection rather than landing on one that has never
//! heard of it.
//!
//! [`Config`] is just the shape of a group, so it compiles wherever the crate
//! does: a caller may be handing the same count and pinning to a runtime of its
//! own. The group itself binds QUIC sockets, so it needs a QUIC backend and is
//! absent without one.

// Everything but the knobs: a group binds and serves QUIC, so it needs a backend
// to bind with.
mod group;

pub use group::{Group, Member, Spawner, Workers};

/// How many QUIC workers to run, and whether to pin them.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Config {
	/// How many workers to run, each with a thread and a socket of its own.
	pub count: std::num::NonZeroU16,

	/// Pin each worker to a CPU core, defaulting to off.
	///
	/// The mode's measured win comes from each worker owning a socket and a
	/// runtime, not from pinning: on a single-socket machine, pinned and unpinned
	/// benchmark inside run-to-run noise of each other. Pinning stops the
	/// scheduler migrating a busy worker, which may matter on a multi-socket or
	/// NUMA machine with the cores to itself. Every group pins worker *i* to the
	/// *i*th core, so two groups on a host, or one limited to fewer CPUs than the
	/// host has, would crowd onto the first cores.
	pub pin: bool,
}

impl Config {
	/// `count` workers, unpinned.
	pub fn new(count: std::num::NonZeroU16) -> Self {
		Self { count, pin: false }
	}

	/// One unpinned worker per core this process may use, honoring cgroup quotas, up to
	/// the most a group can steer packets to.
	pub fn auto() -> Self {
		let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
		let max = kuic_sock::shard::MAX_SHARDS;
		let count = u16::try_from(cores).map_or(max, |cores| cores.min(max));
		Self::new(std::num::NonZeroU16::new(count).expect("at least one core"))
	}
}
