//! Test support, enabled by the `sim` feature: a seeded, impaired network path, a
//! rate-limited bottleneck queue, then random loss, duplication, jitter, and reordering
//!
//! The crate's own tests drive two endpoints across a [`Link`] each way, and drivers that
//! run QUIC on kio's simulator with no sockets use it too. [`Rules`] checks what crosses it
//! against QUIC's rules. With the `_fuzz` feature, `Clock` gives a driver that hands endpoints explicit
//! instants the wall time to match. It tracks the crate's internals, so it can change in any release.

use rand::{RngExt, rngs::StdRng};

use crate::{Duration, Instant};

mod rules;

pub use rules::{Rules, Violation};

/// The ambient clock for a driver that hands endpoints explicit instants, so the wall time they
/// stamp and check tokens with moves with those instants rather than with the host's.
///
/// Only [`kio::clock::now`] and [`kio::clock::wall`] follow it; [`kio::clock::origin`] does not.
#[cfg(any(test, feature = "_fuzz"))]
pub struct Clock {
	deadlines: kio::clock::Deadlines,
	/// The instant the wall time reads [`kio::clock::Manual::WALL_START`] at
	epoch: Instant,
}

#[cfg(any(test, feature = "_fuzz"))]
thread_local! {
	/// The manual clock every [`Clock`] on the thread sets the wall time of as it enters, so a
	/// driver making a clock per run, as a fuzz target does, installs one per thread rather than
	/// one per run. Its runtime only carries the install, and is never dropped.
	static WALL: (&'static tokio::runtime::Runtime, kio::clock::Installed) = {
		let runtime: &'static _ = Box::leak(Box::new(tokio::runtime::Builder::new_current_thread().build().unwrap()));
		(runtime, kio::clock::Manual::new().install(runtime.handle()))
	};
}

#[cfg(any(test, feature = "_fuzz"))]
impl Clock {
	/// A clock at `now`, whose wall time reads [`kio::clock::Manual::WALL_START`] there.
	pub fn new(now: Instant) -> Self {
		// Made inside the runtime, the queue reads the wall time of the clock installed on it.
		let deadlines = WALL.with(|(runtime, _)| {
			let _runtime = runtime.enter();
			kio::clock::Deadlines::new(now)
		});
		Self { deadlines, epoch: now }
	}

	/// Move to `now`, or stay if it is earlier, and make this the thread's ambient clock until the
	/// guard drops.
	pub fn enter(&self, now: Instant) -> Entered {
		let now = now.max(self.deadlines.now());
		self.deadlines.advance(now);
		let wall = kio::clock::Manual::WALL_START.saturating_add(now.saturating_duration_since(self.epoch));
		let previous = WALL.with(|(_, installed)| {
			let previous = installed.wall();
			installed.step_wall(wall);
			previous
		});
		Entered {
			_queue: self.deadlines.enter(),
			previous,
		}
	}
}

/// Keeps a [`Clock`] the thread's ambient clock; dropping it restores the one before, wall time
/// included, since every clock on the thread shares one wall.
#[cfg(any(test, feature = "_fuzz"))]
#[must_use = "the clock stops being ambient when this drops"]
pub struct Entered {
	_queue: kio::clock::Entered,
	previous: kio::clock::Wall,
}

#[cfg(any(test, feature = "_fuzz"))]
impl Drop for Entered {
	fn drop(&mut self) {
		WALL.with(|(_, installed)| installed.step_wall(self.previous));
	}
}

/// A rate-limited FIFO queue, as at a bottleneck router
#[derive(Debug, Clone)]
pub struct Bottleneck {
	time_per_byte: Duration,
	/// The bytes the queue holds before it tail-drops
	buffer_size: u32,
	/// The queueing delay past which packets are tail-dropped
	max_queue: Duration,
	/// Whether packets are marked CE once the queue is half full, as a classic AQM does
	marks_ce: bool,
	/// Whether the queue is bounded in time rather than bytes, as moq-shaper's is, so a rate
	/// change keeps `max_queue`
	timed: bool,
	/// When the link finishes serving everything queued so far
	busy_until: Option<Instant>,
	/// What the queue has dropped, marked, and delayed so far
	pub stats: QueueStats,
	/// Each queued packet's arrival and queueing delay, once set to `Some`
	pub trace: Option<Vec<(Instant, Duration)>>,
}

impl Bottleneck {
	/// A link serving `bytes_per_second`, queueing up to `buffer_size` bytes
	pub fn new(bytes_per_second: u64, buffer_size: u32, marks_ce: bool) -> Self {
		let time_per_byte = Duration::from_nanos(1_000_000_000 / bytes_per_second);
		Self {
			time_per_byte,
			buffer_size,
			max_queue: buffer_size * time_per_byte,
			marks_ce,
			timed: false,
			busy_until: None,
			stats: QueueStats::default(),
			trace: None,
		}
	}

	/// A link serving `bytes_per_second`, dropping what would wait in its queue past `max_queue`
	/// at whatever rate it serves, as a moq-shaper rate limit does
	pub fn timed(bytes_per_second: u64, max_queue: Duration) -> Self {
		let mut bottleneck = Self::new(bytes_per_second, 0, false);
		bottleneck.max_queue = max_queue;
		bottleneck.timed = true;
		bottleneck
	}

	/// Serve at `bytes_per_second` from now on, keeping the queue's size in bytes, or in time
	/// for a [`Self::timed`] queue
	///
	/// Packets already queued still leave when they were due, as if the link stepped once they
	/// had been served.
	pub fn set_rate(&mut self, bytes_per_second: u64) {
		self.time_per_byte = Duration::from_nanos(1_000_000_000 / bytes_per_second);
		if !self.timed {
			self.max_queue = self.buffer_size * self.time_per_byte;
		}
	}

	/// Queues `bytes` arriving at `now`, returning when they leave the link and whether they
	/// were marked CE, or `None` if the full queue dropped them
	fn enqueue(&mut self, now: Instant, bytes: usize) -> Option<(Instant, bool)> {
		let busy_until = self.busy_until.unwrap_or(now).max(now);
		let delay = busy_until - now;
		if delay > self.max_queue {
			self.stats.dropped += 1;
			return None;
		}
		let service = bytes as u32 * self.time_per_byte;
		if let Some(trace) = &mut self.trace {
			trace.push((now, delay));
		}
		self.stats.queued += 1;
		self.stats.total_delay += delay;
		self.stats.max_delay = self.stats.max_delay.max(delay);
		if delay > self.max_queue / 2 {
			self.stats.congested += service;
		}

		let done = busy_until.saturating_add(service);
		self.busy_until = Some(done);
		let marked = self.marks_ce && done > now.saturating_add(self.max_queue / 2);
		self.stats.marked += marked as u64;
		Some((done, marked))
	}
}

/// One direction of the path: an optional bottleneck, then seeded loss, duplication, jitter,
/// and reordering
#[derive(Debug, Clone, Default)]
pub struct Link {
	/// Queues datagrams at a rate-limited bottleneck, if set
	pub bottleneck: Option<Bottleneck>,
	/// The probability a datagram leaving the bottleneck is lost
	pub loss: f64,
	/// The probability a datagram arrives twice
	pub duplicate: f64,
	/// Extra delay drawn uniformly up to this for each arrival, keeping arrivals in order
	pub jitter: Duration,
	/// The probability an arrival is held back by up to `reorder_delay` more, so datagrams sent
	/// after it can overtake it
	pub reorder: f64,
	/// The most a reordered arrival is held back
	pub reorder_delay: Duration,
	/// Releases in-order arrivals only at the end of each interval this long, as a cellular
	/// uplink's scheduler grants them, bunching what arrived within it
	pub grant: Option<Duration>,
	/// The latest in-order arrival, which jitter never moves another before
	last_arrival: Option<Instant>,
	/// When the first grant interval began
	grant_epoch: Option<Instant>,
}

impl Link {
	/// Sends `bytes` at `now`, returning whether the bottleneck marked them CE and when each copy
	/// that survives arrives
	pub fn transmit(
		&mut self,
		rng: &mut StdRng,
		now: Instant,
		latency: Duration,
		bytes: usize,
	) -> (bool, Vec<Instant>) {
		let (sent, marked) = match &mut self.bottleneck {
			Some(bottleneck) => match bottleneck.enqueue(now, bytes) {
				Some(dequeued) => dequeued,
				None => return (false, Vec::new()),
			},
			None => (now, false),
		};
		if rng.random_bool(self.loss) {
			return (marked, Vec::new());
		}

		let copies = 1 + rng.random_bool(self.duplicate) as usize;
		let arrivals = (0..copies)
			.map(|_| {
				let arrival = sent
					.saturating_add(latency)
					.saturating_add(rng.random_range(Duration::ZERO..=self.jitter));
				if rng.random_bool(self.reorder) {
					return arrival.saturating_add(rng.random_range(Duration::ZERO..=self.reorder_delay));
				}
				let arrival = self.last_arrival.map_or(arrival, |last| last.max(arrival));
				let arrival = self.granted(arrival);
				self.last_arrival = Some(arrival);
				arrival
			})
			.collect();
		(marked, arrivals)
	}

	/// When the grant covering `arrival` releases it: the end of its interval
	fn granted(&mut self, arrival: Instant) -> Instant {
		let Some(grant) = self.grant else {
			return arrival;
		};
		let epoch = *self.grant_epoch.get_or_insert(arrival);
		let intervals = (arrival - epoch).as_nanos().div_ceil(grant.as_nanos());
		epoch.saturating_add(Duration::from_nanos((intervals * grant.as_nanos()) as u64))
	}
}

/// What a [`Bottleneck`] queue has seen
#[derive(Debug, Default, Clone)]
pub struct QueueStats {
	/// Packets tail-dropped
	pub dropped: u64,
	/// Packets marked CE
	pub marked: u64,
	/// Packets queued for delivery
	pub queued: u32,
	/// The queueing delay delivered packets met, summed
	pub total_delay: Duration,
	/// The longest queueing delay a delivered packet met
	pub max_delay: Duration,
	/// How long the link spent serving packets that queued past half full, the marking
	/// threshold, so how long the sender took to answer congestion, summed over the run
	pub congested: Duration,
}

impl QueueStats {
	/// The mean queueing delay delivered packets met
	pub fn mean_delay(&self) -> Duration {
		self.total_delay / self.queued.max(1)
	}
}
