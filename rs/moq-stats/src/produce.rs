//! The publishing half: drain a [`Registry`] on an interval into stats tracks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use std::task::{Poll, ready};

use kio::clock::Instant;
use moq_net::stats::{Presence, Registry, Report, SessionEntry, Tier, Traffic, TrafficEntry};
use moq_net::{Path, broadcast, origin, track};
use serde::Serialize;

use crate::{
	Epoch, Prefix, TOTALS_TRACK, Totals, Usage, parse_prefix_track, parse_presence_track, prefix_track, presence_track,
};

/// Settings for a [`Producer`]. Construct with [`Config::new`] and chain
/// the `with_*` setters (e.g.
/// `Config::new(origin).with_prefix(".foo".parse()?)`), then hand it
/// to [`Producer::new`]. For a relay with stats off, use [`Producer::disabled`].
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// Origin the stats broadcast is created on.
	pub origin: origin::Producer,
	/// Collection settings. The publisher always adds its own prefix exclusions.
	///
	/// Before calling [`Producer::new`], keep the handle returned by
	/// [`track_excluded_egress`](moq_net::stats::Config::track_excluded_egress)
	/// on this field to measure delivered frame bytes for a prefix and tier.
	/// A registration covers one level: `<level>/<prefix>` for its views, or
	/// [`Self::prefix`] for the whole node's.
	pub registry: moq_net::stats::Config,
	/// Path each level's stats are published under, beneath the level (default `.stats`),
	/// never empty. The full advertised path is `<level>/<prefix>/node/<node>` (or
	/// `<level>/<prefix>/node` when `node` is unset), announced under a fresh
	/// [`Identity`](moq_net::Identity) each time. The registry excludes it at every depth, so
	/// serving a stats broadcast doesn't generate more stats.
	///
	/// The levels are those the registry holds: each non-empty
	/// [root](moq_net::stats::SessionInfo::root) a session is scoped to, and whatever
	/// [`Registry::level`] was called for. A level's view carries the traffic on paths at or
	/// beneath it, named relative to it, and the sessions scoped to it or beneath it. It is
	/// announced while the level is held, plus the [`Self::linger`] while someone reads it, and
	/// a level held again after that is a new broadcast. Its counter tracks are listed all
	/// along, but each is built on the drain after a reader asks for it and dropped once nobody
	/// reads it.
	///
	/// Nothing holds the empty level by default, so no broadcast covers the whole node. One that
	/// does gets its view at `<prefix>/node/<node>`, whose counter tracks are always built, and
	/// which alone carries [`outcomes_track`](crate::outcomes_track).
	pub prefix: moq_net::Prefix,
	/// Node suffix that disambiguates broadcasts from different relays sharing a
	/// cluster origin. Set this on every node in multi-relay deployments. May be
	/// multi-segment (e.g. `sjc/1`, `sjc/2`) so a region with multiple hosts can
	/// nest under a shared region key. An empty path is treated as unset.
	/// Default none.
	pub node: Option<Path>,
	/// How long the publish task waits between drains. Default 1s. At least a
	/// millisecond: group numbers are wall-clock milliseconds, so a track opens at
	/// most one group per interval and two drains never share a group number.
	pub interval: Duration,
	/// How many leading broadcast-path segments to use as a bucket key, each
	/// bucket a [`bucket_track`](crate::bucket_track) on each view. A view counts from
	/// the full path's first segment, so one of a level at or below the depth has one bucket.
	///
	/// Default `0` publishes one `bucket.<epoch>.json` track carrying every path, for
	/// the view's life. `1` publishes one `<bucket>/bucket.<epoch>.json` track per
	/// first segment, and larger values include more leading segments. A
	/// bucket's track is listed while its bucket has live traffic, plus the
	/// [`Self::linger`], and a bucket returning after that is a new track
	/// run with a new [`BucketFrame::epoch`](crate::BucketFrame::epoch),
	/// counted from zero.
	pub depth: usize,
	/// How long a bucket's track stays listed after its bucket's last entry
	/// leaves. Default 5 minutes.
	///
	/// A bucket that returns within the linger keeps its track and counters.
	/// Zero ends the track on the first drain the bucket is empty. Holding the
	/// track doesn't count as an entry: ending it ends every subscription to
	/// it. Unused at depth `0`.
	///
	/// A return after the linger is a new epoch, which an aggregating reader
	/// keeps apart for its grace, so a short linger on a flapping bucket
	/// multiplies that reader's state.
	///
	/// Also how long a view that is being read stays announced after its level was
	/// last held, at any depth.
	pub linger: Duration,
	/// Observe each drained report synchronously, before its frames are serialized.
	/// A final observation is delivered only when [`Producer::finish`] is called after
	/// the publisher starts. Dropping the producer and finishing before its first poll
	/// do not produce a final observation.
	pub observer: Option<Observer>,
}

/// Prints every setting but the origin handle, which carries no `Debug` of its own.
impl std::fmt::Debug for Config {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Config")
			.field("registry", &self.registry)
			.field("prefix", &self.prefix)
			.field("node", &self.node)
			.field("interval", &self.interval)
			.field("depth", &self.depth)
			.field("linger", &self.linger)
			.field("observer", &self.observer)
			.finish_non_exhaustive()
	}
}

impl Config {
	/// A config publishing on `origin` with default settings: `.stats` prefix, 1s
	/// interval, and no node suffix.
	pub fn new(origin: origin::Producer) -> Self {
		Self {
			origin,
			registry: Default::default(),
			prefix: ".stats".parse().expect("a constant prefix parses"),
			node: None,
			interval: Duration::from_secs(1),
			depth: 0,
			linger: DEFAULT_LINGER,
			observer: None,
		}
	}

	/// Set the collection settings used to build the registry. See [`Self::registry`].
	pub fn with_registry(mut self, registry: moq_net::stats::Config) -> Self {
		self.registry = registry;
		self
	}

	/// Override the top-level prefix (default `.stats`). [`Producer::new`] refuses an empty one.
	pub fn with_prefix(mut self, prefix: moq_net::Prefix) -> Self {
		self.prefix = prefix;
		self
	}

	/// Override the publish interval (default 1s).
	pub fn with_interval(mut self, interval: Duration) -> Self {
		self.interval = interval;
		self
	}

	/// Set the node suffix (default none). An empty path is treated as unset.
	pub fn with_node(mut self, node: impl Into<Option<Path>>) -> Self {
		self.node = node.into();
		self
	}

	/// Set the bucket depth (default 0, a single bucket). See [`Self::depth`].
	pub fn with_depth(mut self, depth: usize) -> Self {
		self.depth = depth;
		self
	}

	/// Set how long an empty bucket's track stays listed (default 5 minutes).
	/// See [`Self::linger`].
	pub fn with_linger(mut self, linger: Duration) -> Self {
		self.linger = linger;
		self
	}

	/// Observe each drained report synchronously before it is published.
	pub fn with_observer(mut self, observer: Observer) -> Self {
		self.observer = Some(observer);
		self
	}
}

/// One report drained by [`Producer`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Observation<'a> {
	/// The report drained from the registry.
	pub report: &'a Report,
	/// The instant used to drain the registry and timestamp this observation.
	pub at: moq_net::clock::Instant,
	/// Whether this is the final shutdown drain.
	pub is_final: bool,
}

/// A synchronous callback invoked after each registry drain.
#[derive(Clone)]
pub struct Observer(Arc<dyn for<'a> Fn(&'a Observation<'a>) + Send + Sync>);

impl std::panic::UnwindSafe for Observer {}
impl std::panic::RefUnwindSafe for Observer {}

impl std::fmt::Debug for Observer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Observer").field(&"<callback>").finish()
	}
}

impl Observer {
	/// Build an observer from a synchronous callback.
	pub fn new(callback: impl for<'a> Fn(&'a Observation<'a>) + Send + Sync + 'static) -> Self {
		Self(Arc::new(callback))
	}

	fn call(&self, observation: &Observation<'_>) {
		(self.0)(observation);
	}
}

/// The default [`Config::linger`]. Sized from a live fleet, where an idle
/// bucket's viewers returned 46 to 112 seconds after the last one left.
const DEFAULT_LINGER: Duration = Duration::from_secs(300);

/// Publishes a [`Registry`]'s counters as a stats broadcast per level, or nothing when [`disabled`](Self::disabled). Cheap to clone.
///
/// [`Producer::new`] builds the registry itself (wiring the config's prefix as
/// excluded at every depth) and returns the [`Publisher`] to run; hand sessions
/// tier-scoped handles via [`Registry::tier`] on [`Producer::registry`]. The
/// publisher drains the registry every interval and writes a frame per changed
/// track, running until [`Producer::finish`] or the last [`Producer`] clone is dropped.
#[derive(Clone)]
pub struct Producer {
	registry: Registry,
	/// Whether [`Self::finish`] was called. Present only with a publisher, which exits once this
	/// closes with the last clone.
	finished: Option<kio::Producer<bool>>,
}

impl Producer {
	/// Build a producer from `config`, with the [`Publisher`] its caller runs.
	///
	/// The publisher announces the stats broadcasts once it runs, and publishes
	/// until [`Self::finish`] or the last [`Producer`] clone is dropped. Spawning it is the caller's,
	/// so the caller decides what a panic in it ends.
	///
	/// Returns [`Error::ShortInterval`](crate::Error::ShortInterval) if `config.interval` is under a
	/// millisecond, [`Error::EmptyPrefix`](crate::Error::EmptyPrefix) if `config.prefix` is empty
	/// (stats would then exclude every path), and [`Error::InvalidPrefix`](crate::Error::InvalidPrefix)
	/// if it is no broadcast path.
	pub fn new(config: Config) -> crate::Result<(Self, Publisher)> {
		if config.interval < Duration::from_millis(1) {
			return Err(crate::Error::ShortInterval);
		}
		if config.prefix.is_empty() {
			return Err(crate::Error::EmptyPrefix);
		}
		let Config {
			origin,
			registry,
			prefix,
			node,
			interval,
			depth,
			linger,
			observer,
		} = config;
		// An empty node is indistinguishable from "no node set"; collapse it so
		// downstream code only sees a single representation. We do this here
		// (not in `with_node`) so a directly-assigned `config.node` is covered too.
		let node = node.filter(|p| !p.is_empty());

		let path = Path::new(prefix.as_str()).map_err(crate::Error::InvalidPrefix)?;
		let registry = Registry::new(registry.with_exclude_nested(prefix));
		let finished = kio::Producer::new(false);
		let task = Task {
			registry: registry.clone(),
			origin,
			prefix: path,
			node,
			depth,
			linger,
			interval,
			observer,
			hold: None,
		};
		let publisher = Publisher(Run::Idle(Box::new(task), finished.consume(), tracing::Span::current()));
		let producer = Self {
			registry,
			finished: Some(finished),
		};
		Ok((producer, publisher))
	}

	/// A producer that publishes nothing, for a relay with stats off: its registry is disabled
	/// (bumps are dropped) and there is no [`Publisher`] to run.
	pub fn disabled() -> Self {
		Self::from_registry(Registry::disabled())
	}

	/// Wrap an existing registry without starting a publisher. Use [`Registry::aggregate`]
	/// for node totals or arrange periodic [`Registry::report`] calls for a full registry.
	pub fn from_registry(registry: Registry) -> Self {
		Self {
			registry,
			finished: None,
		}
	}

	/// Publish the final counters at once, without waiting for the interval, then end the
	/// stats broadcasts, even while clones of this producer live.
	///
	/// Does nothing without a [`Publisher`], or once finished. One not yet running announces
	/// nothing. The registry keeps counting afterwards, but nothing publishes or drains it.
	pub fn finish(&self) {
		if let Some(finished) = &self.finished
			&& let Ok(mut finished) = finished.write()
		{
			*finished = true;
		}
	}

	/// The registry this producer drains. Hand sessions tier-scoped handles via
	/// [`Registry::tier`]; read node totals back with [`Registry::snapshot`].
	/// Disabled (all bumps no-op) for a [disabled](Self::disabled) producer.
	pub fn registry(&self) -> &Registry {
		&self.registry
	}
}

/// The publish task of one [`Producer`], returned by [`Producer::new`].
#[must_use = "nothing is published until the publisher runs"]
pub struct Publisher(Run);

/// Keeps a [`Publisher`]'s broadcasts unannounced until it drops. See [`Publisher::hold`].
#[cfg(feature = "_relay")]
#[must_use = "dropping the hold announces the broadcasts"]
pub struct Hold {
	/// Closes on drop, which is the release.
	_held: kio::Producer<()>,
}

/// Where a [`Publisher`] is in its run.
enum Run {
	/// Not polled yet: announces on the first poll, unless held.
	Idle(Box<Task>, kio::Consumer<bool>, tracing::Span),
	Running(Box<Running>),
	Done,
}

/// A running publisher's drain and the interval it drains on.
struct Running {
	drain: Drain,
	ticker: kio::clock::Interval,
	/// Set by [`Producer::finish`], and closed once every [`Producer`] clone is dropped.
	finished: kio::Consumer<bool>,
	span: tracing::Span,
}

impl Publisher {
	/// Announce nothing until the returned [`Hold`] drops. Taken before the first poll; a running
	/// publisher has already announced.
	///
	/// The registry is drained from the first poll all the same, so entries that end meanwhile
	/// are pruned, and the counters announced at the release include them. A producer that
	/// finishes while held announces nothing.
	#[cfg(feature = "_relay")]
	pub fn hold(&mut self) -> Hold {
		let held = kio::Producer::new(());
		if let Run::Idle(task, ..) = &mut self.0 {
			task.hold = Some(held.consume());
		}
		Hold { _held: held }
	}

	/// Publish until [`Producer::finish`] or the last [`Producer`] clone drops.
	///
	/// The broadcasts are announced from the first poll on and end when this resolves or
	/// the publisher drops.
	pub fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Run::Idle(..) = self.0 {
			let Run::Idle(task, finished, span) = std::mem::replace(&mut self.0, Run::Done) else {
				unreachable!("matched above");
			};
			if let Some(running) = Running::start(*task, finished, span) {
				self.0 = Run::Running(Box::new(running));
			}
		}
		let Run::Running(running) = &mut self.0 else {
			return Poll::Ready(());
		};
		if running.poll_run(waiter).is_pending() {
			return Poll::Pending;
		}
		// Dropping the drain ends the broadcast, as dropping the publisher does.
		self.0 = Run::Done;
		Poll::Ready(())
	}

	/// Publish until [`Producer::finish`] or the last [`Producer`] clone drops.
	/// See [`Self::poll_run`].
	pub async fn run(mut self) {
		kio::wait(|waiter| self.poll_run(waiter)).await
	}
}

impl Running {
	/// Start draining, unless the producer already finished or every [`Producer`] clone is gone.
	fn start(task: Task, finished: kio::Consumer<bool>, span: tracing::Span) -> Option<Self> {
		// A publisher first run after its producer ended announces nothing, so it
		// cannot replace a newer producer's broadcast on the same path.
		if finished.is_closed() || *finished.read() {
			return None;
		}
		let mut ticker = kio::clock::interval(task.interval);
		ticker.set_missed_tick_behavior(kio::clock::MissedTickBehavior::Delay);
		Some(Self {
			drain: Drain::new(task),
			ticker,
			finished,
			span,
		})
	}

	/// Write a frame per drain, until [`Producer::finish`], which writes a last one, or until
	/// every [`Producer`] clone is dropped.
	fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let _entered = self.span.enter();
		loop {
			let finished = self.finished.poll(waiter, |finished| match **finished {
				true => Poll::Ready(()),
				false => Poll::Pending,
			});
			// Closing without a finish leaves the exit to the next tick.
			let finished = matches!(finished, Poll::Ready(Ok(())));
			if !finished {
				self.drain.poll_release(waiter);
			}
			// Scheduled instants are at least an interval apart, even after a late tick,
			// so each drain gets an interval of its own to open its groups in.
			let tick = self.ticker.poll_tick(&mut waiter.context());
			if let Some(node) = self.drain.top.as_mut().and_then(|view| view.node.as_mut()) {
				node.outcomes.retain(|label, track| {
					if let Err(error) = track.publish(waiter, finished || tick.is_ready()) {
						tracing::warn!(%error, %label, "failed to publish session outcome");
						return false;
					}
					true
				});
			}
			if finished {
				let at = kio::clock::now();
				self.drain.collect_at(at, true);
				self.drain.publish_final(at);
				return Poll::Ready(());
			}
			let scheduled = ready!(tick);
			if self.finished.is_closed() {
				return Poll::Ready(());
			}
			self.drain.collect_at(kio::clock::now(), false);
			self.drain.publish(scheduled);
		}
	}
}

/// Everything the publish task owns.
struct Task {
	registry: Registry,
	origin: origin::Producer,
	prefix: Path,
	node: Option<Path>,
	depth: usize,
	linger: Duration,
	interval: Duration,
	observer: Option<Observer>,
	/// Every broadcast stays unannounced until this closes. `None` once it has, or if never held.
	hold: Option<kio::Consumer<()>>,
}

/// The publish task's state, kept across drains so a steady-state drain
/// reuses its buffers instead of allocating per entry.
struct Drain {
	task: Task,
	/// The empty level's view, of the whole node.
	top: Option<View>,
	/// Every other level's view, keyed by level.
	views: HashMap<String, View>,
	/// Refilled by every drain.
	report: Report,
	/// Drain counter, stamped on the change-detection state an entry touches
	/// so state the report no longer carries can be dropped.
	tick: u64,
	/// An instant and its wall time since the MoQ epoch, which timestamps and intervals count
	/// from.
	base: (Instant, Duration),
	/// The newest drain's stamp, which the final drain has to pass.
	last: Option<Stamp>,
}

/// One drain's instant, its timestamp, and the publish interval it falls in, which lets a
/// track open at most one group per interval. Counted at full resolution, so drains at
/// least an interval apart never share an interval.
#[derive(Clone, Copy, Debug)]
struct Stamp {
	/// When the drain ran.
	at: Instant,
	/// Stamps the drain's frames, and keys the group a snapshot opens.
	timestamp: moq_net::Timestamp,
	/// The drain's interval since the timestamp epoch.
	group: u64,
}

/// Wall time since the MoQ epoch at `at`, on the ambient clock: the clock stats frames are
/// stamped with.
///
/// Mapped through the clock's fixed origin rather than read from the wall, so a clock correction
/// never moves a timestamp back.
fn since_epoch(at: Instant) -> Duration {
	let (instant, wall) = kio::clock::origin();
	let base = wall.saturating_duration_since(moq_net::clock::EPOCH);
	match at.checked_duration_since(instant) {
		Some(after) => base + after,
		None => base.saturating_sub(instant.saturating_duration_since(at)),
	}
}

/// Unix milliseconds at `at`.
fn unix_millis(at: kio::clock::Wall) -> u64 {
	at.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH).as_millis() as u64
}

impl Drain {
	fn new(task: Task) -> Self {
		let now = kio::clock::now();
		Self {
			task,
			top: None,
			views: HashMap::new(),
			report: Report::default(),
			tick: 0,
			base: (now, since_epoch(now)),
			last: None,
		}
	}

	/// Announce every broadcast once the hold releases, each carrying the counters drained
	/// meanwhile.
	fn poll_release(&mut self, waiter: &kio::Waiter) {
		match &self.task.hold {
			Some(hold) if hold.poll_closed(waiter).is_ready() => self.task.hold = None,
			_ => return,
		}
		for view in self.top.iter_mut().chain(self.views.values_mut()) {
			// A refused view stays without a broadcast, as one refused at creation does.
			view.node.take_if(|node| node.announce().is_err());
		}
	}

	/// Stamp a drain at `at`, with the interval it falls in.
	fn stamp(&self, at: Instant) -> Stamp {
		let (instant, base) = self.base;
		let elapsed = base + at.saturating_duration_since(instant);
		Stamp {
			at,
			timestamp: moq_net::Timestamp::from_millis(elapsed.as_millis() as u64)
				.expect("a wall clock this side of the year 2300"),
			group: (elapsed.as_nanos() / self.task.interval.as_nanos()) as u64,
		}
	}

	/// Drain the registry and sort each entry into its pending frames,
	/// creating bucket tracks on first sight.
	#[cfg(any(test, feature = "bench"))]
	fn collect(&mut self) {
		self.collect_at(kio::clock::now(), false);
	}

	fn collect_at(&mut self, at: Instant, is_final: bool) {
		self.task.registry.report(&mut self.report, at);
		if let Some(observer) = &self.task.observer {
			observer.call(&Observation {
				report: &self.report,
				at,
				is_final,
			});
		}
		self.tick += 1;
		if let Some(view) = &mut self.top {
			view.live = false;
		}
		for view in self.views.values_mut() {
			view.reset();
		}
		for level in &self.report.levels {
			let view = if level.is_empty() {
				self.top.get_or_insert_with(|| View::create(&self.task, level))
			} else {
				if !self.views.contains_key(level.as_str()) {
					let view = View::create(&self.task, level);
					self.views.insert(level.to_string(), view);
				}
				self.views.get_mut(level.as_str()).expect("just ensured")
			};
			view.live = true;
		}
		if let Some(node) = self.top.as_mut().and_then(|view| view.node.as_mut()) {
			node.collect(&self.report, self.tick, self.task.depth);
		}
		self.collect_views();
	}

	/// Sort this drain's rows into each level's view but the empty one's.
	///
	/// A row reaches every view at or above it, so the cost is rows times path depth. Only a
	/// view being read keeps a copy of its rows; one that is not just counts them.
	fn collect_views(&mut self) {
		if self.views.is_empty() {
			return;
		}
		for entry in &self.report.sessions {
			for (level, _) in ancestors(entry.root.as_str()) {
				let Some(view) = self.views.get_mut(level) else {
					continue;
				};
				if view.read {
					view.report.sessions.push(entry.clone());
				} else if let Some(node) = &mut view.node {
					node.add_sessions(entry, view.depth, false);
				}
			}
		}
		for entry in &self.report.traffic {
			for (level, _) in ancestors(entry.path.as_str()) {
				let Some(view) = self.views.get_mut(level) else {
					continue;
				};
				let mut entry = entry.clone();
				entry.path = entry
					.path
					.strip_prefix(&view.level)
					.expect("an ancestor prefixes its path");
				if view.read {
					view.report.traffic.push(entry);
				} else if let Some(node) = &mut view.node {
					node.add_traffic(&entry, view.depth, false);
				}
			}
		}
		for view in self.views.values_mut() {
			if let Some(node) = view.node.as_mut().filter(|_| view.read) {
				node.collect(&view.report, self.tick, view.depth);
			}
		}
	}

	/// Write every pending frame, end bucket tracks that have lingered empty,
	/// and serve consumer track requests.
	fn publish(&mut self, now: Instant) {
		self.publish_at(self.stamp(now));
	}

	/// [`Self::publish`] the producer's last frames, off the interval: stamped past the last
	/// drain's timestamp and interval, so every track can still open a group.
	fn publish_final(&mut self, now: Instant) {
		let mut stamp = self.stamp(now);
		if let Some(last) = self.last {
			let next = moq_net::Timestamp::from_millis(1).expect("a millisecond fits");
			let next = last.timestamp.checked_add(next).expect("both in milliseconds");
			if stamp.timestamp < next {
				stamp.timestamp = next;
			}
			stamp.group = stamp.group.max(last.group + 1);
		}
		self.publish_at(stamp);
	}

	fn publish_at(&mut self, stamp: Stamp) {
		self.last = Some(stamp);
		let linger = self.task.linger;
		let held = self.task.hold.is_some();
		// Dropping a view's publisher ends its broadcast.
		self.top.take_if(|view| view.retired(stamp.at, linger, held));
		self.views.retain(|_, view| !view.retired(stamp.at, linger, held));
		// A label's presence track and a prefix's track exist only while
		// requested. See `serve_requests`.
		if let Some(view) = &mut self.top
			&& let Some(node) = &mut view.node
		{
			node.flush(self.tick, stamp, view.depth, linger);
			node.serve_requests(&self.report, self.tick, stamp);
		}
		for view in self.views.values_mut() {
			if let Some(node) = &mut view.node {
				node.flush(self.tick, stamp, view.depth, linger);
				// A request that came since the view was collected finds no rows: the next
				// drain collects them.
				if view.read {
					node.serve_requests(&view.report, self.tick, stamp);
				}
			}
		}
	}

	/// The largest bucket snapshot still held, and the largest bucket frame this
	/// tick wrote.
	#[cfg(feature = "bench")]
	fn bucket_frame_bytes(&self) -> bench::FrameBytes {
		let mut bytes = bench::FrameBytes::default();
		let buckets = (self.top.iter())
			.filter_map(|view| view.node.as_ref())
			.flat_map(|node| node.buckets.values());
		for snapshot in buckets.filter_map(|track| track.snapshot.as_ref()) {
			bytes.held = bytes.held.max(snapshot.held);
			bytes.wrote = bytes.wrote.max(snapshot.wrote);
		}
		bytes
	}
}

#[cfg(feature = "bench")]
#[path = "produce_bench.rs"]
pub mod bench;

/// One track's frame, rebuilt every drain in a buffer kept across drains.
/// Serializes as a JSON object keyed by path or tier label, byte-identical to
/// the matching [`TotalsFrame`](crate::TotalsFrame),
/// [`PresenceFrame`](crate::PresenceFrame), or
/// [`PrefixFrame`](crate::PrefixFrame) once sorted.
struct Frame<V> {
	entries: Vec<(Path, V)>,
}

impl<V> Default for Frame<V> {
	fn default() -> Self {
		Self { entries: Vec::new() }
	}
}

impl<V: Serialize> Serialize for Frame<V> {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.collect_map(self.entries.iter().map(|(path, value)| (path.as_str(), value)))
	}
}

/// Writes encoded snapshots, starting each group at its drain's timestamp (see
/// [`Stamp`]). A recreated track (an on-demand track asked for again) opens past
/// its predecessor's last group, so it resumes past any group a subscriber has
/// cached, and drops what it holds below its first group rather than skipping it:
/// a relay may still serve the predecessor's groups there. A track opens at most
/// one group per interval: a snapshot due in an interval that already has one
/// waits for the next, or for the final drain, which counts as an interval of its own.
///
/// The interval rule is why this wraps the encoder rather than a
/// `moq_json::snapshot::Producer`, which opens a group whenever the encoder asks.
struct Snapshot<T> {
	/// `None` once an encoder error dropped it.
	track: Option<track::Producer>,
	encoder: moq_json::snapshot::Encoder<T>,
	group: Option<moq_net::group::Producer>,
	/// The start of the newest group written, which a refresh, and the next group, has to pass.
	largest: Option<u64>,
	/// The interval the newest group opened in, which the next group has to pass.
	opened: Option<u64>,
	/// Whether an earlier track may have published under this name, so the first group drops
	/// the keys below it: see [`Self::resume`].
	recreated: bool,
	/// The newest snapshot payload written, and what the last update wrote
	/// (zero when nothing). Bench builds only.
	#[cfg(feature = "bench")]
	held: usize,
	#[cfg(feature = "bench")]
	wrote: usize,
}

impl<T: Serialize> Snapshot<T> {
	/// Publish on `track`, whose name an earlier hold, of this publisher or one before it, may have
	/// published under. The first group drops the keys below it, and opens past `retired`, the
	/// newest group a hold of the name this drain released wrote.
	fn resume(track: track::Producer, config: moq_json::snapshot::Config, retired: Option<u64>) -> Self {
		Self {
			recreated: true,
			largest: retired,
			..Self::new(track, config)
		}
	}

	fn new(track: track::Producer, config: moq_json::snapshot::Config) -> Self {
		Self {
			track: Some(track),
			encoder: moq_json::snapshot::Encoder::new(config),
			group: None,
			largest: None,
			opened: None,
			recreated: false,
			#[cfg(feature = "bench")]
			held: 0,
			#[cfg(feature = "bench")]
			wrote: 0,
		}
	}

	/// Write one frame, stamped by its drain. `Some(len)` is the payload written; `None`
	/// means the value was unchanged, the interval already has a group for a snapshot, or
	/// the track already ended, and nothing was written.
	///
	/// Any encoder error, such as a frame over the group budget, gives up the group and drops
	/// the track, returning the cause: skipping it would leave readers on the previous snapshot
	/// with no sign it stopped tracking.
	fn update(&mut self, value: &T, stamp: Stamp) -> moq_json::Result<Option<usize>> {
		#[cfg(feature = "bench")]
		{
			self.wrote = 0;
		}
		let Some(track) = self.track.as_ref().filter(|track| !track.is_closed()) else {
			return Ok(None);
		};
		// A joiner wants a group past the newest, so open this tick's with a snapshot, even of an
		// unchanged value. Answered once per tick rather than at once: a joiner waits at most one
		// interval, the same as for any change.
		if self.largest.is_some()
			&& matches!(
				track.demand().poll_refresh(&kio::Waiter::noop()),
				std::task::Poll::Ready(Ok(()))
			) {
			self.encoder.reset();
		}
		let frame = match self.encoder.update(value) {
			Ok(Some(frame)) => frame,
			Ok(None) => return Ok(None),
			Err(err) => {
				self.group = None;
				self.track = None;
				return Err(err);
			}
		};
		let len = frame.payload.len();
		let timestamp = stamp.timestamp;
		if frame.keyframe {
			let start = track.info().rescale(timestamp)?.value();
			// The interval already has its group, or a group starts at this timestamp (an
			// interval under a millisecond): the uncommitted frame is encoded again next tick.
			if self.opened.is_some_and(|opened| stamp.group <= opened)
				|| self.largest.is_some_and(|largest| start <= largest)
			{
				return Ok(None);
			}
			// The group ends where the next begins, so a lite-07 reader accounts its span.
			if let Some(group) = self.group.take() {
				group.finish_at(start)?;
			}
			// An append skips what it leaves below, which would contradict a relay still serving
			// an earlier track's group there; a drop leaves the relay's copy readable.
			if self.recreated && self.opened.is_none() {
				track.requests().drop_groups(0..start)?;
			}
			let group = track.append_group(moq_net::frame::Frame::new(timestamp, frame.payload.clone()))?;
			self.group = Some(group);
			self.largest = Some(start);
			self.opened = Some(stamp.group);
			#[cfg(feature = "bench")]
			{
				self.held = len;
			}
		} else {
			let group = self.group.as_mut().expect("a delta follows a snapshot");
			if let Err(err) = group.write_frame(moq_net::frame::Frame::new(timestamp, frame.payload.clone())) {
				#[expect(deprecated, reason = "a refused delta leaves the group incomplete")]
				let _ = self.group.take().unwrap().finish();
				return Err(err.into());
			}
		}
		frame.commit();
		#[cfg(feature = "bench")]
		{
			self.wrote = len;
		}
		Ok(Some(len))
	}

	fn finish(&mut self) -> moq_json::Result<()> {
		if let Some(group) = self.group.take() {
			finish_last(group)?;
		}
		// The output keeps its own clone, whose appends the end refuses.
		match &self.track {
			Some(track) => Ok(track.clone().finish().map(drop)?),
			None => Ok(()),
		}
	}

	/// Whether nobody wants the track, so dropping it ends it. A reader joining before the drop
	/// is handed back to the broadcast's handler as a fresh request.
	fn unwanted(&self) -> bool {
		self.track.as_ref().is_none_or(|track| !track.demand().wanted())
	}
}

/// A stats track and the frame it publishes each drain.
struct Output<V> {
	snapshot: Snapshot<Frame<V>>,
	/// This drain's entries, published and cleared by [`Self::publish`].
	frame: Frame<V>,
}

/// Finish a track's last group whole at its latest frame.
fn finish_last(group: moq_net::group::Producer) -> std::result::Result<(), moq_net::Error> {
	let end = group.latest().map_or(group.start, |latest| latest.value());
	group.finish_at(end).map(drop)
}

/// Stats frames are stamped with the wall clock, so their tracks are timed.
/// They are compressed and keep merge-patch deltas inside the track's own
/// DEFLATE window, so a joiner asks for a fresh group once the deltas outweigh
/// eight snapshots.
///
/// A superseded group never goes stale on the publisher's say: a reader that needs every
/// delta, such as one metering counters, waits for a group's finish even when the next
/// group lands first, as a history range or its live join's `max` allows. A latest-only
/// reader still skips one the moment a newer one arrives.
fn info() -> track::Info {
	track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_compression(moq_net::track::Compression::Deflate)
		.with_refresh(moq_net::track::Refresh::default().with_ratio(8))
		.with_max_age(None)
}

/// Publish on the track `request` asked for, or create `name` without one: an on-demand track,
/// resumed past any earlier hold of the name (see [`Snapshot::resume`]).
fn adopt<T: Serialize>(
	broadcast: &broadcast::Producer,
	name: &str,
	request: Option<track::Request>,
	retired: Option<u64>,
) -> Result<Snapshot<T>, moq_net::Error> {
	let track = match request {
		Some(request) => request.accept(info()),
		None => broadcast.create_track(name, info()).ok_or(moq_net::Error::Duplicate)?,
	};
	Ok(Snapshot::resume(track, config(), retired))
}

/// The snapshot codec every stats track encodes with.
fn config() -> moq_json::snapshot::Config {
	let config = moq_json::snapshot::Config::default();
	// A test overflows a group with a few KiB rather than moq-net's 32 MiB.
	#[cfg(test)]
	let config = config.with_max_group_bytes(tests::MAX_GROUP_BYTES);
	config
}

impl<V: Serialize> Output<V> {
	fn create(broadcast: &broadcast::Producer, name: &str) -> Result<Self, moq_net::Error> {
		Ok(Self::new(
			broadcast.create_track(name, info()).ok_or(moq_net::Error::Duplicate)?,
		))
	}

	/// Publish on demand; see [`adopt`].
	fn adopt(
		broadcast: &broadcast::Producer,
		name: &str,
		request: Option<track::Request>,
		retired: Option<u64>,
	) -> Result<Self, moq_net::Error> {
		Ok(Self {
			snapshot: adopt(broadcast, name, request, retired)?,
			frame: Frame::default(),
		})
	}

	fn new(track: track::Producer) -> Self {
		Self {
			snapshot: Snapshot::new(track, config()),
			frame: Frame::default(),
		}
	}

	/// Whether nobody wants the track, so dropping it ends it; see [`Snapshot::unwanted`].
	fn unwanted(&self) -> bool {
		self.snapshot.unwanted()
	}

	/// Publish this drain's entries (`{}` when there are none) and clear them
	/// for the next drain; moq-json skips unchanged values.
	fn publish(&mut self, name: &str, stamp: Stamp) {
		self.frame.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
		if let Err(err) = self.snapshot.update(&self.frame, stamp) {
			tracing::warn!(?err, name, "stats: failed to write frame");
		}
		self.frame.entries.clear();
	}

	/// Finish the track, so dropping it is a deliberate end instead of a
	/// dropped-without-finish warning. An error means the track already ended;
	/// there is nothing left to close.
	fn finish(&mut self) {
		let _ = self.snapshot.finish();
	}
}

/// One level's view of the node's counters: its rows, named relative to the level,
/// and the publisher of its broadcast.
struct View {
	level: Path,
	/// The node's depth less the level's own segments, so a view's buckets split its
	/// paths where the whole node's do: a level at or below the depth is one bucket.
	depth: usize,
	/// `None` when the broadcast could not be announced, held anyway so the refusal
	/// is logged once while the level is held rather than every drain.
	node: Option<NodePublisher>,
	/// Whether someone wanted one of the view's tracks when this drain began. A view nobody
	/// reads keeps its cumulative counters alone, with no track and no copy of its rows.
	read: bool,
	/// This drain's rows at or beneath the level, refilled every drain the view is read.
	report: Report,
	/// Whether this drain found the level held.
	live: bool,
	/// When the level was released; `None` while it is held.
	empty_since: Option<Instant>,
}

impl View {
	/// Announce `level`'s view at `<level>/<prefix>/node/<node>`, or only create it while held.
	/// The empty level's reads the drain's own report, so it keeps its counter tracks.
	fn create(task: &Task, level: &Path) -> Self {
		let whole = level.is_empty();
		let serve = if whole { Serve::Always } else { Serve::OnDemand };
		let mut node = (level.join(&task.prefix))
			.and_then(|prefix| advertised_path(&prefix, task.node.as_ref()))
			.inspect_err(|err| tracing::warn!(%err, %level, "stats: level path too long"))
			.ok()
			.and_then(|advertised| NodePublisher::create(task, &advertised, serve));
		if let Some(node) = node.as_mut().filter(|_| whole) {
			node.outcome_registry = Some(task.registry.clone());
		}
		Self {
			level: level.clone(),
			depth: task.depth.saturating_sub(level.parts().count()),
			node,
			read: false,
			report: Report::default(),
			live: false,
			empty_since: None,
		}
	}

	/// Start a drain with no rows.
	fn reset(&mut self) {
		self.live = false;
		self.read = (self.node.as_ref()).is_some_and(|node| node.route.broadcast().demand().wanted());
		if self.read {
			self.report.traffic.clear();
			self.report.sessions.clear();
			return;
		}
		self.report = Report::default();
		if let Some(node) = &mut self.node {
			node.reset_unread();
		}
	}

	/// Whether the view ends: its level was released before this drain, the first to find it so
	/// publishing the last counters, and nobody reads it or `linger` has passed. The linger keeps
	/// a reader's view across a gap between holds, and an unread one has nobody to keep it for.
	/// Nobody can read a `held` view yet, so it lingers for whoever does once it is announced.
	fn retired(&mut self, now: Instant, linger: Duration, held: bool) -> bool {
		if self.live {
			self.empty_since = None;
			return false;
		}
		let Some(since) = self.empty_since else {
			self.empty_since = Some(now);
			return false;
		};
		(!held && !self.node.as_ref().is_some_and(NodePublisher::wanted))
			|| now.saturating_duration_since(since) >= linger
	}
}

/// One independent stream per nonempty interval. The group's key is the
/// interval start, so re-subscribing can never reuse an earlier hold's keys.
struct OutcomeTrack {
	receiver: moq_net::stats::Outcomes,
	track: track::Producer,
	group: Option<moq_net::group::Producer>,
	at: moq_net::Timestamp,
	first: bool,
}

impl OutcomeTrack {
	fn publish(&mut self, waiter: &kio::Waiter, boundary: bool) -> moq_json::Result<()> {
		while let Poll::Ready(event) = self.receiver.poll_next(waiter) {
			self.write(event)?;
		}
		if boundary && let Some(summary) = self.receiver.flush() {
			self.write(summary)?;
		}
		Ok(())
	}

	/// Start the next interval at `at`, where the last one's group ends.
	fn advance(&mut self, at: moq_net::Timestamp) -> Result<(), moq_net::Error> {
		self.at = at;
		match self.group.take() {
			Some(group) => group.finish_at(at.value()).map(drop),
			None => Ok(()),
		}
	}

	fn write(&mut self, event: crate::Outcome) -> moq_json::Result<()> {
		let payload = moq_json::stream::Encoder::new(Default::default()).encode(&event)?;
		let frame = moq_net::frame::Frame::new(self.at, payload);
		if let Some(group) = &mut self.group {
			group.write_frame(frame)?;
		} else {
			if self.first {
				self.track.requests().drop_groups(0..self.at.value())?;
				self.first = false;
			}
			self.group = Some(self.track.append_group(frame)?);
		}
		Ok(())
	}
}

/// When a [`NodePublisher`]'s counter tracks, its totals and buckets, exist.
enum Serve {
	/// For as long as they are listed.
	Always,
	/// Only while read, so an unread broadcast holds no encoder.
	OnDemand,
}

/// The node's stats broadcast and its counters.
struct NodePublisher {
	/// The node's route, which owns its broadcast.
	route: origin::Route,
	/// Holds the broadcast's request queue open, so a subscriber asking for a
	/// presence or prefix track parks until the next drain serves it instead
	/// of being rejected `NotFound` on the spot.
	dynamic: broadcast::Requests,
	/// Lists the counter tracks of a [`Serve::OnDemand`] broadcast, which exist only while read;
	/// `None` when they exist for as long as they are listed.
	lister: Option<broadcast::Lister>,
	totals: TotalsTrack,
	/// Held presence tracks, keyed by stats label.
	presence: HashMap<Path, PresenceTrack>,
	/// Set on the empty level's alone. Only the whole node sees dialed paths: an aliased grant
	/// can name an unrelated level.
	outcome_registry: Option<Registry>,
	outcomes: HashMap<Path, OutcomeTrack>,
	/// Held prefix tracks, keyed by broadcast prefix. A `String` key, so a
	/// drain looks each row's ancestors up by `&str` without allocating.
	prefixes: HashMap<String, PrefixTrack>,
	/// Each live bucket's track, keyed by bucket.
	buckets: HashMap<String, BucketTrack>,
	/// The newest group of each on-demand track this drain released, keyed by name: a
	/// hold of the name adopted in the same drain shares its timestamp, so it waits a drain
	/// rather than reuse the group. Later drains stamp later milliseconds, so it is cleared on
	/// each.
	retired: HashMap<String, u64>,
}

/// One cumulative value per tier: the readouts of entries that ended, plus
/// this drain's live ones. Folding each closing readout is what keeps an
/// ended entry's counters in every later frame.
struct Cumulative<V> {
	tiers: HashMap<Tier, Sum<V>>,
}

/// One tier's [`Cumulative`] value.
#[derive(Default)]
struct Sum<V> {
	/// The closing readouts of entries that ended.
	folded: V,
	/// `folded` plus this drain's live readouts.
	current: V,
}

impl<V: Clone> Sum<V> {
	/// Start a drain: the value is its folded part until the drain's rows are
	/// added.
	fn reset(&mut self) {
		self.current = self.folded.clone();
	}

	/// Add one readout, folding it for good when it is `closed`.
	fn add(&mut self, closed: bool, add: impl Fn(&mut V)) {
		add(&mut self.current);
		if closed {
			add(&mut self.folded);
		}
	}
}

impl<V: Clone + Default> Cumulative<V> {
	fn new() -> Self {
		Self { tiers: HashMap::new() }
	}

	/// Start a drain: every tier's value is its folded part until the drain's
	/// rows are added.
	fn reset(&mut self) {
		for sum in self.tiers.values_mut() {
			sum.reset();
		}
	}

	/// Add one readout to `tier`, folding it for good when it is `closed`.
	fn add(&mut self, tier: &Tier, closed: bool, add: impl Fn(&mut V)) {
		tier_entry(&mut self.tiers, tier).add(closed, add);
	}

	/// Fill `frame` with each tier's current value.
	fn fill(&self, frame: &mut Frame<V>) {
		frame.entries.extend(
			self.tiers
				.iter()
				.map(|(tier, sum)| (tier.label().clone(), sum.current.clone())),
		);
	}
}

/// `tier`'s value in `tiers`, inserted on first sight. Looks up before
/// inserting, so a steady drain never clones a tier.
fn tier_entry<'a, V: Default>(tiers: &'a mut HashMap<Tier, V>, tier: &Tier) -> &'a mut V {
	if !tiers.contains_key(tier) {
		tiers.insert(tier.clone(), V::default());
	}
	tiers.get_mut(tier).expect("just ensured")
}

/// The always-present `totals.json` track and its per-tier sums. Never pruned
/// while the broadcast lives, so it is cumulative within the broadcast identity.
struct TotalsTrack {
	/// `None` while nobody reads a [`Serve::OnDemand`] broadcast's.
	output: Option<Output<Totals>>,
	sums: Cumulative<Totals>,
}

impl TotalsTrack {
	fn publish(&mut self, stamp: Stamp) {
		if let Some(output) = &mut self.output {
			self.sums.fill(&mut output.frame);
			output.publish(TOTALS_TRACK, stamp);
		}
	}
}

/// One stats label's requested `presence.json` track and its per-tier sums,
/// cumulative from when it was first held. Reclaimed once nobody reads it.
struct PresenceTrack {
	/// The track name, for logs.
	name: String,
	output: Output<Presence>,
	sums: Cumulative<Presence>,
	/// Wire collection starts at the current reading on every hold. Other presence
	/// fields keep their existing live-session seeding behavior.
	wire_start: HashMap<Path, Presence>,
}

impl PresenceTrack {
	fn publish(&mut self, stamp: Stamp) {
		self.sums.fill(&mut self.output.frame);
		for (tier, presence) in &mut self.output.frame.entries {
			if let Some(start) = self.wire_start.get(tier) {
				presence.rebase_wire(*start);
			}
		}
		self.output.publish(&self.name, stamp);
	}
}

/// One broadcast prefix's requested `prefix.json` track and its per-tier sums,
/// cumulative from when it was first held. Reclaimed once nobody reads it.
struct PrefixTrack {
	/// The track name, for logs.
	name: String,
	output: Output<Prefix>,
	tiers: HashMap<Tier, PrefixSums>,
}

/// One tier's sums on a [`PrefixTrack`].
#[derive(Default)]
struct PrefixSums {
	/// Every path at or under the prefix.
	rollup: Sum<Usage>,
	/// The path at exactly the prefix.
	own: Sum<Usage>,
	/// Active ingress publisher identities in the current drain at the prefix.
	own_publishers: Vec<String>,
	/// Keyed by the child's next path segment. A child is dropped on the first
	/// drain with no row under it, so its folded tail stays only in `rollup`.
	children: HashMap<String, ChildSum>,
}

#[derive(Default)]
struct ChildSum {
	sum: Sum<Usage>,
	/// Active ingress publisher identities in the current drain under this child.
	publishers: Vec<String>,
	/// The last drain that carried a row under this child.
	seen: u64,
}

/// Merge the active publisher identities from one live path, keeping the wire
/// value sorted, deduplicated, and bounded to the same cap as a path row.
fn merge_publishers(into: &mut Vec<String>, from: &[String]) {
	into.extend_from_slice(from);
	into.sort_unstable();
	into.dedup();
	into.truncate(64);
}

impl PrefixTrack {
	fn reset(&mut self) {
		for sums in self.tiers.values_mut() {
			sums.rollup.reset();
			sums.own.reset();
			sums.own_publishers.clear();
			for child in sums.children.values_mut() {
				child.sum.reset();
				child.publishers.clear();
			}
		}
	}

	/// Add one row at or under the prefix: at it when `child` is `None`, else
	/// under that direct child.
	fn add(&mut self, entry: &TrafficEntry, child: Option<&str>, tick: u64) {
		let usage = Usage {
			publisher: entry.publisher,
			subscriber: entry.subscriber,
			// Publisher identities describe the current live paths. They are
			// maintained separately from cumulative counters below so a closed
			// path cannot leave an identity in later prefix frames.
			publishers: Vec::new(),
			announced: crate::Announced::default(),
		};
		let add = |sum: &mut Usage| sum.add(usage.clone());
		let sums = tier_entry(&mut self.tiers, &entry.tier);
		sums.rollup.add(entry.closed, add);
		let Some(child) = child else {
			sums.own.add(entry.closed, add);
			merge_publishers(&mut sums.own_publishers, &entry.publishers);
			return;
		};
		if !sums.children.contains_key(child) {
			sums.children.insert(child.to_string(), ChildSum::default());
		}
		let state = sums.children.get_mut(child).expect("just ensured");
		state.seen = tick;
		state.sum.add(entry.closed, add);
		merge_publishers(&mut state.publishers, &entry.publishers);
	}

	/// Publish each tier's sums, dropping children this drain carried no row
	/// for.
	fn publish(&mut self, tick: u64, stamp: Stamp) {
		for (tier, sums) in self.tiers.iter_mut() {
			sums.children.retain(|_, child| child.seen == tick);
			let mut own = sums.own.current.clone();
			own.publishers = sums.own_publishers.clone();
			self.output.frame.entries.push((
				tier.label().clone(),
				Prefix {
					publisher: sums.rollup.current.publisher,
					subscriber: sums.rollup.current.subscriber,
					own,
					children: sums
						.children
						.iter()
						.map(|(segment, child)| {
							let mut usage = child.sum.current.clone();
							usage.publishers = child.publishers.clone();
							(segment.clone(), usage)
						})
						.collect(),
				},
			));
		}
		self.output.publish(&self.name, stamp);
	}
}

/// One bucket's track: listed from the bucket's first entry until it lingers
/// empty, then finished. A return after that is a new run under a new
/// epoch, counted from zero, so it holds no state for buckets that left.
struct BucketTrack {
	/// The track name, for logs.
	name: String,
	/// `None` while nobody reads a [`Serve::OnDemand`] broadcast's.
	snapshot: Option<Snapshot<BucketBody>>,
	/// This drain's frame, refilled in place every drain.
	body: BucketBody,
	/// Whether this drain carried a row for the bucket.
	live: bool,
	/// When the bucket's last entry left; `None` while it has entries.
	empty_since: Option<Instant>,
}

/// A bucket track's frame, byte-identical to a [`BucketFrame`](crate::BucketFrame)
/// once sorted.
#[derive(Serialize)]
struct BucketBody {
	epoch: Epoch,
	tiers: Frame<BucketTier>,
}

/// One tier's entry on a bucket track; serializes as a [`Bucket`](crate::Bucket).
#[derive(Default, Serialize)]
struct BucketTier {
	/// The closing readouts of entries that ended this epoch.
	#[serde(skip)]
	folded: Totals,
	/// `folded` plus this drain's live readouts.
	#[serde(flatten)]
	totals: Totals,
	paths: Frame<PathUsage>,
	labels: Frame<Presence>,
	/// Each listed label's rows that ended on an earlier drain, while another row
	/// keeps the label listed: a label's sessions in several roots are separate
	/// rows, and one ending must not take its counts off the label.
	#[serde(skip)]
	ended: HashMap<Path, Closed<Presence>>,
	/// This drain's ending rows, folded into `ended` once published.
	#[serde(skip)]
	ending: Vec<(Path, Presence)>,
	/// Each listed path's lifetimes that closed on an earlier drain, while a later
	/// one keeps the path listed: a reader sees no gap between them, so the row
	/// must not start over.
	#[serde(skip)]
	ended_paths: HashMap<Path, Closed<ClosedPath>>,
	/// This drain's closing path rows, folded into `ended_paths` once published.
	#[serde(skip)]
	ending_paths: Vec<(Path, ClosedPath)>,
}

/// What a row's closed runs counted, kept while a later run keeps the row listed.
#[derive(Default)]
struct Closed<V> {
	value: V,
	/// Whether this drain carried a later run of the row.
	listed: bool,
}

/// What a path's closed lifetimes counted, as its row carries it.
#[derive(Default)]
struct ClosedPath {
	publisher: Traffic,
	subscriber: Traffic,
}

/// One path's entry on a bucket track; serializes as a [`Usage`](crate::Usage)
/// without the sides that never moved, which a reader fills with zeros. A
/// relay path usually moves one way, so this halves the snapshot.
#[derive(Serialize)]
struct PathUsage {
	#[serde(skip_serializing_if = "Option::is_none")]
	publisher: Option<Traffic>,
	#[serde(skip_serializing_if = "Option::is_none")]
	subscriber: Option<Traffic>,
	#[serde(skip_serializing_if = "Option::is_none")]
	publishers: Option<Vec<String>>,
	#[serde(skip_serializing_if = "crate::Announced::is_empty")]
	announced: crate::Announced,
}

impl BucketTrack {
	/// Create the bucket's track, or only list it when `lister` serves it on demand.
	fn create(
		broadcast: &broadcast::Producer,
		lister: Option<&broadcast::Lister>,
		bucket: &Path,
	) -> Result<Self, moq_net::Error> {
		// A new counter run under its own name: readers keep its counters apart from
		// an earlier epoch's, and its first MoQ group is where they start.
		let epoch = Epoch::mint();
		let name = crate::bucket_track(bucket, &epoch);
		let snapshot = match lister {
			Some(lister) => {
				lister.add(name.as_str(), info())?;
				None
			}
			None => {
				let track = broadcast
					.create_track(name.as_str(), info())
					.ok_or(moq_net::Error::Duplicate)?;
				Some(Snapshot::new(track, config()))
			}
		};
		Ok(Self {
			name,
			snapshot,
			body: BucketBody {
				epoch,
				tiers: Frame::default(),
			},
			live: false,
			empty_since: None,
		})
	}

	/// Start a drain: every tier holds its folded totals and no live entries.
	fn reset(&mut self) {
		self.live = false;
		for (_, tier) in &mut self.body.tiers.entries {
			tier.totals = tier.folded.clone();
			tier.paths.entries.clear();
			tier.labels.entries.clear();
		}
	}

	/// `tier`'s entry, inserted on first sight, marking the bucket live.
	fn tier(&mut self, tier: &Tier) -> &mut BucketTier {
		self.live = true;
		let entries = &mut self.body.tiers.entries;
		let index = match entries.iter().position(|(label, _)| label == tier.label()) {
			Some(index) => index,
			None => {
				entries.push((tier.label().clone(), BucketTier::default()));
				entries.len() - 1
			}
		};
		&mut entries[index].1
	}

	/// Drop every live entry and the memory the last drain's rows took, for a bucket nobody
	/// reads. Called between drains, when every closed row is folded.
	fn release(&mut self) {
		self.snapshot = None;
		for (_, tier) in &mut self.body.tiers.entries {
			tier.paths = Frame::default();
			tier.labels = Frame::default();
			tier.ending = Vec::new();
			tier.ending_paths = Vec::new();
			tier.ended.shrink_to_fit();
			tier.ended_paths.shrink_to_fit();
		}
	}

	/// Add one traffic row, listing its path with each side that has moved when `list`.
	///
	/// A side can go idle while its entry lives on: the last viewer leaves but the publisher
	/// still holds the path, so the egress counters are kept and resume where they stopped.
	/// They never return to zero, so once moved a side stays in every frame until its entry
	/// leaves. A path that returns right after it closed is listed before it moves, too, so
	/// one missing from a frame really restarted.
	fn add_traffic(&mut self, entry: &TrafficEntry, list: bool) {
		let publisher = entry.publisher != Traffic::default();
		let subscriber = entry.subscriber != Traffic::default();
		let tier = self.tier(&entry.tier);
		let add = |totals: &mut Totals| {
			totals.publisher.add(entry.publisher);
			totals.subscriber.add(entry.subscriber);
		};
		add(&mut tier.totals);
		if entry.closed {
			add(&mut tier.folded);
		}
		let ended = tier.ended_paths.get_mut(&entry.path);
		let returned = ended.map(|closed| closed.listed = true).is_some();
		if !publisher && !subscriber && !returned {
			return;
		}
		let row = ClosedPath {
			publisher: path_row(entry.publisher),
			subscriber: path_row(entry.subscriber),
		};
		if list {
			tier.paths.entries.push((
				entry.path.clone(),
				PathUsage {
					publisher: publisher.then_some(row.publisher),
					subscriber: subscriber.then_some(row.subscriber),
					publishers: (!entry.publishers.is_empty()).then(|| entry.publishers.clone()),
					announced: crate::Announced {
						publisher: entry.announced.publisher.map(unix_millis),
						subscriber: entry.announced.subscriber.map(unix_millis),
					},
				},
			));
		}
		if entry.closed {
			tier.ending_paths.push((entry.path.clone(), row));
		}
	}

	/// Add one sessions row. The registry reports a label only while a session
	/// or request holds its counters, plus its final readout, so every row is
	/// listed (when `list`): a label held by an idle request must not drop out and return
	/// looking reset.
	fn add_sessions(&mut self, entry: &SessionEntry, list: bool) {
		let SessionEntry {
			label,
			tier,
			presence,
			closed,
			..
		} = entry;
		let tier = self.tier(tier);
		tier.totals.sessions.add(*presence);
		if let Some(ended) = tier.ended.get_mut(label) {
			ended.listed = true;
		}
		if list {
			tier.labels.entries.push((label.clone(), *presence));
		}
		if *closed {
			tier.folded.sessions.add(*presence);
			tier.ending.push((label.clone(), *presence));
		}
	}

	/// Whether this drain left the bucket empty for at least `linger`.
	fn lingered(&mut self, now: Instant, linger: Duration) -> bool {
		if self.live {
			self.empty_since = None;
			return false;
		}
		let since = *self.empty_since.get_or_insert(now);
		now.saturating_duration_since(since) >= linger
	}

	/// Finish this drain's frame and write it.
	fn publish(&mut self, stamp: Stamp) {
		let tiers = &mut self.body.tiers.entries;
		tiers.sort_unstable_by(|a, b| a.0.cmp(&b.0));
		for (_, tier) in tiers.iter_mut() {
			tier.paths.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
			tier.labels.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
			// Sessions under one label in several roots are separate rows.
			tier.labels.entries.dedup_by(|row, kept| {
				let same = row.0 == kept.0;
				if same {
					kept.1.add(row.1);
				}
				same
			});
			// A label's ended rows count while it stays listed, and leave with it.
			let BucketTier {
				paths,
				labels,
				ended,
				ending,
				ended_paths,
				ending_paths,
				..
			} = tier;
			ended.retain(|_, closed| std::mem::take(&mut closed.listed));
			for (label, presence) in &mut labels.entries {
				if let Some(closed) = ended.get(label) {
					presence.add(closed.value);
				}
			}
			for (label, presence) in ending.drain(..) {
				ended.entry(label).or_default().value.add(presence);
			}
			// Likewise a path's closed lifetimes, until the first drain without it. A side
			// that counted in one stays listed as long as the path does.
			ended_paths.retain(|path, closed| {
				if !std::mem::take(&mut closed.listed) {
					return false;
				}
				if let Ok(index) = paths.entries.binary_search_by(|row| row.0.cmp(path)) {
					let row = &mut paths.entries[index].1;
					let sides = [
						(&mut row.publisher, closed.value.publisher),
						(&mut row.subscriber, closed.value.subscriber),
					];
					for (side, closed) in sides {
						if closed != Traffic::default() {
							side.get_or_insert_default().add(closed);
						}
					}
				}
				true
			});
			for (path, row) in ending_paths.drain(..) {
				let closed = &mut ended_paths.entry(path).or_default().value;
				closed.publisher.add(row.publisher);
				closed.subscriber.add(row.subscriber);
			}
		}
		self.write(stamp);
	}

	/// Write this drain's finished frame while the track exists; moq-json skips an
	/// unchanged one. A frame too large to cache ends this bucket's track alone.
	fn write(&mut self, stamp: Stamp) {
		if let Some(snapshot) = &mut self.snapshot
			&& let Err(err) = snapshot.update(&self.body, stamp)
		{
			tracing::warn!(?err, name = self.name, "stats: failed to write bucket frame");
		}
	}

	/// Finish the track, a deliberate end that also unlists it.
	fn finish(mut self, lister: Option<&broadcast::Lister>) {
		if let Some(snapshot) = &mut self.snapshot {
			let _ = snapshot.finish();
		}
		finish_listing(lister, &self.name);
	}
}

/// Unlist a track `lister` serves on demand, as one that finished.
fn finish_listing(lister: Option<&broadcast::Lister>, name: &str) {
	if let Some(lister) = lister {
		// It fails only once the broadcast closed, which ended the listing.
		let _ = lister.finish(broadcast::Kind::Track, name);
	}
}

/// `traffic` as a bucket track's per-path row carries it: without the viewer and ingress timeliness
/// counters, which the totals and prefix tracks report, so a row per path stays small.
fn path_row(mut traffic: Traffic) -> Traffic {
	traffic.lag = Default::default();
	traffic.dropped = Default::default();
	traffic.drift = Default::default();
	traffic.timestamp_regressions = 0;
	traffic.stalls = 0;
	traffic
}

/// Each prefix of `path` from the root down to `path` itself, paired with the
/// next segment below it (`None` at `path`). An escaped `/` stays in its segment.
fn ancestors(path: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
	let mut parts = moq_net::path::parts(path);
	let mut end = Some(0);
	std::iter::from_fn(move || {
		let prefix = &path[..end?];
		let Some(segment) = parts.next() else {
			end = None;
			return Some((path, None));
		};
		// Segments are contiguous, one `/` apart.
		end = Some(if prefix.is_empty() {
			segment.len()
		} else {
			prefix.len() + 1 + segment.len()
		});
		Some((prefix, Some(segment)))
	})
}

impl NodePublisher {
	/// Announce a broadcast at `advertised`, or only create it while `task` is held, with its
	/// totals track and, at depth 0, the one bucket's track, which are both listed for the
	/// publisher's life and exist when `serve` says.
	fn create(task: &Task, advertised: &Path, serve: Serve) -> Option<Self> {
		// A fresh identity per announcement: a restart is a new broadcast, so no relay
		// resumes it from groups cached under the old one.
		let options = match task.hold {
			Some(_) => origin::RouteOptions::hidden(),
			None => origin::RouteOptions::default(),
		};
		let route = match task.origin.route(advertised, options) {
			Ok(route) => route,
			Err(err) => {
				tracing::warn!(advertised = ?advertised.as_str(), ?err, "stats: origin rejected stats broadcast");
				return None;
			}
		};
		tracing::debug!(advertised = %advertised, held = task.hold.is_some(), "stats: publishing broadcast");

		let dynamic = route.broadcast().requests();
		let name = TOTALS_TRACK;
		let created = match serve {
			Serve::Always => Output::create(route.broadcast(), name).map(|output| (Some(output), None)),
			Serve::OnDemand => dynamic.lister().and_then(|lister| {
				lister.add(name, info())?;
				Ok((None, Some(lister)))
			}),
		};
		let (output, lister) = match created {
			Ok(created) => created,
			Err(err) => {
				tracing::warn!(?err, name, "stats: failed to create track");
				return None;
			}
		};
		let totals = TotalsTrack {
			output,
			sums: Cumulative::new(),
		};

		let mut buckets = HashMap::new();
		if task.depth == 0 {
			match BucketTrack::create(route.broadcast(), lister.as_ref(), &Path::empty()) {
				Ok(track) => {
					buckets.insert(String::new(), track);
				}
				Err(err) => {
					tracing::warn!(?err, "stats: failed to create bucket track");
					return None;
				}
			}
		}

		// Buckets come and go from here on, each a live change to the listing.
		if let Some(lister) = &lister {
			lister.synced();
		}

		Some(Self {
			route,
			dynamic,
			lister,
			totals,
			presence: HashMap::new(),
			outcome_registry: None,
			outcomes: HashMap::new(),
			prefixes: HashMap::new(),
			buckets,
			retired: HashMap::new(),
		})
	}

	/// Make a broadcast created while held visible.
	fn announce(&self) -> Result<(), moq_net::Error> {
		self.route
			.announce()
			.inspect_err(|err| tracing::warn!(?err, "stats: origin rejected stats broadcast"))
	}

	/// Whether anyone reads the broadcast: one of its tracks, or its listing, as a reader
	/// waiting for a bucket does.
	fn wanted(&self) -> bool {
		let listed =
			|lister: &broadcast::Lister| matches!(lister.poll_wanted(&kio::Waiter::noop()), Poll::Ready(Ok(())));
		self.route.broadcast().demand().wanted() || self.lister.as_ref().is_some_and(listed)
	}

	/// Start a drain nobody reads: keep the cumulative counters alone, giving back every track
	/// and row buffer. A reader that joined since asks for its track again.
	fn reset_unread(&mut self) {
		self.totals.output = None;
		self.totals.sums.reset();
		self.presence = HashMap::new();
		self.prefixes = HashMap::new();
		for track in self.buckets.values_mut() {
			track.reset();
			track.release();
		}
	}

	/// Count one traffic row in the totals and its bucket, listing its path when `list`.
	fn add_traffic(&mut self, entry: &TrafficEntry, depth: usize, list: bool) {
		self.totals.sums.add(&entry.tier, entry.closed, |sum| {
			sum.publisher.add(entry.publisher);
			sum.subscriber.add(entry.subscriber);
		});
		if let Some(track) = self.bucket(&bucket_key(&entry.path, depth)) {
			track.add_traffic(entry, list);
		}
	}

	/// Count one sessions row in the totals and its bucket, listing its label when `list`.
	fn add_sessions(&mut self, entry: &SessionEntry, depth: usize, list: bool) {
		self.totals
			.sums
			.add(&entry.tier, entry.closed, |sum| sum.sessions.add(entry.presence));
		if let Some(track) = self.bucket(&bucket_key(&entry.label, depth)) {
			track.add_sessions(entry, list);
		}
	}

	/// Add this drain's rows to the pending frames, the totals, and every held presence and
	/// prefix track.
	fn collect(&mut self, report: &Report, tick: u64, depth: usize) {
		// Each row looks its ancestors up in the held set, so the cost is rows
		// times path depth, and nothing when no prefix is held.
		if !self.prefixes.is_empty() {
			for track in self.prefixes.values_mut() {
				track.reset();
			}
			for entry in &report.traffic {
				for (prefix, child) in ancestors(entry.path.as_str()) {
					if let Some(track) = self.prefixes.get_mut(prefix) {
						track.add(entry, child, tick);
					}
				}
			}
		}

		self.totals.sums.reset();
		for track in self.presence.values_mut() {
			track.sums.reset();
		}
		for track in self.buckets.values_mut() {
			track.reset();
		}
		for entry in &report.traffic {
			self.add_traffic(entry, depth, true);
		}
		for entry in &report.sessions {
			if let Some(track) = self.presence.get_mut(&entry.label) {
				track.sums.add(&entry.tier, entry.closed, |sum| sum.add(entry.presence));
			}
			self.add_sessions(entry, depth, true);
		}
	}

	/// Get or create the track for bucket `key`, `None` if the broadcast refused it.
	fn bucket(&mut self, key: &Path) -> Option<&mut BucketTrack> {
		if !self.buckets.contains_key(key.as_str()) {
			match BucketTrack::create(self.route.broadcast(), self.lister.as_ref(), key) {
				Ok(track) => {
					self.buckets.insert(key.to_string(), track);
				}
				Err(err) => {
					tracing::warn!(?err, bucket = %key, "stats: failed to create bucket track");
					return None;
				}
			}
		}
		self.buckets.get_mut(key.as_str())
	}

	/// End bucket tracks that lingered empty, then publish the pending frames.
	fn flush(&mut self, tick: u64, stamp: Stamp, depth: usize, linger: Duration) {
		// At depth 0 the one bucket's track lives for the producer's life.
		for (_, track) in self
			.buckets
			.extract_if(|_, track| depth > 0 && track.lingered(stamp.at, linger))
		{
			track.finish(self.lister.as_ref());
		}
		for track in self.buckets.values_mut() {
			track.publish(stamp);
		}

		self.totals.publish(stamp);
		for track in self.presence.values_mut() {
			track.publish(stamp);
		}
		for track in self.prefixes.values_mut() {
			track.publish(tick, stamp);
		}
	}

	/// Serve requests for outcomes, presence and prefix tracks, and for the counter tracks
	/// of a [`Serve::OnDemand`] broadcast.
	///
	/// A presence track is held only while requested, for any stats label, and
	/// answered at once with the label's current counters from `report`. It is
	/// reclaimed once its last consumer leaves, so the held set follows live
	/// readers. A prefix track follows the same rules for a broadcast prefix.
	/// A [`Serve::OnDemand`] counter track is held the same way, but its counters run
	/// whether or not it is held.
	/// Any other name is rejected: a bucket's track is served only while it is
	/// listed.
	fn serve_requests(&mut self, report: &Report, tick: u64, stamp: Stamp) {
		// Drop the unwanted before adopting, so a reader that joined as one dropped is
		// served again by this very drain.
		self.outcomes.retain(|label, track| {
			if let Err(error) = track.advance(stamp.timestamp) {
				tracing::warn!(%error, %label, "failed to end a session outcome interval");
				return false;
			}
			track.track.demand().wanted()
		});
		self.retired.clear();
		let presence = self.presence.extract_if(|_, track| track.output.unwanted());
		let released = presence.map(|(_, track)| (track.name, track.output.snapshot.largest));
		let prefixes = self.prefixes.extract_if(|_, track| track.output.unwanted());
		let released = released.chain(prefixes.map(|(_, track)| (track.name, track.output.snapshot.largest)));
		self.retired
			.extend(released.filter_map(|(name, largest)| Some((name, largest?))));
		if self.lister.is_some() {
			if let Some(output) = self.totals.output.take_if(|output| output.unwanted())
				&& let Some(largest) = output.snapshot.largest
			{
				self.retired.insert(TOTALS_TRACK.to_string(), largest);
			}
			for track in self.buckets.values_mut() {
				if let Some(snapshot) = track.snapshot.take_if(|snapshot| snapshot.unwanted())
					&& let Some(largest) = snapshot.largest
				{
					self.retired.insert(track.name.clone(), largest);
				}
			}
		}

		// Pop everything queued, keeping one request per name so each track is
		// built from an actual request.
		let mut labels: HashMap<Path, track::Request> = HashMap::new();
		let mut paths: HashMap<Path, track::Request> = HashMap::new();
		let mut totals = None;
		let mut buckets: HashMap<Path, track::Request> = HashMap::new();
		let noop = kio::Waiter::noop();
		while let Poll::Ready(Ok(request)) = self.dynamic.poll_requested_track(&noop) {
			if let Some(registry) = &self.outcome_registry
				&& let Some(label) = crate::parse_keyed_track(request.name(), crate::OUTCOMES)
			{
				self.outcomes.entry(label.clone()).or_insert_with(|| {
					let receiver = registry.outcomes(label).expect("enabled stats registry");
					let track = request.accept(
						track::Info::default()
							.with_timescale(moq_net::Timescale::MILLI)
							.with_compression(track::Compression::Deflate)
							.with_max_age(None),
					);
					OutcomeTrack {
						receiver,
						track,
						group: None,
						at: stamp.timestamp,
						first: true,
					}
				});
				continue;
			}
			if self.lister.is_some() {
				if request.name() == TOTALS_TRACK {
					totals.get_or_insert(request);
					continue;
				}
				if let Some((bucket, _)) = crate::parse_bucket_track(request.name())
					&& (self.buckets.get(bucket.as_str())).is_some_and(|track| track.name == request.name())
				{
					buckets.entry(bucket).or_insert(request);
					continue;
				}
			}
			let keyed = match parse_presence_track(request.name()) {
				Some(label) => Some((&mut labels, label)),
				None => parse_prefix_track(request.name())
					// No broadcast path is deeper than `MAX_PARTS`.
					.filter(|path| path.parts().count() <= Path::MAX_PARTS)
					.map(|path| (&mut paths, path)),
			};
			let Some((held, key)) = keyed else {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
				continue;
			};
			// A duplicate is dropped into a retry, which finds the live track.
			held.entry(key).or_insert(request);
		}

		for (label, request) in labels {
			self.adopt_presence(report, label, Some(request), stamp);
		}
		for (path, request) in paths {
			self.adopt_prefix(report, path, Some(request), tick, stamp);
		}
		if let Some(request) = totals {
			self.adopt_totals(Some(request), stamp);
		}
		for (bucket, request) in buckets {
			self.adopt_bucket(bucket.as_str(), Some(request), stamp);
		}
	}

	/// Hold a [`Serve::OnDemand`] broadcast's requested totals track, publishing its current
	/// counters so the subscription resolves at once.
	fn adopt_totals(&mut self, request: Option<track::Request>, stamp: Stamp) {
		// Defensive only, as in `adopt_presence`.
		if self.totals.output.is_some() {
			if let Some(request) = request {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
			}
			return;
		}
		let retired = self.retired.get(TOTALS_TRACK).copied();
		match Output::adopt(self.route.broadcast(), TOTALS_TRACK, request, retired) {
			Ok(output) => self.totals.output = Some(output),
			Err(err) => tracing::warn!(?err, "stats: failed to adopt totals track"),
		}
		self.totals.publish(stamp);
	}

	/// Hold a [`Serve::OnDemand`] broadcast's listed bucket track; see [`Self::adopt_totals`].
	fn adopt_bucket(&mut self, bucket: &str, request: Option<track::Request>, stamp: Stamp) {
		let track = self.buckets.get_mut(bucket).expect("only a listed bucket is adopted");
		if track.snapshot.is_some() {
			if let Some(request) = request {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
			}
			return;
		}
		let retired = self.retired.get(&track.name).copied();
		match adopt(self.route.broadcast(), &track.name, request, retired) {
			Ok(snapshot) => track.snapshot = Some(snapshot),
			Err(err) => tracing::warn!(?err, name = track.name, "stats: failed to adopt bucket track"),
		}
		track.write(stamp);
	}

	/// Hold a requested label's presence track, publishing its current counters
	/// so the subscription resolves at once. Cumulative from here on.
	fn adopt_presence(&mut self, report: &Report, label: Path, request: Option<track::Request>, stamp: Stamp) {
		// A request for a live track is served by the broadcast itself, so a
		// live one here means it ended and cannot update.
		if self.presence.contains_key(&label) {
			if let Some(request) = request {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
			}
			return;
		}
		let name = presence_track(&label);
		let retired = self.retired.get(&name).copied();
		let output = match Output::adopt(self.route.broadcast(), &name, request, retired) {
			Ok(output) => output,
			Err(err) => {
				tracing::warn!(?err, name, "stats: failed to adopt presence track");
				return;
			}
		};
		let mut track = PresenceTrack {
			name,
			output,
			sums: Cumulative::new(),
			wire_start: HashMap::new(),
		};
		for entry in report.sessions.iter().filter(|entry| entry.label == label) {
			track.sums.add(&entry.tier, entry.closed, |sum| sum.add(entry.presence));
			let start = track.wire_start.entry(entry.tier.label().clone()).or_default();
			start.add(entry.presence);
		}
		track.publish(stamp);
		self.presence.insert(label, track);
	}

	/// Hold a requested prefix track, publishing its current counters so the
	/// subscription resolves at once. Cumulative from here on.
	fn adopt_prefix(&mut self, report: &Report, path: Path, request: Option<track::Request>, tick: u64, stamp: Stamp) {
		// Defensive only, as in `adopt_presence`.
		if self.prefixes.contains_key(path.as_str()) {
			if let Some(request) = request {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
			}
			return;
		}
		let name = prefix_track(&path);
		let retired = self.retired.get(&name).copied();
		let output = match Output::adopt(self.route.broadcast(), &name, request, retired) {
			Ok(output) => output,
			Err(err) => {
				tracing::warn!(?err, name, "stats: failed to adopt prefix track");
				return;
			}
		};
		let mut track = PrefixTrack {
			name,
			output,
			tiers: HashMap::new(),
		};
		for entry in &report.traffic {
			let Some(rest) = entry.path.strip_prefix(&path) else {
				continue;
			};
			let child = rest.parts().next();
			track.add(entry, child, tick);
		}
		track.publish(tick, stamp);
		self.prefixes.insert(path.as_str().to_string(), track);
	}
}

/// The publish task ending, when the producer finishes or its last clone drops, or when its future is
/// cancelled, is a deliberate end of the broadcast, never a dropped track.
impl Drop for NodePublisher {
	/// Finish every track, then close the broadcast.
	fn drop(&mut self) {
		if let Some(output) = &mut self.totals.output {
			output.finish();
		}
		finish_listing(self.lister.as_ref(), TOTALS_TRACK);
		for track in self.presence.values_mut() {
			track.output.finish();
		}
		for track in self.prefixes.values_mut() {
			track.output.finish();
		}
		for (_, track) in self.buckets.drain() {
			track.finish(self.lister.as_ref());
		}
		for (_, track) in self.outcomes.drain() {
			if let Some(group) = track.group {
				let _ = finish_last(group);
			}
			let _ = track.track.finish();
		}
		self.route.broadcast().close();
	}
}

/// The leading `depth` segments of `path`, the bucket it publishes under, or the whole path
/// when it has no such head: it is shallower, or its `depth`th `/` is escaped.
fn bucket_key(path: &Path, depth: usize) -> Path {
	path.head(depth).unwrap_or_else(|| path.clone())
}

/// `<prefix>/node/<node>`, or `<prefix>/node` without a node. The fixed `node`
/// category leaves room for sibling categories (e.g. `<prefix>/cluster` for
/// relay-mesh stats) under the same prefix.
fn advertised_path(prefix: &Path, node: Option<&Path>) -> Result<Path, moq_net::path::Error> {
	let path = prefix.join(&Path::from_static("node"))?;
	match node {
		Some(node) => path.join(node),
		None => Ok(path),
	}
}

/// Run a test producer's publisher on the ambient runtime, with a view of the whole node.
#[cfg(test)]
pub(crate) fn spawned(built: crate::Result<(Producer, Publisher)>) -> Producer {
	let (producer, publisher) = built.expect("a valid test config");
	hold_whole(producer.registry());
	tokio::spawn(publisher.run());
	producer
}

/// Hold the empty level for `registry`'s life.
#[cfg(test)]
fn hold_whole(registry: &Registry) {
	std::mem::forget(registry.level(Path::empty()));
}

#[cfg(test)]
mod tests;
