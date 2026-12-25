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
	/// A registration for [`Self::prefix`] covers direct reads of the node and
	/// root broadcasts. Reads through a root mount are counted under the
	/// requested absolute path, so register `<root>/<prefix>` separately.
	pub registry: moq_net::stats::Config,
	/// Top-level path stats are published under (default `.stats`), never empty. The full
	/// advertised path is `<prefix>/node/<node>` (or `<prefix>/node` when
	/// `node` is unset), announced under a fresh [`Identity`](moq_net::Identity) each time. Also the
	/// registry's exclude prefix, so serving a stats broadcast doesn't generate
	/// more stats.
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
	/// bucket a [`bucket_track`](crate::bucket_track) on the node's broadcast.
	///
	/// Default `0` publishes one `bucket.<epoch>.json` track carrying every path, for
	/// the producer's life. `1` publishes one `<bucket>/bucket.<epoch>.json` track per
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
	/// With [`Self::roots`], also how long a root's view that is being read stays
	/// announced after the root's last session, at any depth.
	pub linger: Duration,
	/// Also publish each root's own view at
	/// [`root_prefix`](crate::root_prefix)`(prefix, root)/node/<node>`, for every
	/// non-empty root a session is scoped to (see
	/// [`SessionInfo::root`](moq_net::stats::SessionInfo::root)). Default off.
	///
	/// A root's view carries the traffic on paths at or under the root, named
	/// relative to it, and the sessions scoped to the root or beneath it, in the
	/// same counter tracks as the node's broadcast, bucketed where the node's are: by the
	/// leading [`Self::depth`] segments of the full path. Its counter tracks are listed like the
	/// node's, but each is built on the drain after a reader asks for it and dropped once nobody
	/// reads it. The view is announced while a session scoped
	/// to exactly that root is counted, plus the [`Self::linger`] while someone reads it, and a
	/// root returning after that is a new broadcast. The registry also stops counting
	/// `<prefix>` under each session's own root, where a relay mounts the view.
	pub roots: bool,
	/// Observe each drained report synchronously, before its frames are serialized.
	/// A final observation is delivered only when [`Producer::finish`] is called after
	/// the publisher starts. Dropping the producer, finishing before its first poll,
	/// origin refusal, and release failures do not produce a final observation.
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
			.field("roots", &self.roots)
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
			roots: false,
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

	/// Set whether each root's view is published too (default off). See
	/// [`Self::roots`].
	pub fn with_roots(mut self, roots: bool) -> Self {
		self.roots = roots;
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

/// Publishes a [`Registry`]'s counters as a stats broadcast, or nothing when [`disabled`](Self::disabled). Cheap to clone.
///
/// [`Producer::new`] builds the registry itself (wiring the config's prefix as
/// its exclude prefix) and returns the [`Publisher`] to run; hand sessions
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
	/// The publisher announces the stats broadcast once it runs, and publishes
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
			roots,
			observer,
		} = config;
		// An empty node is indistinguishable from "no node set"; collapse it so
		// downstream code only sees a single representation. We do this here
		// (not in `with_node`) so a directly-assigned `config.node` is covered too.
		let node = node.filter(|p| !p.is_empty());

		let path = Path::new(prefix.as_str()).map_err(crate::Error::InvalidPrefix)?;
		let mut registry = registry.with_exclude(prefix.clone());
		if roots {
			// Where a relay mounts each root's view: a read there counts as no root's traffic.
			registry = registry.with_exclude_rooted(prefix);
		}
		let registry = Registry::new(registry);
		let finished = kio::Producer::new(false);
		let task = Task {
			registry: registry.clone(),
			origin,
			prefix: path,
			node,
			depth,
			linger,
			interval,
			roots,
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
	/// The broadcast is announced on the first poll and ends when this resolves or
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
	#[cfg(feature = "async")]
	pub async fn run(mut self) {
		kio::wait(|waiter| self.poll_run(waiter)).await
	}
}

impl Running {
	/// Announce the stats broadcast, or only create it while held, unless the producer already
	/// finished, every [`Producer`] clone is gone, or the origin refused it.
	fn start(task: Task, finished: kio::Consumer<bool>, span: tracing::Span) -> Option<Self> {
		// A publisher first run after its producer ended announces nothing, so it
		// cannot replace a newer producer's broadcast on the same path.
		if finished.is_closed() || *finished.read() {
			return None;
		}
		let (drain, ticker) = span.in_scope(|| {
			let interval = task.interval;
			let drain = Drain::new(task)?;
			let mut ticker = kio::clock::interval(interval);
			ticker.set_missed_tick_behavior(kio::clock::MissedTickBehavior::Delay);
			Some((drain, ticker))
		})?;
		Some(Self {
			drain,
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
			if !finished && self.drain.poll_release(waiter).is_err() {
				return Poll::Ready(());
			}
			// Scheduled instants are at least an interval apart, even after a late tick,
			// so each drain gets an interval of its own to open its groups in.
			let tick = self.ticker.poll_tick(&mut waiter.context());
			self.drain.node.outcomes.retain(|label, track| {
				if let Err(error) = track.publish(waiter, finished || tick.is_ready()) {
					tracing::warn!(%error, %label, "failed to publish session outcome");
					return false;
				}
				true
			});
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
	roots: bool,
	observer: Option<Observer>,
	/// Every broadcast stays unannounced until this closes. `None` once it has, or if never held.
	hold: Option<kio::Consumer<()>>,
}

/// The publish task's state, kept across drains so a steady-state drain
/// reuses its buffers instead of allocating per entry.
struct Drain {
	task: Task,
	node: NodePublisher,
	/// Each root's view, keyed by root, when [`Config::roots`] is on.
	roots: HashMap<String, RootView>,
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
	/// Announce the node's broadcast, or only create it while held, which lives for the
	/// producer's life; `None` if the origin refused it.
	fn new(task: Task) -> Option<Self> {
		let advertised = advertised_path(&task.prefix, task.node.as_ref())
			.inspect_err(|err| tracing::warn!(%err, "stats: node path too long"))
			.ok()?;
		let mut node = NodePublisher::create(&task, &advertised, Serve::Always)?;
		node.outcome_registry = Some(task.registry.clone());
		let now = kio::clock::now();
		Some(Self {
			task,
			node,
			roots: HashMap::new(),
			report: Report::default(),
			tick: 0,
			base: (now, since_epoch(now)),
			last: None,
		})
	}

	/// Announce every broadcast once the hold releases, each carrying the counters drained
	/// meanwhile. Fails if the origin refused the node's.
	fn poll_release(&mut self, waiter: &kio::Waiter) -> Result<(), moq_net::Error> {
		match &self.task.hold {
			Some(hold) if hold.poll_closed(waiter).is_ready() => self.task.hold = None,
			_ => return Ok(()),
		}
		self.node.announce()?;
		for view in self.roots.values_mut() {
			// A refused view stays without a broadcast, as one refused at creation does.
			view.node.take_if(|node| node.announce().is_err());
		}
		Ok(())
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
		self.node.collect(&self.report, self.tick, self.task.depth);
		if self.task.roots {
			self.collect_roots();
		}
	}

	/// Sort this drain's rows into each root's view, creating a view for every root
	/// a live session row names and running each through its own publisher.
	///
	/// A row reaches every view at or above it, so the cost is rows times path depth. Only a
	/// view being read keeps a copy of its rows; one that is not just counts them.
	fn collect_roots(&mut self) {
		for view in self.roots.values_mut() {
			view.reset();
		}
		for entry in &self.report.sessions {
			// The node's own broadcast is the empty root's view.
			if entry.root.is_empty() {
				continue;
			}
			if !self.roots.contains_key(entry.root.as_str()) {
				// A row that already ended would announce a view only to retire it unread.
				if entry.closed {
					continue;
				}
				let view = RootView::create(&self.task, &entry.root);
				self.roots.insert(entry.root.as_str().to_string(), view);
			}
			self.roots.get_mut(entry.root.as_str()).expect("just ensured").live = true;
		}
		if self.roots.is_empty() {
			return;
		}
		for entry in &self.report.sessions {
			for (root, _) in ancestors(entry.root.as_str()) {
				let Some(view) = self.roots.get_mut(root) else {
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
			for (root, _) in ancestors(entry.path.as_str()) {
				let Some(view) = self.roots.get_mut(root) else {
					continue;
				};
				let mut entry = entry.clone();
				entry.path = entry
					.path
					.strip_prefix(&view.root)
					.expect("an ancestor prefixes its path");
				if view.read {
					view.report.traffic.push(entry);
				} else if let Some(node) = &mut view.node {
					node.add_traffic(&entry, view.depth, false);
				}
			}
		}
		for view in self.roots.values_mut() {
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
		self.node.flush(self.tick, stamp, self.task.depth, self.task.linger);
		// A label's presence track and a prefix's track exist only while
		// requested. See `serve_requests`.
		self.node.serve_requests(&self.report, self.tick, stamp);
		let linger = self.task.linger;
		// Dropping a view's publisher ends its broadcast.
		let held = self.task.hold.is_some();
		self.roots.retain(|_, view| !view.retired(stamp.at, linger, held));
		for view in self.roots.values_mut() {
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
		for snapshot in self.node.buckets.values().filter_map(|track| track.snapshot.as_ref()) {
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

/// One root's view of the node's counters: its rows, named relative to the root,
/// and the publisher of its broadcast.
struct RootView {
	root: Path,
	/// The node's depth less the root's own segments, so a view's buckets split the
	/// root's paths where the node's do: a root at or below the depth is one bucket.
	depth: usize,
	/// `None` when the root's broadcast could not be announced, held anyway so the
	/// refusal is logged once per run of the root rather than every drain.
	node: Option<NodePublisher>,
	/// Whether someone wanted one of the view's tracks when this drain began. A view nobody
	/// reads keeps its cumulative counters alone, with no track and no copy of its rows.
	read: bool,
	/// This drain's rows at or under the root, refilled every drain the view is read.
	report: Report,
	/// Whether this drain carried a session scoped to exactly this root.
	live: bool,
	/// When the root's last session left; `None` while it has one.
	empty_since: Option<Instant>,
}

impl RootView {
	/// Announce `root`'s view at `<root prefix>/node/<node>`, or only create it while held.
	fn create(task: &Task, root: &Path) -> Self {
		let node = crate::root_prefix(&task.prefix, root)
			.and_then(|prefix| advertised_path(&prefix, task.node.as_ref()))
			.inspect_err(|err| tracing::warn!(%err, %root, "stats: root path too long"))
			.ok()
			.and_then(|advertised| NodePublisher::create(task, &advertised, Serve::OnDemand));
		Self {
			root: root.clone(),
			depth: task.depth.saturating_sub(root.parts().count()),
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

	/// Whether this drain left the root without a session and the view without a reader, or
	/// without a session for at least `linger`: the linger keeps a reader's view across a gap
	/// in sessions, and an unread one has nobody to keep it for. Nobody can read a `held` view
	/// yet, so it lingers for whoever does once it is announced.
	fn retired(&mut self, now: Instant, linger: Duration, held: bool) -> bool {
		if self.live {
			self.empty_since = None;
			return false;
		}
		if !held && !self.node.as_ref().is_some_and(NodePublisher::wanted) {
			return true;
		}
		let since = *self.empty_since.get_or_insert(now);
		now.saturating_duration_since(since) >= linger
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

	fn write(&mut self, mut event: crate::Outcome) -> moq_json::Result<()> {
		use moq_net::stats::RefusalKind;
		// TEMPORARY MIGRATION: moq-stats and @moq/stats readers up to 0.22.4 fail on a reason they do
		// not know, so a record spells `limit` as `refused`; counters and summaries carry `limit`.
		// Delete in 0.23 (quest/0.23/auth-limit-refusal-023.md).
		if let crate::Outcome::Refused { reason, .. } = &mut event
			&& *reason == RefusalKind::Limit
		{
			*reason = RefusalKind::Refused;
		}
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
	// Only the node sees dialed paths. An aliased grant can name an unrelated root.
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

impl<V: Copy> Sum<V> {
	/// Start a drain: the value is its folded part until the drain's rows are
	/// added.
	fn reset(&mut self) {
		self.current = self.folded;
	}

	/// Add one readout, folding it for good when it is `closed`.
	fn add(&mut self, closed: bool, add: impl Fn(&mut V)) {
		add(&mut self.current);
		if closed {
			add(&mut self.folded);
		}
	}
}

impl<V: Copy + Default> Cumulative<V> {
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
		frame
			.entries
			.extend(self.tiers.iter().map(|(tier, sum)| (tier.label().clone(), sum.current)));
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
	/// Keyed by the child's next path segment. A child is dropped on the first
	/// drain with no row under it, so its folded tail stays only in `rollup`.
	children: HashMap<String, ChildSum>,
}

#[derive(Default)]
struct ChildSum {
	sum: Sum<Usage>,
	/// The last drain that carried a row under this child.
	seen: u64,
}

impl PrefixTrack {
	fn reset(&mut self) {
		for sums in self.tiers.values_mut() {
			sums.rollup.reset();
			sums.own.reset();
			for child in sums.children.values_mut() {
				child.sum.reset();
			}
		}
	}

	/// Add one row at or under the prefix: at it when `child` is `None`, else
	/// under that direct child.
	fn add(&mut self, entry: &TrafficEntry, child: Option<&str>, tick: u64) {
		let usage = Usage {
			publisher: entry.publisher,
			subscriber: entry.subscriber,
			announced: crate::Announced::default(),
		};
		let add = |sum: &mut Usage| sum.add(usage);
		let sums = tier_entry(&mut self.tiers, &entry.tier);
		sums.rollup.add(entry.closed, add);
		let Some(child) = child else {
			sums.own.add(entry.closed, add);
			return;
		};
		if !sums.children.contains_key(child) {
			sums.children.insert(child.to_string(), ChildSum::default());
		}
		let state = sums.children.get_mut(child).expect("just ensured");
		state.seen = tick;
		state.sum.add(entry.closed, add);
	}

	/// Publish each tier's sums, dropping children this drain carried no row
	/// for.
	fn publish(&mut self, tick: u64, stamp: Stamp) {
		for (tier, sums) in self.tiers.iter_mut() {
			sums.children.retain(|_, child| child.seen == tick);
			self.output.frame.entries.push((
				tier.label().clone(),
				Prefix {
					publisher: sums.rollup.current.publisher,
					subscriber: sums.rollup.current.subscriber,
					own: sums.own.current,
					children: sums
						.children
						.iter()
						.map(|(segment, child)| (segment.clone(), child.sum.current))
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
			tier.totals = tier.folded;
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

/// Run a test producer's publisher on the ambient runtime.
#[cfg(test)]
pub(crate) fn spawned(built: crate::Result<(Producer, Publisher)>) -> Producer {
	let (producer, publisher) = built.expect("a valid test config");
	tokio::spawn(publisher.run());
	producer
}

#[cfg(test)]
mod tests {
	mod finish;
	mod hold;
	mod path_lifetime;
	mod root_views;

	/// The group budget every stats track has under test, small enough that a test
	/// overflows it with a handful of paths.
	pub(super) const MAX_GROUP_BYTES: u64 = 64 * 1024;

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	/// A drain at the current instant in interval `group`, of a second each.
	fn stamp(group: u64) -> Stamp {
		Stamp {
			at: kio::clock::now(),
			timestamp: Timestamp::from_secs(group).unwrap(),
			group,
		}
	}

	/// Dropping a track nobody wants ends it cleanly, and a reader that joined a served track
	/// before the drop is handed to the broadcast's handler as a fresh request rather than failing.
	#[kio::test]
	async fn dropping_an_unwanted_track_serves_a_late_reader_again() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut requests = broadcast.requests();
		let consumer = broadcast.consume();
		let frame = |n| Frame {
			entries: vec![(Path::from_static("a"), n)],
		};

		let mut snapshot = Snapshot::<Frame<u64>>::new(broadcast.create_track("t.json", info()).unwrap(), config());
		snapshot.update(&frame(1), stamp(1)).unwrap();
		assert!(snapshot.unwanted(), "nobody reads it yet");
		let demand = snapshot.track.as_ref().unwrap().demand();
		drop(snapshot);
		assert!(matches!(demand.closed().await, Ok(())));

		// Served from a request, as only such a track is asked for again once dropped while read.
		let first = consumer.track("t.json").unwrap().subscribe(None);
		let request = requests.requested_track().await.unwrap();
		let mut snapshot = Snapshot::<Frame<u64>>::new(request.accept(info()), config());
		drop(first.await.unwrap());
		snapshot.update(&frame(1), stamp(1)).unwrap();
		assert!(snapshot.unwanted());
		// Joins after the unwanted reading the drain acted on.
		let reader = consumer.track("t.json").unwrap().subscribe(None).await.unwrap();
		drop(snapshot);
		let again = requests.requested_track().await.unwrap();
		assert_eq!(again.name(), "t.json");
		drop(reader);
	}

	/// A joiner once the deltas outweigh the track's ratio gets a fresh snapshot group in
	/// the next interval, even of an unchanged value, and deltas resume in it.
	#[test]
	fn a_joiner_over_the_ratio_gets_a_snapshot_next_interval() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		// Uncompressed, so the refresh ratio is judged on the plain frame sizes below.
		let track = broadcast
			.create_track("t.json", info().with_compression(moq_net::track::Compression::None))
			.unwrap();
		let mut snapshot = Snapshot::<Frame<u64>>::new(track.clone(), moq_json::snapshot::Config::default());
		let frame = |n| Frame {
			entries: vec![(Path::from_static("a"), n)],
		};
		let refreshing = |track: &track::Producer| track.demand().poll_refresh(&kio::Waiter::noop()).is_ready();

		// A 7 byte snapshot and nine 7 byte deltas: past eight snapshots.
		for n in 0..10 {
			snapshot.update(&frame(n), stamp(5)).unwrap();
		}
		assert_eq!(snapshot.largest, Some(5_000));
		let _late = track.subscribe(None);
		assert!(refreshing(&track), "the join asks for a fresh group");

		// The interval already has its group, so the snapshot waits for the next one.
		assert!(snapshot.update(&frame(9), stamp(5)).unwrap().is_none());
		assert_eq!(snapshot.largest, Some(5_000));

		assert!(
			snapshot.update(&frame(9), stamp(6)).unwrap().is_some(),
			"restated though unchanged"
		);
		assert_eq!(snapshot.largest, Some(6_000), "started at its drain's timestamp");
		assert!(snapshot.update(&frame(10), stamp(6)).unwrap().is_some());
		assert_eq!(snapshot.largest, Some(6_000), "the next change is a delta");
	}

	#[test]
	fn an_interval_under_a_millisecond_is_refused() {
		let (origin, _driver) = origin::Producer::new(origin::Config::default());
		let built = Producer::new(Config::new(origin.clone()).with_interval(Duration::ZERO));
		assert!(matches!(built, Err(crate::Error::ShortInterval)));
		let built = Producer::new(Config::new(origin).with_interval(Duration::from_micros(999)));
		assert!(matches!(built, Err(crate::Error::ShortInterval)));
	}

	#[test]
	fn an_empty_prefix_is_refused() {
		let (origin, _driver) = origin::Producer::new(origin::Config::default());
		let built = Producer::new(Config::new(origin).with_prefix(moq_net::Prefix::all()));
		assert!(matches!(built, Err(crate::Error::EmptyPrefix)));
	}

	#[test]
	fn a_disabled_producer_drops_bumps() {
		assert!(!Producer::disabled().registry().is_enabled());
	}

	/// A group closed because the next one starts ends where that one begins, so a
	/// lite-07 reader accounts the span between them.
	#[tokio::test]
	async fn a_group_ends_where_the_next_starts() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		// Uncompressed, so the refresh ratio is judged on the plain frame sizes.
		let track = broadcast
			.create_track("t.json", info().with_compression(moq_net::track::Compression::None))
			.unwrap();
		let mut snapshot = Snapshot::<Frame<u64>>::new(track.clone(), moq_json::snapshot::Config::default());
		let frame = |n| Frame {
			entries: vec![(Path::from_static("a"), n)],
		};

		let mut cursor = track.subscribe(None);
		// A snapshot and nine deltas: past the track's refresh ratio.
		for n in 0..10 {
			snapshot.update(&frame(n), stamp(5)).unwrap();
		}
		let first = cursor.recv_group().await.unwrap().unwrap();
		assert_eq!(first.end(), None, "open until the next group");

		// A joiner asks for a fresh group, which closes the first at its own start.
		let _late = track.subscribe(None);
		assert!(snapshot.update(&frame(9), stamp(6)).unwrap().is_some());
		assert_eq!(first.end(), Some(6_000));
	}

	/// A relay origin, and the cache pool its copies are billed to.
	fn relay() -> (origin::Producer, moq_net::cache::Pool) {
		let mut config = origin::Config::default();
		// A relay carries what it learned on to its other peers (moq-lite-07).
		config.proxy = true;
		let pool = config.pool.clone();
		let (origin, driver) = origin::Producer::new(config);
		tokio::spawn(moq_net::clock::run(driver));
		(origin, pool)
	}

	/// Drive `drain` until `future` resolves.
	async fn pumping<T>(drain: &mut Drain, future: impl std::future::Future<Output = T>) -> T {
		pumping_at(drain, Instant::now(), future).await
	}

	/// Drive `drain` at `now` until `future` resolves, one interval of frame time
	/// per drain, as the publish task would.
	async fn pumping_at<T>(drain: &mut Drain, now: Instant, future: impl std::future::Future<Output = T>) -> T {
		let mut future = std::pin::pin!(future);
		for _ in 0..1000 {
			drain.collect();
			drain.publish(now);
			if let Some(result) = futures::FutureExt::now_or_never(future.as_mut()) {
				return result;
			}
			tokio::time::advance(drain.task.interval).await;
		}
		panic!("protocol request did not settle while pumping the stats producer");
	}

	/// Serve `upstream` to `downstream` over an in-memory `version` session.
	async fn link(
		upstream: &origin::Producer,
		downstream: &origin::Producer,
		version: moq_net::Version,
	) -> [moq_net::Session; 2] {
		metered_link(upstream, downstream, version, Default::default()).await
	}

	async fn metered_link(
		upstream: &origin::Producer,
		downstream: &origin::Producer,
		version: moq_net::Version,
		session: moq_net::stats::Session,
	) -> [moq_net::Session; 2] {
		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (client_transport, server_transport) = moq_net::transport::memory::pair(config);
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(downstream.clone().with_link(origin::Link::Peer));
		let server = moq_net::Server::new()
			.with_stats(session)
			.with_versions(version.into())
			.with_publisher(upstream.consume().with_hidden(true));
		let client = async {
			let (session, driver) = client.connect(kio::clock::now(), client_transport).await.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		};
		let server = async {
			let (session, driver) = server
				.accept(kio::clock::now(), std::sync::Arc::new(server_transport))
				.await
				.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		};
		let (a, b) = tokio::join!(client, server);
		[a, b]
	}

	/// Real protocol relays keep their idle track cache while upstream presence
	/// is reclaimed. A re-hold must refresh that cache before exposing any frame.
	#[tokio::test(start_paused = true)]
	async fn reheld_wire_presence_refreshes_two_relay_caches() {
		for version in ["moq-lite-06", "moq-lite-07"].map(|value| value.parse().unwrap()) {
			let registry = Registry::new(moq_net::stats::Config::new());
			let origin = produce_origin();
			let mut drain = Drain::new(Task {
				registry: registry.clone(),
				origin: origin.clone(),
				prefix: moq_net::Path::from_static(".stats"),
				node: None,
				depth: 0,
				linger: DEFAULT_LINGER,
				// Hundreds of drains, each an interval apart, stay inside the relays' cache.
				interval: Duration::from_millis(10),
				roots: false,
				observer: None,
				hold: None,
			})
			.unwrap();
			let (middle, middle_cache) = relay();
			let (edge, edge_cache) = relay();
			let _links = [
				link(&origin, &middle, version).await,
				link(&middle, &edge, version).await,
			];
			let session = registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room")));
			let counters = moq_net::transport::Wire::new();
			let _wire = session.wire(counters.clone());
			let store = |n: u64| {
				counters.set_sent_bytes(n);
				counters.set_received_bytes(n * 2);
			};
			store(40);
			drain.collect();
			drain.publish(Instant::now());
			let consumer = edge.consume().with_hidden(true);
			let mut events = consumer.routes();
			let (route, active) = next_update(&mut events).await.unwrap();
			assert!(active);
			assert_eq!(route.prefix.as_str(), ".stats/node");
			let broadcast = consumer.request(".stats/node", None).await.unwrap();
			let name = presence_track(moq_net::Path::from_static("room"));
			let mut previous = None;
			// The earlier hold's first group, which it finished.
			let mut earlier = None;
			for (reading, delta) in [(40, 11), (1_000, 7)] {
				store(reading);
				let track = broadcast.track(&name).unwrap();
				let mut reader = moq_json::snapshot::Consumer::<PresenceFrame>::new(track.clone(), Default::default());
				pumping(&mut drain, track.info()).await.unwrap();
				let mut cursor = pumping(&mut drain, broadcast.track(&name).unwrap().subscribe(None))
					.await
					.unwrap();
				let group = pumping(&mut drain, cursor.recv_group()).await.unwrap().unwrap();
				if let Some(old) = previous {
					assert!(group.start > old, "re-hold must have a fresh group identity");
				}
				// lite-06 carries a drop as OLD, which no history reader is owed.
				if let Some(old) = earlier.replace(group.start)
					&& version.to_string() != "moq-lite-06"
				{
					// The edge still caches the earlier hold's finished groups. The re-hold drops
					// the keys below its first group rather than skipping them, so a history reader
					// still gets one, and no skip contradicts it.
					let history = track::Subscription::default()
						.with_ranges([track::Range::from(track::Start::Time(old)).with_order(track::Order::Ascending)]);
					let mut ordered = pumping(&mut drain, broadcast.track(&name).unwrap().subscribe(history))
						.await
						.unwrap()
						.ordered();
					let item = match pumping(&mut drain, ordered.next_item()).await.unwrap().unwrap() {
						track::Item::Group(cached) => format!("group {}", cached.start),
						track::Item::Gap { range, error, .. } => format!("gap {range:?} {error}"),
						_ => "another item".to_string(),
					};
					assert_eq!(
						item,
						format!("group {old}"),
						"{version}: the earlier hold's cached group"
					);
				}
				drop(group);
				drop(cursor);
				let initial = pumping(&mut drain, reader.next()).await.unwrap().unwrap().value;
				assert_eq!(
					(initial[""].wire_tx, initial[""].wire_rx),
					(0, 0),
					"a cache exposed an earlier hold's bytes"
				);
				store(reading + delta);
				drain.collect();
				drain.publish(Instant::now());
				let next = pumping(&mut drain, reader.next()).await.unwrap().unwrap().value;
				assert_eq!((next[""].wire_tx, next[""].wire_rx), (delta, delta * 2));
				// Cross the codec's group budget naturally, leaving a completed
				// group cached when unsubscribe aborts the still-open last group.
				for extra in 1..=300 {
					store(reading + delta + extra);
					let next = pumping(&mut drain, reader.next()).await.unwrap().unwrap().value;
					assert_eq!(
						(next[""].wire_tx, next[""].wire_rx),
						(delta + extra, (delta + extra) * 2)
					);
				}
				let mut cursor = pumping(&mut drain, broadcast.track(&name).unwrap().subscribe(None))
					.await
					.unwrap();
				previous = Some(pumping(&mut drain, cursor.recv_group()).await.unwrap().unwrap().start);
				drop(cursor);
				drop(reader);
				for _ in 0..100 {
					tokio::task::yield_now().await;
					drain.collect();
					drain.publish(Instant::now());
					if drain.node.presence.is_empty() {
						break;
					}
				}
				assert!(
					drain.node.presence.is_empty(),
					"relays must release upstream demand while retaining their idle cache"
				);
				assert!(
					middle_cache.used() > 0 && edge_cache.used() > 0,
					"idle cache: middle={} edge={}",
					middle_cache.used(),
					edge_cache.used()
				);
			}
			let total = drain.node.totals.sums.tiers[&Tier::default()].current.sessions;
			assert_eq!(
				(total.wire_tx, total.wire_rx),
				(1_307, 2_614),
				"broadcast totals never reset on re-hold"
			);
		}
	}

	/// A reader that waits for late groups reads a stats group to its end even when the next
	/// group lands first, as it can on a relay when the group's finish trails the next
	/// group's stream. A cut there would drop the deltas a counter's reader needs.
	#[tokio::test(start_paused = true)]
	async fn a_patient_reader_waits_for_a_finish_behind_the_next_group() {
		for version in ["moq-lite-06", "moq-lite-07"].map(|value| value.parse().unwrap()) {
			let origin = produce_origin();
			let route = origin
				.route(Path::from_static(".stats/node"), origin::RouteOptions::default())
				.unwrap();
			let track = route.broadcast().create_track("t.json", info()).unwrap();
			let (middle, _middle_cache) = relay();
			let (edge, _edge_cache) = relay();
			let _links = [
				link(&origin, &middle, version).await,
				link(&middle, &edge, version).await,
			];
			let at = |secs| Timestamp::from_secs(secs).unwrap();
			let mut first = track
				.append_group(moq_net::frame::Frame::new(at(1), b"{}".to_vec()))
				.unwrap();

			let consumer = edge.consume().with_hidden(true);
			let remote = consumer.request(".stats/node", None).await.unwrap();
			let patient = track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
				min: None,
				max: Some(Duration::from_secs(10)),
			})]);
			let mut ordered = remote
				.track("t.json")
				.unwrap()
				.subscribe(patient)
				.await
				.unwrap()
				.ordered();
			// Keys below where the subscription began were never this reader's.
			let mut reading = ordered.next_group().await.unwrap().unwrap();
			assert_eq!(reading.read_frame().await.unwrap().unwrap().payload, b"{}".as_slice());
			first
				.write_frame(moq_net::frame::Frame::new(at(2), b"{\"a\":1}".to_vec()))
				.unwrap();
			assert_eq!(
				reading.read_frame().await.unwrap().unwrap().payload,
				b"{\"a\":1}".as_slice()
			);

			let second = track
				.append_group(moq_net::frame::Frame::new(at(3), b"{\"a\":1}".to_vec()))
				.unwrap();
			// A latest-only reader at the edge sees the next group arrive there.
			let mut latest = remote.track("t.json").unwrap().subscribe(None).await.unwrap();
			while latest.recv_group().await.unwrap().unwrap().start != second.start {}
			let after_first = first.start + 1;
			first.finish().unwrap();
			assert!(
				reading.read_frame().await.unwrap().is_none(),
				"{version}: the group ends cleanly"
			);
			// Lite-06 has no SUBSCRIBE_SKIP, so its publisher names the keys between the two groups
			// with a drop, which reads as superseded: a gap before the next group, never over the
			// first.
			if version == "moq-lite-06".parse().unwrap() {
				match ordered.next_item().await.unwrap().unwrap() {
					track::Item::Gap { range, .. } => assert_eq!(range, after_first..second.start, "{version}"),
					track::Item::Group(group) => panic!("{version}: group {} with no gap before it", group.start),
					_ => panic!("{version}: unexpected item"),
				}
			}
			match ordered.next_item().await.unwrap().unwrap() {
				track::Item::Group(group) => assert_eq!(group.start, second.start, "{version}"),
				track::Item::Gap { range, error, .. } => panic!("{version}: groups {range:?} given up: {error}"),
				_ => panic!("{version}: unexpected item"),
			}
		}
	}

	/// A frame that outgrows the group budget drops the track instead of leaving readers on
	/// their last snapshot.
	#[tokio::test]
	async fn oversized_frame_drops_the_track() {
		use futures::FutureExt;
		type Value = BTreeMap<String, u64>;

		let broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut output = Output::<u64>::create(&broadcast, "t.json").unwrap();
		let mut publish = |keys: Vec<Path>, value: u64| {
			output.frame.entries.extend(keys.into_iter().map(|key| (key, value)));
			output.publish("t.json", stamp(value));
		};
		publish(vec![Path::from_static("small")], 1);

		let track = consumer.track("t.json").unwrap();
		let mut reader = moq_json::snapshot::Consumer::<Value>::new(track, Default::default());
		let mut next = || {
			reader
				.next()
				.now_or_never()
				.unwrap()
				.map(|value| value.map(|value| value.value))
		};
		assert_eq!(next().unwrap(), Some(Value::from([("small".to_string(), 1)])));

		publish(oversized_paths(""), 2);
		let end = next();
		assert!(
			matches!(end, Err(moq_json::Error::Net(moq_net::Error::Dropped))),
			"{end:?}"
		);
	}

	/// Distinct paths under `prefix` whose JSON overflows [`MAX_GROUP_BYTES`], since
	/// one path holds at most [`Path::MAX_BYTES`].
	fn oversized_paths(prefix: &str) -> Vec<Path> {
		let filler = "a".repeat(Path::MAX_BYTES - 16);
		(0..=MAX_GROUP_BYTES as usize / filler.len())
			.map(|i| Path::new(&format!("{prefix}{i}/{filler}")).unwrap())
			.collect()
	}

	/// Build an origin producer, spawning its driver on the ambient runtime.
	fn produce_origin() -> moq_net::origin::Producer {
		let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		if tokio::runtime::Handle::try_current().is_ok() {
			tokio::spawn(moq_net::clock::run(driver));
		} else {
			// A sync test: nothing polls the driver, and dropping it would tear
			// the origin down, so leak it and rely on the synchronous half.
			std::mem::forget(driver);
		}
		producer
	}

	/// The next route and whether it is active.
	async fn next_update(announced: &mut moq_net::origin::Routes) -> Option<(moq_net::announce::Announce, bool)> {
		match announced.next().await? {
			moq_net::origin::RouteEvent {
				kind:
					moq_net::origin::RouteKind::Start
					| moq_net::origin::RouteKind::Update
					| moq_net::origin::RouteKind::Restart,
				announce: route,
				..
			} => Some((route, true)),
			moq_net::origin::RouteEvent {
				kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
				announce: route,
				..
			} => Some((route, false)),
			other => panic!("unexpected route event {other:?}"),
		}
	}

	use std::collections::BTreeMap;

	use moq_net::stats::{Registry, Tier};
	use moq_net::{Identity, Timestamp, broadcast, track};

	use super::*;
	use crate::{PrefixFrame, PresenceFrame, TotalsFrame};

	fn test_producer(node: Option<&str>) -> (Producer, origin::Producer) {
		let origin = produce_origin();
		let producer = crate::produce::spawned(Producer::new(
			Config::new(origin.clone()).with_node(node.map(|s| Path::try_from(s.to_string()).unwrap())),
		));
		(producer, origin)
	}

	/// Kept-alive handles from [`feed`]: dropping them closes the subscription and the
	/// announce (bumping the `_closed` counters).
	#[expect(dead_code, reason = "held for their drop, never read")]
	struct Feed {
		announced: origin::Routes,
		source: origin::Route,
		consumer: broadcast::Consumer,
		sub: Option<track::Subscriber>,
	}

	/// Drive a tagged egress broadcast so `registry` records publisher-side traffic on
	/// `path` under `tier`. The local publisher (ingress) is left untagged, so only the
	/// egress (publisher) counters move, matching how a relay bills read-out traffic.
	///
	/// Announces the broadcast; if `subscribe`, opens one subscription and reads a group
	/// of `frames` frames of `frame_size` bytes each (so `bytes`/`frames`/`groups` move).
	async fn feed(
		registry: &Registry,
		tier: Tier,
		path: &str,
		subscribe: bool,
		frames: usize,
		frame_size: usize,
	) -> Feed {
		let ctx = registry
			.tier(tier)
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("feed")));
		let origin = produce_origin();
		// Egress (publisher side) is tagged; the local publisher stays untagged.
		let egress = origin.consume().with_stats(ctx);

		let mut announced = egress.routes();
		let source = origin
			.route(path, moq_net::origin::RouteOptions::default())
			.expect("route");
		let producer = source.broadcast().create_track("video", timed()).expect("create_track");

		let (_, active) = next_update(&mut announced).await.expect("announce");
		assert!(active);
		let consumer = egress.request(path, None).await.expect("resolve");

		let sub = if subscribe {
			let mut sub = consumer
				.track("video")
				.expect("track")
				.subscribe(None)
				.await
				.expect("subscribe");

			if frames > 0 {
				let mut group = producer
					.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; frame_size]))
					.expect("group");
				for _ in 1..frames {
					group
						.write_frame(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; frame_size]))
						.expect("write");
				}
				group.finish().expect("close");

				let mut group = sub.recv_group().await.expect("recv").expect("group");
				while group.read_frame().await.expect("read").is_some() {}
			}
			Some(sub)
		} else {
			None
		};

		Feed {
			announced,
			source,
			consumer,
			sub,
		}
	}

	/// Awaits the stats announce and returns its broadcast.
	async fn announced(origin: &origin::Producer) -> (String, moq_net::broadcast::Consumer) {
		let mut consumer = origin.consume().with_hidden(true).routes();
		tokio::time::advance(Duration::from_millis(1)).await;
		let (update, active) = next_update(&mut consumer).await.expect("expected announce");
		assert!(active);
		let broadcast = origin.consume().request(&update.prefix, None).await.expect("resolve");
		(update.prefix.as_str().to_string(), broadcast)
	}

	/// Advance past one publish interval so the task drains and writes frames.
	async fn drive_tick() {
		tokio::time::advance(Duration::from_millis(1100)).await;
		// Yield several times to let the task wake, drain the registry, write
		// the frames, and re-await the next tick.
		for _ in 0..4 {
			tokio::task::yield_now().await;
		}
	}

	/// The latest buffered frame on bucket `bucket`'s track.
	async fn read_bucket(broadcast: &moq_net::broadcast::Consumer, bucket: &str) -> crate::BucketFrame {
		let track = broadcast
			.track(
				&crate::listed_bucket_track(broadcast, &moq_net::Path::new(bucket).unwrap())
					.await
					.expect("listed"),
			)
			.expect("track");
		let mut reader = moq_json::snapshot::Consumer::<crate::BucketFrame>::new(track, Default::default());
		reader.latest().await.expect("read").expect("frame").value
	}

	/// The default tier's egress per path on the depth-0 bucket's latest frame.
	async fn read_egress(broadcast: &moq_net::broadcast::Consumer) -> BTreeMap<String, Traffic> {
		let mut frame = read_bucket(broadcast, "").await;
		let bucket = frame.tiers.remove("").unwrap_or_default();
		bucket
			.paths
			.into_iter()
			.map(|(path, usage)| (path, usage.publisher))
			.collect()
	}

	/// A snapshot reader over a stats track, polled without blocking.
	struct Reader<T>(moq_json::snapshot::Consumer<T>);

	impl<T: serde::de::DeserializeOwned + Unpin> Reader<T> {
		fn new(track: track::Consumer) -> Self {
			Self(moq_json::snapshot::Consumer::new(track, Default::default()))
		}

		/// The next reconstructed state, `None` once nothing more is buffered.
		fn try_next(&mut self) -> Option<T> {
			match self.0.poll_next(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(value))) => Some(value.value),
				Poll::Ready(Err(err)) => panic!("read: {err}"),
				Poll::Ready(Ok(None)) | Poll::Pending => None,
			}
		}

		/// The newest buffered state, `None` when nothing is buffered.
		fn try_last(&mut self) -> Option<T> {
			let mut last = None;
			while let Some(value) = self.try_next() {
				last = Some(value);
			}
			last
		}
	}

	async fn reader<T: serde::de::DeserializeOwned + Unpin>(
		broadcast: &moq_net::broadcast::Consumer,
		name: &str,
	) -> Reader<T> {
		let track = broadcast.track(name).expect("track");
		let reader = Reader::new(track.clone());
		track.info().await.expect("subscribe");
		reader
	}

	/// The latest buffered totals frame.
	async fn read_totals(broadcast: &moq_net::broadcast::Consumer) -> TotalsFrame {
		let track = broadcast.track(crate::TOTALS_TRACK).expect("track");
		let mut reader = moq_json::snapshot::Consumer::<TotalsFrame>::new(track, Default::default());
		reader.latest().await.expect("read").expect("frame").value
	}

	/// The default tier's totals in the latest buffered totals frame.
	async fn default_totals(broadcast: &moq_net::broadcast::Consumer) -> Totals {
		read_totals(broadcast).await.get("").copied().unwrap_or_default()
	}

	/// The next presence state off a track, `None` once nothing more is buffered.
	fn try_presence(track: &mut Reader<PresenceFrame>) -> Option<PresenceFrame> {
		track.try_next()
	}

	async fn subscribe(broadcast: &moq_net::broadcast::Consumer, name: &str) -> track::Ordered {
		broadcast
			.track(name)
			.expect("track")
			.subscribe(None)
			.await
			.expect("subscribe")
			.ordered()
	}

	/// The same, without blocking: `None` once nothing more is buffered.
	fn try_next_frame(track: &mut track::Ordered) -> Option<moq_net::frame::Frame> {
		use futures::FutureExt;
		let mut group = track.next_group().now_or_never()?.expect("ok")?;
		group.read_frame().now_or_never()?.expect("ok")
	}

	/// The advertised path appends a multi-segment node and drops an empty
	/// one. Observed through the announced path, since the task announces at
	/// construction.
	#[tokio::test(start_paused = true)]
	async fn new_drops_empty_node() {
		let (_producer, origin) = test_producer(Some("sjc/1"));
		assert_eq!(announced(&origin).await.0, ".stats/node/sjc/1");

		let (_producer, origin) = test_producer(Some(""));
		assert_eq!(announced(&origin).await.0, ".stats/node");
	}

	/// A drain that runs late is numbered by its schedule, so the next on-time
	/// drain still opens its own group and publishes its readout on the plain
	/// track, which writes every frame as a fresh group.
	#[tokio::test(start_paused = true)]
	async fn a_late_drain_leaves_the_next_its_own_interval() {
		// Schedule the drains a millisecond before an interval boundary.
		let phase = since_epoch(kio::clock::now()).as_millis() % 1000;
		tokio::time::advance(Duration::from_millis(((1999 - phase) % 1000) as u64)).await;

		let origin = produce_origin();
		let producer = node_producer(&origin);
		let session = producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
				"acme/live",
			)));
		let counters = moq_net::transport::Wire::new();
		let _wire = session.wire(counters.clone());
		let step = async |millis: u64| {
			tokio::time::advance(Duration::from_millis(millis)).await;
			for _ in 0..4 {
				tokio::task::yield_now().await;
			}
		};
		// The first drain announces the broadcast.
		step(0).await;
		let broadcast = origin
			.consume()
			.request(".stats/node/sjc", None)
			.await
			.expect("resolve");
		let mut totals = reader::<TotalsFrame>(&broadcast, crate::TOTALS_TRACK).await;
		let mut sent = |bytes: u64| {
			counters.set_sent_bytes(bytes);
			totals
				.try_last()
				.map(|frame| frame.get("").expect("the default tier").sessions.wire_tx)
		};

		sent(1);
		// Two milliseconds late, past the boundary into the next drain's interval.
		step(1002).await;
		assert_eq!(sent(2), Some(1));
		step(998).await;
		assert_eq!(sent(3), Some(2), "the on-time drain publishes its readout");
	}

	/// Group numbers count intervals at full resolution: drains an interval apart
	/// get consecutive numbers whatever the phase, even for an interval that is not
	/// a whole number of the timestamp's milliseconds.
	#[tokio::test(start_paused = true)]
	async fn drains_an_interval_apart_never_share_a_number() {
		let interval = Duration::from_micros(1500);
		let drain = Drain::new(Task {
			registry: Registry::new(moq_net::stats::Config::new()),
			origin: produce_origin(),
			prefix: moq_net::Path::from_static(".stats"),
			node: None,
			depth: 0,
			linger: DEFAULT_LINGER,
			interval,
			roots: false,
			observer: None,
			hold: None,
		})
		.unwrap();
		let start = kio::clock::now();
		for phase in (0..1500).step_by(100) {
			let at = start.saturating_add(Duration::from_micros(phase));
			assert_eq!(
				drain.stamp(at.saturating_add(interval)).group,
				drain.stamp(at).group + 1,
				"phase {phase}us"
			);
		}
	}

	/// A producer on `origin` publishing as node `sjc` at depth 0.
	fn node_producer(origin: &origin::Producer) -> Producer {
		crate::produce::spawned(Producer::new(
			Config::new(origin.clone()).with_node(Path::from_static("sjc")),
		))
	}

	/// A producer restarted on the same origin ends its old identity and announces
	/// the same path under a new one.
	#[tokio::test(start_paused = true)]
	async fn restarted_producer_announces_a_new_identity() {
		let origin = produce_origin();
		let mut events = origin.consume().with_hidden(true).routes();

		let first = node_producer(&origin);
		drive_tick().await;
		let [(path, true, before)] = &take_identities(&mut events)[..] else {
			panic!("expected one announce");
		};
		assert_eq!(path, ".stats/node/sjc");

		drop(first);
		drive_tick().await;
		assert_eq!(take_identities(&mut events), [(path.clone(), false, before.clone())]);

		let _second = node_producer(&origin);
		drive_tick().await;
		let [(after_path, true, after)] = &take_identities(&mut events)[..] else {
			panic!("expected one announce");
		};
		assert_eq!(after_path, path);
		assert_ne!(after, before, "a restart mints a new identity");
	}

	/// A restart while the old identity is still announced (a route the mesh
	/// has not withdrawn yet) takes the path at once: the newer identity restarts
	/// it, so a reader re-requests the new broadcast instead of stalling on the
	/// old one, while the old subscription stays on the old identity.
	#[tokio::test(start_paused = true)]
	async fn restart_replaces_a_still_announced_identity() {
		let origin = produce_origin();
		let mut events = origin.consume().with_hidden(true).routes();

		let first = node_producer(&origin);
		let _f1 = feed(first.registry(), Tier::default(), "foo/bar", true, 1, 100).await;
		drive_tick().await;
		let [(path, true, before)] = &take_identities(&mut events)[..] else {
			panic!("expected one announce");
		};
		let stats = origin.consume().request(path.as_str(), None).await.expect("resolve");
		let mut old = subscribe(
			&stats,
			&crate::listed_bucket_track(&stats, &moq_net::Path::from_static(""))
				.await
				.expect("listed"),
		)
		.await;
		while try_next_frame(&mut old).is_some() {}

		let second = node_producer(&origin);
		let _f2 = feed(second.registry(), Tier::default(), "foo/bar", true, 1, 30).await;
		drive_tick().await;
		let [(started, true, after)] = &take_identities(&mut events)[..] else {
			panic!("expected the new identity to restart the path");
		};
		assert_eq!(started, path);
		assert_ne!(after, before);
		drop(old);

		let stats = origin.consume().request(path.as_str(), None).await.expect("resolve");
		assert_eq!(read_egress(&stats).await["foo/bar"].bytes, 30);
	}

	/// A publisher first run after every producer clone dropped announces
	/// nothing, so it cannot take the path from a newer producer.
	#[tokio::test(start_paused = true)]
	async fn a_publisher_run_after_its_producer_dropped_announces_nothing() {
		let origin = produce_origin();
		let mut events = origin.consume().with_hidden(true).routes();

		let (stale, publisher) =
			Producer::new(Config::new(origin.clone()).with_node(Path::from_static("sjc"))).unwrap();
		drop(stale);

		let _newer = node_producer(&origin);
		drive_tick().await;
		let [(_, true, _)] = &take_identities(&mut events)[..] else {
			panic!("expected the newer producer's announce");
		};

		publisher.run().await;
		drive_tick().await;
		assert_eq!(take_identities(&mut events), []);
	}

	/// Cancelling a running publisher ends its tracks deliberately, so a reader
	/// sees the track finish rather than drop.
	#[tokio::test(start_paused = true)]
	async fn a_cancelled_publisher_finishes_its_tracks() {
		let origin = produce_origin();
		let (_producer, publisher) =
			Producer::new(Config::new(origin.clone()).with_node(Path::from_static("sjc"))).unwrap();
		let task = tokio::spawn(publisher.run());
		drive_tick().await;
		let (_, broadcast) = announced(&origin).await;
		let mut totals = subscribe(&broadcast, crate::TOTALS_TRACK).await;
		while try_next_frame(&mut totals).is_some() {}

		task.abort();
		assert!(task.await.unwrap_err().is_cancelled());
		while let Some(group) = totals.next_group().await.expect("a finished track, not a dropped one") {
			drop(group);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn frame_emits_expected_counters() {
		let (producer, origin) = test_producer(Some("sjc"));
		// One announced broadcast, one subscription, one 42-byte frame read out.
		let _f = feed(producer.registry(), Tier::default(), "foo/bar", true, 1, 42).await;

		drive_tick().await;

		let (_, broadcast) = announced(&origin).await;
		let frame = read_egress(&broadcast).await;
		let snap = frame.get("foo/bar").expect("foo/bar entry");
		assert_eq!(
			snap.announces_started, 1,
			"egress announce stream bumps announces_started"
		);
		assert_eq!(snap.broadcasts_started, 1, "one session subscribed");
		assert_eq!(snap.subscriptions_started, 1);
		assert_eq!(snap.bytes, 42);
		assert_eq!(snap.frames, 1);
	}

	#[tokio::test(start_paused = true)]
	async fn announced_bytes_surfaces_in_frame() {
		let (producer, origin) = test_producer(Some("sjc"));
		// Announce only: the guard records the broadcast-name length once on open.
		let _f = feed(producer.registry(), Tier::default(), "foo/bar", false, 0, 0).await;

		drive_tick().await;

		let (_, broadcast) = announced(&origin).await;
		let frame = read_egress(&broadcast).await;
		let snap = frame.get("foo/bar").expect("foo/bar entry");
		assert_eq!(snap.announces_started, 1);
		assert_eq!(
			snap.announced_bytes,
			"foo/bar".len() as u64,
			"name length recorded on announce"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn bucket_paths_carry_when_they_were_announced() {
		let (producer, origin) = test_producer(Some("sjc"));
		let before = unix_millis(kio::clock::wall());
		let _f = feed(producer.registry(), Tier::default(), "foo/bar", false, 0, 0).await;
		let after = unix_millis(kio::clock::wall());

		let (_, broadcast) = announced(&origin).await;
		let mut first = None;
		for _ in 0..3 {
			drive_tick().await;
			let mut frame = read_bucket(&broadcast, "").await;
			let usage = frame.tiers.remove("").unwrap_or_default().paths.remove("foo/bar");
			let announced = usage.expect("foo/bar entry").announced;
			let at = announced.publisher.expect("the egress announce is held");
			assert!((before..=after).contains(&at), "{at} outside {before}..={after}");
			assert_eq!(*first.get_or_insert(at), at, "the start holds across drains");
			assert_eq!(announced.subscriber, None, "the local source is untagged");
		}
	}

	#[tokio::test(start_paused = true)]
	async fn announced_decouples_from_broadcasts() {
		// An announce with no subscription should bump announces_started but NOT broadcasts_started
		// (which only counts sessions with an active sub).
		let (producer, origin) = test_producer(Some("sjc"));
		let _f = feed(producer.registry(), Tier::default(), "foo/bar", false, 0, 0).await;

		drive_tick().await;

		let (_, broadcast) = announced(&origin).await;
		let frame = read_egress(&broadcast).await;
		let snap = frame.get("foo/bar").expect("foo/bar entry");
		assert_eq!(snap.announces_started, 1);
		assert_eq!(snap.broadcasts_started, 0, "no subscription, no broadcasts sentinel");
		assert_eq!(snap.subscriptions_started, 0);
	}

	#[tokio::test(start_paused = true)]
	async fn short_lived_sub_is_surfaced_alongside_activity_windows() {
		// A subscription that opens AND closes within a single drain window
		// must still surface as a complete broadcasts start/end cycle. The
		// cumulative counters retain broadcasts_started=1/broadcasts_ended=1, and the
		// entry surfaces because it moved, even though it's net-idle by drain time.
		let origin = produce_origin();
		let registry = moq_net::stats::Config::new().with_activity_windows([Tier::default()], 1);
		let producer = spawned(Producer::new(Config::new(origin.clone()).with_registry(registry)));
		let activity = producer.registry().activity_windows().unwrap();
		{
			// Subscribe, read one 123-byte frame, then drop everything within the
			// first interval so the open and close both land before the drain.
			let _f = feed(producer.registry(), Tier::default(), "foo/bar", true, 1, 123).await;
			assert_eq!(activity.snapshot().unwrap().windows[0].end, None);
		}

		// A read between close and the publisher tick must leave the final traffic row intact.
		let closed = activity.snapshot().unwrap();
		assert_eq!(closed.windows[0].end, Some(Instant::now()));
		drive_tick().await;
		assert_eq!(activity.snapshot().unwrap().windows[0].end, closed.windows[0].end);

		let (_, broadcast) = announced(&origin).await;
		let frame = read_egress(&broadcast).await;
		let snap = frame.get("foo/bar").expect("foo/bar entry");
		// One session opened then closed a subscription within the drain.
		assert_eq!(snap.subscriptions_started, 1);
		assert_eq!(snap.subscriptions_ended, 1);
		assert_eq!(snap.broadcasts_started, 1, "one session subscribed");
		assert_eq!(snap.broadcasts_ended, 1);
		assert_eq!(snap.bytes, 123);
		assert_eq!(snap.frames, 1);
	}

	#[tokio::test(start_paused = true)]
	async fn a_path_stays_in_the_frame_while_its_counters_live() {
		// The publisher holds `foo/bar` throughout while viewers come and go, so
		// the registry keeps its egress counters between them. A reader diffing
		// frames must see the path the whole time: if it vanished, its return
		// (carrying the first viewer's bytes) would look like a fresh entry.
		let (producer, origin) = test_producer(Some("sjc"));
		let registry = producer.registry();
		let data = produce_origin();
		let source = data
			.clone()
			.with_stats(registry.tier(Tier::default()).session(moq_net::stats::SessionInfo::new(
				moq_net::Path::from_static("publisher"),
			)))
			.route("foo/bar", moq_net::origin::RouteOptions::default())
			.expect("publish");
		let mut video = source.broadcast().create_track("video", timed()).expect("create_track");
		let egress = data.consume().with_stats(
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer"))),
		);

		async fn view(egress: &origin::Consumer, video: &mut track::Producer, size: usize) {
			let broadcast = egress.request("foo/bar", None).await.expect("resolve");
			let mut sub = broadcast
				.track("video")
				.expect("track")
				.subscribe(None)
				.await
				.expect("subscribe");
			let group = video
				.append_group(moq_net::frame::Frame::new(
					Timestamp::from_millis(video.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
					vec![0u8; size],
				))
				.expect("group");
			group.finish().expect("close");
			let mut group = sub.recv_group().await.expect("recv").expect("group");
			while group.read_frame().await.expect("read").is_some() {}
		}

		view(&egress, &mut video, 1000).await;
		let (_, stats) = announced(&origin).await;
		for _ in 0..3 {
			drive_tick().await;
			let frame = read_egress(&stats).await;
			let snap = frame.get("foo/bar").expect("kept while its counters live");
			assert_eq!(snap.bytes, 1000);
			assert!(snap.is_idle(), "the viewer left");
		}

		view(&egress, &mut video, 500).await;
		drive_tick().await;
		let frame = read_egress(&stats).await;
		assert_eq!(frame["foo/bar"].bytes, 1500, "resumed, not restarted");

		// Once nothing holds the path the registry drops it, and so does the frame.
		drop((video, source));
		drive_tick().await;
		drive_tick().await;
		let frame = read_egress(&stats).await;
		assert!(
			!frame.contains_key("foo/bar"),
			"dropped with its counters, got {frame:?}"
		);

		// The totals keep its tail, so a reader that missed every frame while
		// the path lived still reads all of its traffic.
		let totals = default_totals(&stats).await;
		assert_eq!(totals.publisher.bytes, 1500);
		assert_eq!(totals.publisher.subscriptions_started, 2);
		assert_eq!(totals.publisher.active_subscriptions(), 0);
		assert_eq!(totals.subscriber.bytes, 1500, "the publisher's ingress");
		assert_eq!(
			totals.subscriber.announces_started, totals.subscriber.announces_ended,
			"the publisher left"
		);
		assert_eq!(totals.sessions.sessions_started, 2);
		assert_eq!(totals.sessions.active(), 1, "the publisher's session left with it");
	}

	/// A producer publishing each first path segment as a bucket track of
	/// `.stats/node/sjc`.
	fn bucketed_producer(linger: Duration) -> (Producer, origin::Producer) {
		let origin = produce_origin();
		let producer = crate::produce::spawned(Producer::new(
			Config::new(origin.clone())
				.with_node(Path::from_static("sjc"))
				.with_depth(1)
				.with_linger(linger),
		));
		(producer, origin)
	}

	/// Each root's view carries only the traffic under the root, named relative to
	/// it, and the sessions scoped to it or beneath it, merging one label's rows.
	#[tokio::test(start_paused = true)]
	async fn each_root_sees_only_its_own_subtree() {
		let origin = produce_origin();
		let producer = crate::produce::spawned(Producer::new(
			Config::new(origin.clone()).with_roots(true).with_linger(Duration::ZERO),
		));
		let registry = producer.registry();
		let session = |root: &'static str, label: &'static str| {
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(Path::from_static(label)).with_root(Path::from_static(root)))
		};
		let _a = session("a", "x");
		let _ab = session("a/b", "x");
		let c = session("c", "y");
		let _top = session("", "z");
		drive_tick().await;

		let view = |root: &str| {
			let prefix = crate::root_prefix(&Path::from_static(".stats"), &Path::new(root).unwrap()).unwrap();
			format!("{prefix}/node")
		};
		assert_eq!(view("a/b"), ".stats/root/a\\/b/node", "a root is one segment");
		let follow = async |path: String| {
			let broadcast = origin.consume().request(path.as_str(), None).await.expect("announced");
			let mut bucket = crate::Consumer::new(broadcast).bucket(Path::empty()).unwrap();
			bucket.next().await.unwrap().expect("a first frame");
			bucket
		};
		let mut a = follow(view("a")).await;
		let mut ab = follow(view("a/b")).await;
		let mut c_view = follow(view("c")).await;
		// The empty root's view is the node's own broadcast, which sees everything.
		let mut top = follow(".stats/node".to_string()).await;
		for (path, bytes) in [("a/live", 1), ("a/b/cam", 2), ("c/live", 4), ("d/live", 8)] {
			moq_net::fuzz::bump_publisher_bytes(registry, Path::from_static(path), &Tier::default(), bytes);
		}
		drive_tick().await;

		let read = async |bucket: &mut crate::consume::BucketConsumer| {
			let mut frame = bucket.next().await.unwrap().expect("a frame");
			frame.tiers.remove("").unwrap_or_default()
		};

		let a = read(&mut a).await;
		let paths: BTreeMap<_, _> = a
			.paths
			.iter()
			.map(|(path, usage)| (path.as_str(), usage.publisher.bytes))
			.collect();
		assert_eq!(
			paths,
			BTreeMap::from([("live", 1), ("b/cam", 2)]),
			"relative, nested root included"
		);
		assert_eq!(a.publisher.bytes, 3);
		assert_eq!(a.labels.len(), 1, "one label across two roots");
		assert_eq!(a.labels["x"].sessions_started, 2);

		let ab = read(&mut ab).await;
		let paths: Vec<_> = ab.paths.keys().map(String::as_str).collect();
		assert_eq!(paths, ["cam"]);
		assert_eq!(ab.labels["x"].sessions_started, 1, "a parent's session stays out");

		let c_view = read(&mut c_view).await;
		assert_eq!(c_view.publisher.bytes, 4);
		assert_eq!(c_view.labels.keys().collect::<Vec<_>>(), ["y"]);

		let top = read(&mut top).await;
		assert_eq!(top.publisher.bytes, 15);
		assert_eq!(
			top.labels["x"].sessions_started, 2,
			"the node merges one label across roots"
		);

		// A root whose last session leaves ends its broadcast once it lingers.
		let mut routes = origin.consume().with_hidden(true).routes();
		let live = |routes: &mut origin::Routes| {
			let mut live = None;
			while let Some(Some((update, active))) = futures::FutureExt::now_or_never(next_update(routes)) {
				if update.prefix.as_str() == view("c") {
					live = Some(active);
				}
			}
			live
		};
		assert_eq!(live(&mut routes), Some(true));
		drop(c);
		drive_tick().await;
		drive_tick().await;
		let ended = live(&mut routes) == Some(false);
		assert!(ended, "root c's view ended");
	}

	/// A label's sessions in two roots are two rows; one ending keeps its counts on
	/// the label while the other stays, so a reader never sees the label go back.
	#[tokio::test(start_paused = true)]
	async fn a_label_keeps_an_ended_roots_counts() {
		let origin = produce_origin();
		let producer = crate::produce::spawned(Producer::new(Config::new(origin.clone())));
		let session = |root: &'static str| {
			producer
				.registry()
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(Path::from_static("x")).with_root(Path::from_static(root)))
		};
		let a = session("a");
		let _b = session("b");
		drive_tick().await;
		let broadcast = origin.consume().request(".stats/node", None).await.expect("node");
		let label = |frame: crate::BucketFrame| frame.tiers[""].labels["x"];
		let started = label(read_bucket(&broadcast, "").await);
		assert_eq!((started.sessions_started, started.sessions_ended), (2, 0));

		drop(a);
		for _ in 0..3 {
			drive_tick().await;
			let x = label(read_bucket(&broadcast, "").await);
			assert_eq!(
				(x.sessions_started, x.sessions_ended),
				(2, 1),
				"root a's row ended, not reset"
			);
		}
	}

	/// The announce events buffered so far in delivery order, as
	/// `(path, active, identity)`.
	fn take_identities(events: &mut origin::Routes) -> Vec<(String, bool, Identity)> {
		use futures::FutureExt;
		let mut out = Vec::new();
		while let Some(Some((update, active))) = next_update(events).now_or_never() {
			let identity = update.route.identity().clone();
			out.push((update.prefix.as_str().to_string(), active, identity));
		}
		out
	}

	#[tokio::test(start_paused = true)]
	async fn session_track_surfaces_by_root() {
		let (producer, origin) = test_producer(Some("sjc"));
		let _a = producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		let _b = producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		let _c = producer
			.registry()
			.tier(Tier::new(moq_net::Path::from_static("region/sjc")))
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("peer")));

		drive_tick().await;

		let (_, broadcast) = announced(&origin).await;
		let frame = read_bucket(&broadcast, "").await;
		let labels = &frame.tiers[""].labels;
		let snap = labels.get("acme").expect("label entry");
		assert_eq!(snap.sessions_started, 2);
		assert_eq!(snap.sessions_ended, 0);
		assert!(
			!labels.contains_key("peer"),
			"regional session must not appear on the default tier"
		);

		let snap = frame.tiers["region/sjc"].labels.get("peer").expect("regional entry");
		assert_eq!(snap.sessions_started, 1);
	}

	/// A label held only by requests has no live session, but it stays in every
	/// frame until its last request ends: dropping out would read as a reset, and
	/// the next admission would then count the earlier ones twice.
	#[tokio::test(start_paused = true)]
	async fn request_root_stays_in_the_frame_while_held() {
		let (producer, origin) = test_producer(Some("sjc"));
		let first = producer
			.registry()
			.tier(Tier::default())
			.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		drive_tick().await;
		let (_, broadcast) = announced(&origin).await;
		let handle = broadcast
			.track(
				&crate::listed_bucket_track(&broadcast, &moq_net::Path::from_static(""))
					.await
					.expect("listed"),
			)
			.expect("track");
		let mut track = moq_json::snapshot::Consumer::<crate::BucketFrame>::new(handle.clone(), Default::default());
		handle.info().await.expect("subscribe");
		let drain = |track: &mut moq_json::snapshot::Consumer<crate::BucketFrame>| {
			use futures::FutureExt;
			let mut frames = Vec::new();
			while let Some(frame) = track.next().now_or_never() {
				let frame = frame.expect("read").expect("frame").value;
				let labels = frame.tiers.get("").map(|bucket| &bucket.labels);
				frames.push(
					labels
						.and_then(|labels| labels.get("acme"))
						.map(|presence| presence.requests),
				);
			}
			frames
		};
		assert_eq!(drain(&mut track).last(), Some(&Some(1)));

		drive_tick().await;
		drive_tick().await;
		assert!(!drain(&mut track).contains(&None), "an idle request stays");

		let second = producer
			.registry()
			.tier(Tier::default())
			.request(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		drive_tick().await;
		assert_eq!(drain(&mut track), [Some(2)]);

		drop(first);
		drop(second);
		drive_tick().await;
		drive_tick().await;
		assert_eq!(drain(&mut track), [None], "gone once the last request ends");
	}

	#[tokio::test(start_paused = true)]
	async fn totals_split_sessions_by_tier() {
		let (producer, origin) = test_producer(Some("sjc"));
		let _a = producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		let b = producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("beta")));
		let _c = producer
			.registry()
			.tier(Tier::new(moq_net::Path::from_static("region/sjc")))
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("peer")));

		drive_tick().await;
		let (_, broadcast) = announced(&origin).await;
		let totals = read_totals(&broadcast).await;
		assert_eq!(totals[""].sessions.sessions_started, 2, "both default-tier labels");
		assert_eq!(totals["region/sjc"].sessions.sessions_started, 1);
		assert_eq!(totals["region/sjc"].publisher, Traffic::default());

		// A label whose last session leaves is pruned from the registry, but the
		// totals keep it.
		drop(b);
		drive_tick().await;
		drive_tick().await;
		let totals = read_totals(&broadcast).await;
		assert_eq!(totals[""].sessions.sessions_started, 2);
		assert_eq!(totals[""].sessions.active(), 1);
	}

	/// Subscribe to `label`'s presence track on `broadcast`, driving a tick so
	/// the producer adopts the request.
	async fn hold_presence(broadcast: &moq_net::broadcast::Consumer, label: &str) -> Reader<PresenceFrame> {
		let reader = Reader::new(
			broadcast
				.track(&presence_track(moq_net::Path::new(label).unwrap()))
				.expect("track"),
		);
		drive_tick().await;
		reader
	}

	/// Compare the actual JSON record bytes with the same flood sent individually.
	#[tokio::test(start_paused = true)]
	async fn outcome_flood_matches_counters() {
		use futures::FutureExt;
		use moq_net::stats::{Endpoint, Outcome, Refusal, RefusalKind};
		let (producer, origin) = test_producer(None);
		drive_tick().await;
		let (_, broadcast) = announced(&origin).await;
		let label = Path::from_static("acme");
		let mut reader = crate::Consumer::new(broadcast).outcomes(&label).unwrap();
		drive_tick().await;
		let handle = producer.registry().tier(Tier::default());
		let endpoint = Endpoint::new("/live", "quic");
		let refused = Refusal::new(&label, RefusalKind::Forbidden).with_endpoint(endpoint.clone());
		handle.refuse(Refusal::new(Path::empty(), RefusalKind::Expired));
		for _ in 0..10_000 {
			handle.refuse(refused.clone());
		}
		let mut codec = moq_json::stream::Encoder::new(Default::default());
		let mut bytes = 0;
		let mut unbounded = 0;
		for _ in 0..32 {
			let event = reader.next().await.unwrap().unwrap();
			assert!(
				matches!(&event, Outcome::Refused { reason: RefusalKind::Forbidden, endpoint: Some(got), .. } if got == &endpoint)
			);
			let size = codec.encode(&event).unwrap().len();
			bytes += size;
			unbounded = size * 10_000;
		}
		assert!(reader.next().now_or_never().is_none());
		drive_tick().await;
		let summary = reader.next().await.unwrap().unwrap();
		bytes += codec.encode(&summary).unwrap().len();
		let Outcome::Summary { refused: counts, .. } = summary else {
			panic!("expected overflow")
		};
		let total = producer.registry().snapshot().sessions()[0]
			.1
			.sessions_refused
			.forbidden;
		assert_eq!(total, 10_000);
		assert_eq!(counts.forbidden + 32, total);
		assert_eq!(counts.expired, 0);
		eprintln!("10,000 refusals: {bytes} bytes bounded, {} bytes unbounded", unbounded);
		assert!(bytes < unbounded);
		handle.refuse(refused);
		assert!(matches!(reader.next().await.unwrap(), Some(Outcome::Refused { .. })));
		assert!(reader.next().now_or_never().is_none());
		drop(producer);
		assert_eq!(reader.next().await.unwrap(), None);
	}

	/// Released readers fail on a record reason they do not know, so a record spells `limit` as
	/// `refused` until 0.23, while every counter names it.
	#[tokio::test(start_paused = true)]
	async fn limit_refusals_keep_released_record_readers_working() {
		use moq_net::stats::{Outcome, Refusal, RefusalKind};
		let (producer, origin) = test_producer(None);
		drive_tick().await;
		let (_, broadcast) = announced(&origin).await;
		let label = Path::from_static("acme");
		let consumer = crate::Consumer::new(broadcast.clone());
		let mut reader = consumer.outcomes(&label).unwrap();
		let mut totals = consumer.totals().unwrap();
		let mut presence = hold_presence(&broadcast, "acme").await;
		let mut local = producer.registry().outcomes(&label).unwrap();
		let handle = producer.registry().tier(Tier::default());
		for _ in 0..40 {
			handle.refuse(Refusal::new(&label, RefusalKind::Limit));
		}
		assert!(matches!(
			local.next().await,
			Outcome::Refused {
				reason: RefusalKind::Limit,
				..
			}
		));
		for _ in 0..32 {
			let event = reader.next().await.unwrap().unwrap();
			assert!(
				matches!(
					event,
					Outcome::Refused {
						reason: RefusalKind::Refused,
						..
					}
				),
				"{event:?}"
			);
		}
		drive_tick().await;
		let Some(Outcome::Summary { refused, .. }) = reader.next().await.unwrap() else {
			panic!("expected overflow")
		};
		assert_eq!((refused.limit, refused.refused), (8, 0));

		let mut last = None;
		while let Some(frame) = try_presence(&mut presence) {
			last = Some(frame);
		}
		let counts = last.expect("a presence frame")[""].sessions_refused;
		assert_eq!((counts.limit, counts.refused), (40, 0));
		loop {
			let frame = totals.next().await.unwrap().expect("a totals frame");
			let Some(total) = frame.get("") else { continue };
			let counts = total.sessions.sessions_refused;
			assert_eq!(counts.refused, 0);
			if counts.limit == 40 {
				break;
			}
		}
	}

	/// A held presence track is cumulative from when it was first held: it
	/// starts at the label's current counters, keeps a session that ended and
	/// was pruned, and continues across the label's return.
	#[tokio::test(start_paused = true)]
	async fn presence_track_is_cumulative_while_held() {
		let (producer, origin) = test_producer(Some("sjc"));
		let registry = producer.registry();
		let first =
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/live",
				)));
		let _other =
			registry
				.tier(Tier::new(moq_net::Path::from_static("rtmp")))
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/live",
				)));
		let _unrelated = registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("beta")));
		drive_tick().await;
		let (_, broadcast) = announced(&origin).await;

		let mut track = hold_presence(&broadcast, "acme/live").await;
		let frame = try_presence(&mut track).expect("answered at once");
		assert_eq!(frame[""].active(), 1);
		assert_eq!(frame["rtmp"].active(), 1, "every tier the label records on");
		assert_eq!(frame.len(), 2, "only this label");

		// The label's default-tier session leaves and its counters are pruned.
		drop(first);
		for _ in 0..3 {
			drive_tick().await;
		}
		let mut last = None;
		while let Some(frame) = try_presence(&mut track) {
			last = Some(frame);
		}
		let frame = last.expect("the closing readout");
		assert_eq!(frame[""].sessions_started, 1, "kept after the prune");
		assert_eq!(frame[""].active(), 0);

		// A new session under the label continues the count.
		let _again =
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/live",
				)));
		drive_tick().await;
		let mut last = None;
		while let Some(frame) = try_presence(&mut track) {
			last = Some(frame);
		}
		let frame = last.expect("the return");
		assert_eq!(frame[""].sessions_started, 2);
		assert_eq!(frame[""].active(), 1);
	}

	/// A label with no sessions is held open at zero, and reclaimed once its
	/// last consumer leaves.
	#[tokio::test(start_paused = true)]
	async fn presence_track_for_an_idle_root_is_held_then_reclaimed() {
		let registry = Registry::new(moq_net::stats::Config::new());
		let origin = produce_origin();
		let mut drain = Drain::new(Task {
			registry: registry.clone(),
			origin: origin.clone(),
			prefix: Path::from_static(".stats"),
			node: None,
			depth: 0,
			linger: DEFAULT_LINGER,
			interval: Duration::from_secs(1),
			roots: false,
			observer: None,
			hold: None,
		})
		.expect("drain");
		let mut tick = || {
			drain.collect();
			drain.publish(kio::clock::now());
			drain.node.presence.len()
		};
		let broadcast = origin.consume().request(".stats/node", None).await.expect("resolve");

		// Let the request reach the stats broadcast's queue before the drain.
		let handle = broadcast
			.track(&presence_track(moq_net::Path::from_static("")))
			.expect("track");
		let mut track = Reader::new(handle.clone());
		for _ in 0..8 {
			tokio::task::yield_now().await;
		}
		assert_eq!(tick(), 1, "held");
		handle.info().await.expect("held");
		assert_eq!(try_presence(&mut track), Some(PresenceFrame::new()), "held at zero");

		// The label records while held: the same subscription carries it.
		let _session = registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("")));
		tokio::time::advance(Duration::from_secs(1)).await;
		tick();
		assert_eq!(try_presence(&mut track).expect("recorded")[""].active(), 1);

		// The consumer leaves: once the origin releases its copy (the track
		// linger), the next drain reclaims the hold.
		drop(track);
		for _ in 0..4 {
			tokio::task::yield_now().await;
		}
		tokio::time::advance(Duration::from_secs(31)).await;
		for _ in 0..4 {
			tokio::task::yield_now().await;
		}
		assert_eq!(tick(), 0, "reclaimed");

		// A hold of the name adopted in the drain that released it, as when a reader joins just
		// as the drain drops the track, shares that drain's timestamp: it opens no group there,
		// rather than reuse the released hold's identity.
		let label = moq_net::Path::from_static("");
		let last = drain.node.retired[&presence_track(label.clone())];
		let mut stamp = drain.stamp(kio::clock::now());
		stamp.timestamp = Timestamp::from_millis(last).unwrap();
		drain.node.adopt_presence(&drain.report, label.clone(), None, stamp);
		let held = &drain.node.presence[&label].output.snapshot;
		assert_eq!((held.largest, held.opened), (Some(last), None), "no group yet");

		// The next drain opens its group, and drops rather than skips the keys below it, where a
		// relay may still serve the released hold's groups.
		let history = track::Subscription::default()
			.with_ranges([track::Range::from(track::Start::Time(0)).with_order(track::Order::Ascending)]);
		let mut reader = broadcast
			.track(&presence_track(label.clone()))
			.expect("track")
			.subscribe(history)
			.await
			.expect("subscribe")
			.ordered();
		tokio::time::advance(Duration::from_secs(1)).await;
		drain.collect();
		drain.publish(kio::clock::now());
		let first = drain.node.presence[&label].output.snapshot.largest.expect("a group");
		assert!(first > last);
		let mut items = Vec::new();
		for _ in 0..2 {
			let item = kio::clock::timeout(Duration::from_secs(10), reader.next_item()).await;
			items.push(match item.expect("an item").unwrap().unwrap() {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, .. } => format!("gap {}..{} {error}", range.start, range.end),
				_ => "another item".to_string(),
			});
		}
		assert_eq!(items, [format!("gap 0..{first} not found"), format!("group {first}")]);
	}

	/// Every label is held, whichever bucket it falls in.
	#[tokio::test(start_paused = true)]
	async fn presence_requests_hold_any_label() {
		let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
		let _f = feed(producer.registry(), Tier::default(), "acme/live", true, 1, 42).await;
		drive_tick().await;
		let (_, acme) = announced(&origin).await;

		let pending: Vec<_> = ["beta", "acme/0", "acme/1"]
			.into_iter()
			.map(|label| {
				acme.track(&presence_track(moq_net::Path::new(label).unwrap()))
					.expect("track")
					.subscribe(None)
			})
			.collect();
		drive_tick().await;
		let mut held = Vec::new();
		for subscribing in pending {
			held.push(subscribing.await.expect("held"));
		}
	}

	/// Subscribe to `path`'s prefix track on `broadcast`, driving a tick so the
	/// producer adopts the request.
	async fn hold_prefix(broadcast: &moq_net::broadcast::Consumer, path: &str) -> Reader<PrefixFrame> {
		let reader = Reader::new(
			broadcast
				.track(&prefix_track(moq_net::Path::new(path).unwrap()))
				.expect("track"),
		);
		drive_tick().await;
		reader
	}

	/// The latest buffered prefix frame, `None` when nothing is buffered.
	fn last_prefix(track: &mut Reader<PrefixFrame>) -> Option<PrefixFrame> {
		track.try_last()
	}

	#[test]
	fn ancestors_walk_from_the_root() {
		let walk = |path| ancestors(path).collect::<Vec<_>>();
		assert_eq!(walk(""), [("", None)]);
		assert_eq!(walk("a"), [("", Some("a")), ("a", None)]);
		assert_eq!(
			walk("a/bc/d"),
			[
				("", Some("a")),
				("a", Some("bc")),
				("a/bc", Some("d")),
				("a/bc/d", None)
			]
		);
		// An escaped `/` is content of its segment, never a level of its own.
		assert_eq!(
			walk(r"a\/b/c\\"),
			[("", Some(r"a\/b")), (r"a\/b", Some(r"c\\")), (r"a\/b/c\\", None)]
		);
	}

	/// A held prefix carries its rollup, the broadcast at exactly the prefix,
	/// and one level of children, each summing everything beneath it.
	#[tokio::test(start_paused = true)]
	async fn prefix_track_rolls_up_self_and_children() {
		let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
		let registry = producer.registry();
		let _own = feed(registry, Tier::default(), "acme", true, 1, 1).await;
		let _live = feed(registry, Tier::default(), "acme/live", true, 1, 10).await;
		let _cam = feed(registry, Tier::default(), "acme/live/cam", true, 1, 100).await;
		let _rtmp = feed(
			registry,
			Tier::new(moq_net::Path::from_static("rtmp")),
			"acme/vod",
			true,
			1,
			1000,
		)
		.await;
		let _other = feed(registry, Tier::default(), "beta/live", true, 1, 5).await;
		drive_tick().await;
		let (_, acme) = announced(&origin).await;

		let mut track = hold_prefix(&acme, "acme").await;
		let frame = last_prefix(&mut track).expect("answered at once");
		let default = &frame[""];
		assert_eq!(default.publisher.bytes, 111);
		assert_eq!(default.own.publisher.bytes, 1);
		assert_eq!(default.children.len(), 1);
		assert_eq!(
			default.children["live"].publisher.bytes, 110,
			"a child rolls up its subtree"
		);
		assert_eq!(frame["rtmp"].publisher.bytes, 1000, "every tier the prefix records on");
		assert_eq!(frame["rtmp"].children["vod"].publisher.bytes, 1000);
		assert_eq!(frame.len(), 2);

		let mut track = hold_prefix(&acme, "acme/live/cam").await;
		let frame = last_prefix(&mut track).expect("answered at once");
		assert_eq!(frame[""].own.publisher.bytes, 100);
		assert!(frame[""].children.is_empty());

		// Any bucket's prefix is held, but one deeper than any path is refused.
		let mut track = hold_prefix(&acme, "beta").await;
		let frame = last_prefix(&mut track).expect("answered at once");
		assert_eq!(frame[""].publisher.bytes, 5);
		let deep = ["acme"; Path::MAX_PARTS + 1].join("/");
		let subscribing = acme
			// No `Path` holds it, so the name is spelled as `prefix_track` would.
			.track(&format!("{deep}/{}", prefix_track(Path::empty())))
			.expect("track")
			.subscribe(None);
		drive_tick().await;
		assert!(matches!(
			subscribing.await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
		));
	}

	/// Counters follow presence: a prefix held while 300 subscriptions are
	/// live counts all 300 as active, and every one leaving reads as ended.
	/// The child leaves the map after its closing readout; its tail stays in
	/// the rollup.
	#[tokio::test(start_paused = true)]
	async fn prefix_held_mid_stream_counts_active_exactly() {
		let (producer, origin) = test_producer(Some("sjc"));
		let registry = producer.registry();
		let data = produce_origin();
		let source = data
			.clone()
			.with_stats(registry.tier(Tier::default()).session(moq_net::stats::SessionInfo::new(
				moq_net::Path::from_static("publisher"),
			)))
			.route("acme/live", moq_net::origin::RouteOptions::default())
			.expect("publish");
		let video = source.broadcast().create_track("video", timed()).expect("create_track");
		let egress = data.consume().with_stats(
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer"))),
		);
		let broadcast = egress.request("acme/live", None).await.expect("resolve");
		let mut subs = Vec::new();
		for _ in 0..300 {
			let track = broadcast.track("video").expect("track");
			subs.push(track.subscribe(None).await.expect("subscribe"));
		}
		{
			let group = video
				.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; 10]))
				.expect("group");
			group.finish().expect("close");
		}
		drive_tick().await;
		let (_, stats) = announced(&origin).await;

		let mut track = hold_prefix(&stats, "acme").await;
		let frame = last_prefix(&mut track).expect("answered at once");
		assert_eq!(frame[""].publisher.active_subscriptions(), 300);
		assert_eq!(frame[""].children["live"].publisher.active_subscriptions(), 300);

		drop(subs);
		drive_tick().await;
		let frame = last_prefix(&mut track).expect("the leave");
		assert_eq!(frame[""].publisher.subscriptions_started, 300);
		assert_eq!(frame[""].publisher.active_subscriptions(), 0);

		// The broadcast ends: once its counters are dropped the child leaves the
		// map, and the rollup keeps everything.
		let before = frame[""].publisher;
		drop((video, source, broadcast));
		for _ in 0..3 {
			drive_tick().await;
		}
		let frame = last_prefix(&mut track).expect("the child leaves");
		assert!(frame[""].children.is_empty(), "{frame:?}");
		assert_eq!(frame[""].publisher.subscriptions_started, before.subscriptions_started);
		assert_eq!(frame[""].publisher.bytes, before.bytes);
		assert_eq!(frame[""].publisher.active_subscriptions(), 0);
	}

	/// A nested broadcast ending leaves the parent's own counters flat, while
	/// its rollup keeps the nested broadcast's tail.
	#[tokio::test(start_paused = true)]
	async fn nested_broadcast_ending_keeps_the_parent_self_flat() {
		let (producer, origin) = test_producer(Some("sjc"));
		let registry = producer.registry();
		let _parent = feed(registry, Tier::default(), "acme/live", true, 1, 10).await;
		let nested = feed(registry, Tier::default(), "acme/live/cam", true, 1, 100).await;
		drive_tick().await;
		let (_, stats) = announced(&origin).await;

		let mut track = hold_prefix(&stats, "acme/live").await;
		let frame = last_prefix(&mut track).expect("answered at once");
		let own = frame[""].own;
		assert_eq!(own.publisher.bytes, 10);
		assert_eq!(frame[""].publisher.bytes, 110);

		drop(nested);
		for _ in 0..3 {
			drive_tick().await;
		}
		let frame = last_prefix(&mut track).expect("the nested broadcast ended");
		assert!(frame[""].children.is_empty(), "{frame:?}");
		assert_eq!(frame[""].own, own, "the parent's own counters stay flat");
		assert_eq!(frame[""].publisher.bytes, 110, "the rollup keeps the nested tail");
		assert_eq!(frame[""].publisher.active_subscriptions(), 1, "the parent's viewer");
	}

	/// A prefix with no members is held open at zero, carries its first
	/// member on the same subscription, and is reclaimed once its last
	/// consumer leaves.
	#[tokio::test(start_paused = true)]
	async fn prefix_track_for_an_idle_prefix_is_held_then_reclaimed() {
		let registry = Registry::new(moq_net::stats::Config::new());
		let origin = produce_origin();
		let mut drain = Drain::new(Task {
			registry: registry.clone(),
			origin: origin.clone(),
			prefix: Path::from_static(".stats"),
			node: None,
			depth: 0,
			linger: DEFAULT_LINGER,
			interval: Duration::from_secs(1),
			roots: false,
			observer: None,
			hold: None,
		})
		.expect("drain");
		let mut tick = || {
			drain.collect();
			drain.publish(kio::clock::now());
			drain.node.prefixes.len()
		};
		let broadcast = origin.consume().request(".stats/node", None).await.expect("resolve");

		let handle = broadcast
			.track(&prefix_track(moq_net::Path::from_static("acme")))
			.expect("track");
		let mut track = Reader::new(handle.clone());
		for _ in 0..8 {
			tokio::task::yield_now().await;
		}
		assert_eq!(tick(), 1, "held");
		handle.info().await.expect("held");
		assert_eq!(last_prefix(&mut track), Some(PrefixFrame::new()), "held at zero");

		let _feed = feed(&registry, Tier::default(), "acme/live", true, 1, 7).await;
		tokio::time::advance(Duration::from_secs(1)).await;
		tick();
		let frame = last_prefix(&mut track).expect("recorded");
		assert_eq!(frame[""].children["live"].publisher.bytes, 7);

		drop(track);
		for _ in 0..4 {
			tokio::task::yield_now().await;
		}
		tokio::time::advance(Duration::from_secs(31)).await;
		for _ in 0..4 {
			tokio::task::yield_now().await;
		}
		assert_eq!(tick(), 0, "reclaimed");
	}

	#[tokio::test(start_paused = true)]
	async fn unused_slots_dont_surface() {
		// A broadcast that only sees default-tier egress carries zero ingress,
		// and a tier with no traffic is absent from the bucket frame.
		let (producer, origin) = test_producer(Some("sjc"));
		// Only the egress (publisher) side is tagged, so `foo/bar` gets publisher
		// traffic and no subscriber traffic.
		let _f = feed(producer.registry(), Tier::default(), "foo/bar", true, 1, 8).await;

		drive_tick().await;
		drive_tick().await;

		let (_, broadcast) = announced(&origin).await;
		let frame = read_bucket(&broadcast, "").await;
		let usage = frame.tiers[""].paths.get("foo/bar").expect("the active foo/bar entry");
		assert_eq!(usage.publisher.bytes, 8);
		assert_eq!(usage.subscriber, Traffic::default(), "no ingress moved");
		assert!(!frame.tiers.contains_key("region/sjc"), "an idle tier never surfaces");
		let totals = broadcast.track("totals.json").unwrap().info().await.unwrap();
		assert_eq!(
			totals.compression,
			moq_net::track::Compression::Deflate,
			"the totals are compressed"
		);
	}

	#[test]
	fn advertised_path_with_and_without_node() {
		let prefix = Path::from_static(".stats");
		assert_eq!(
			advertised_path(&prefix, Some(&Path::from_static("sjc")))
				.unwrap()
				.as_str(),
			".stats/node/sjc"
		);
		assert_eq!(
			advertised_path(&prefix, Some(&Path::from_static("sjc/1")))
				.unwrap()
				.as_str(),
			".stats/node/sjc/1"
		);
		assert_eq!(advertised_path(&prefix, None).unwrap().as_str(), ".stats/node");
		assert_eq!(
			advertised_path(&Path::from_static("metrics"), Some(&Path::from_static("lon")))
				.unwrap()
				.as_str(),
			"metrics/node/lon"
		);
	}

	#[test]
	fn bucket_key_uses_leading_segments() {
		let key = |path, depth| bucket_key(&Path::from_static(path), depth);
		assert_eq!(key("acme/room/cam", 0), Path::empty());
		assert_eq!(key("acme/room/cam", 1), Path::from_static("acme"));
		assert_eq!(key("acme/room/cam", 2), Path::from_static("acme/room"));
		assert_eq!(key("acme/room", 3), Path::from_static("acme/room"));
	}

	/// A name no tier could produce is still rejected.
	#[tokio::test(start_paused = true)]
	async fn malformed_track_name_rejected() {
		let (producer, origin) = test_producer(Some("sjc"));
		let _f = feed(producer.registry(), Tier::default(), "foo/bar", true, 1, 42).await;
		drive_tick().await;
		let (_, broadcast) = announced(&origin).await;

		let subscribing = broadcast.track("bogus.json").expect("track").subscribe(None);
		drive_tick().await;
		assert!(subscribing.await.is_err(), "a non-stats name is rejected");
	}

	#[test]
	fn frame_serializes_like_a_btreemap() {
		// The producer's reused frame must stay byte-identical to the
		// `BTreeMap` consumers parse, including key order.
		let traffic = |bytes| {
			let mut traffic = Traffic::default();
			traffic.bytes = bytes;
			traffic
		};
		let mut frame = Frame::default();
		let mut map = BTreeMap::new();
		for (path, bytes) in [("room/b", 2), ("room/a", 1), ("other", 3), ("room/a/cam", 4)] {
			frame.entries.push((Path::try_from(path).unwrap(), traffic(bytes)));
			map.insert(path.to_string(), traffic(bytes));
		}
		frame.entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
		assert_eq!(serde_json::to_vec(&frame).unwrap(), serde_json::to_vec(&map).unwrap());
		assert_eq!(serde_json::to_vec(&Frame::<Traffic>::default()).unwrap(), b"{}");
	}

	#[test]
	fn bucket_body_serializes_like_a_bucket_frame() {
		let mut usage = Usage::default();
		usage.subscriber.bytes = 5;
		let mut presence = Presence::default();
		presence.sessions_started = 2;
		let mut tier = BucketTier::default();
		tier.folded.publisher.bytes = 99;
		tier.totals.publisher.bytes = 7;
		tier.totals.sessions.sessions_started = 2;
		usage.announced.subscriber = Some(1_735_689_600_000);
		let side = PathUsage {
			publisher: None,
			subscriber: Some(usage.subscriber),
			announced: usage.announced,
		};
		tier.paths.entries.push((Path::from_static("acme/live"), side));
		tier.labels.entries.push((Path::from_static("acme"), presence));
		let body = BucketBody {
			epoch: Epoch::mint(),
			tiers: Frame {
				entries: vec![(Path::from_static(""), tier)],
			},
		};

		let mut bucket = crate::Bucket::default();
		bucket.publisher.bytes = 7;
		bucket.sessions.sessions_started = 2;
		bucket.paths.insert("acme/live".into(), usage);
		bucket.labels.insert("acme".into(), presence);
		let json: serde_json::Value = serde_json::to_value(&body).unwrap();
		let frame: crate::BucketFrame = serde_json::from_value(json.clone()).unwrap();
		assert_eq!(frame.epoch, body.epoch);
		assert_eq!(frame.tiers, BTreeMap::from([(String::new(), bucket)]));
		let tier = &json["tiers"][""];
		assert!(tier.get("folded").is_none(), "folded totals are left out");
		assert!(
			tier["paths"]["acme/live"].get("publisher").is_none(),
			"a side that never moved is left out"
		);
	}

	/// Counts this thread's allocations, so the test below measures only its
	/// own drain while other tests run in parallel.
	mod counting {
		use std::alloc::{GlobalAlloc, Layout, System};
		use std::cell::Cell;

		thread_local! {
			static ALLOCS: Cell<usize> = const { Cell::new(0) };
		}

		struct Counting;

		unsafe impl GlobalAlloc for Counting {
			unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
				let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
				unsafe { System.alloc(layout) }
			}

			unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
				unsafe { System.dealloc(ptr, layout) }
			}

			unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
				let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
				unsafe { System.realloc(ptr, layout, new_size) }
			}
		}

		#[global_allocator]
		static GLOBAL: Counting = Counting;

		pub fn allocs() -> usize {
			ALLOCS.with(Cell::get)
		}
	}

	#[tokio::test(start_paused = true)]
	async fn steady_drain_collects_without_allocating() {
		// Once every group, track, and buffer exists, draining the registry
		// into the pending frames allocates nothing, however many broadcasts
		// and tiers there are, or whether a prefix is held. Encoding the frames
		// (moq-json) is out of scope.
		for (depth, hold) in [(0, false), (1, false), (0, true), (1, true)] {
			for (broadcasts, tiers) in [(1, 1), (16, 1), (1, 4), (16, 4)] {
				let registry = Registry::new(moq_net::stats::Config::new());
				let mut feeds = Vec::new();
				for t in 0..tiers {
					let tier = match t {
						0 => Tier::default(),
						t => Tier::new(moq_net::Path::new(&format!("tier{t}")).unwrap()),
					};
					for b in 0..broadcasts {
						feeds.push(feed(&registry, tier.clone(), &format!("room{b}/cam"), true, 1, 8).await);
					}
				}

				let mut drain = Drain::new(Task {
					registry,
					origin: produce_origin(),
					prefix: Path::from_static(".stats"),
					node: None,
					depth,
					linger: DEFAULT_LINGER,
					interval: Duration::from_secs(1),
					roots: false,
					observer: None,
					hold: None,
				})
				.expect("drain");

				// Warm up: create the groups and tracks and grow every buffer.
				for _ in 0..3 {
					drain.collect();
					drain.publish(kio::clock::now());
				}
				// Hold a prefix with a child per tier, as a reader would.
				let _held = hold.then(|| {
					let tick = drain.tick;
					let stamp = drain.stamp(kio::clock::now());
					drain
						.node
						.adopt_prefix(&drain.report, Path::from_static("room0"), None, tick, stamp);
					drain.node.prefixes["room0"]
						.output
						.snapshot
						.track
						.as_ref()
						.unwrap()
						.subscribe(None)
				});
				drain.collect();
				drain.publish(kio::clock::now());

				let before = counting::allocs();
				drain.collect();
				let allocs = counting::allocs() - before;
				drain.publish(kio::clock::now());

				assert!(!drain.report.traffic.is_empty(), "the drain carried entries");
				assert_eq!(
					allocs, 0,
					"depth {depth}, {broadcasts} broadcasts x {tiers} tiers, held prefix {hold}"
				);
				if hold {
					assert_eq!(drain.node.prefixes.len(), 1, "still held");
				}
			}
		}
	}

	/// Read `reader` until its track ends, returning how it ended and the last
	/// frame before that.
	async fn drain_bucket(
		reader: &mut crate::consume::BucketConsumer,
	) -> (crate::Result<()>, Option<crate::BucketFrame>) {
		let mut last = None;
		loop {
			match reader.next().await {
				Ok(Some(frame)) => last = Some(frame),
				Ok(None) => return (Ok(()), last),
				Err(err) => return (Err(err), last),
			}
		}
	}

	/// The next listing change to a bucket track, as `(bucket, listed)`, skipping
	/// every other track.
	async fn next_listed(drain: &mut Drain, now: Instant, tracks: &mut broadcast::Tracks) -> (String, bool) {
		loop {
			let event = pumping_at(drain, now, tracks.next())
				.await
				.expect("listing")
				.expect("live");
			let (name, listed) = match event {
				broadcast::TracksEvent::Added {
					name,
					info: broadcast::Listed::Track(_),
					..
				} => (name, true),
				broadcast::TracksEvent::Removed {
					kind: broadcast::Kind::Track,
					name,
					..
				}
				| broadcast::TracksEvent::Finished {
					kind: broadcast::Kind::Track,
					name,
					..
				} => (name, false),
				_ => continue,
			};
			if let Some((bucket, _)) = crate::parse_bucket_track(&name) {
				return (bucket.as_str().to_string(), listed);
			}
		}
	}

	/// Buckets are listed through a relay as they gain entries, stay listed for
	/// the linger once empty, and are unlisted after it, all on one broadcast
	/// whose announcement never changes.
	#[tokio::test(start_paused = true)]
	async fn bucket_tracks_list_and_unlist_through_a_relay() {
		let registry = Registry::new(moq_net::stats::Config::new());
		let origin = produce_origin();
		let mut drain = Drain::new(Task {
			registry: registry.clone(),
			origin: origin.clone(),
			prefix: moq_net::Path::from_static(".stats"),
			node: None,
			depth: 1,
			linger: Duration::from_secs(10),
			interval: Duration::from_secs(1),
			roots: false,
			observer: None,
			hold: None,
		})
		.unwrap();
		let (edge, _cache) = relay();
		let _link = link(&origin, &edge, "moq-lite-07".parse().unwrap()).await;
		let start = Instant::now();

		let acme =
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/live",
				)));
		drain.collect();
		drain.publish(start);
		let consumer = edge.consume().with_hidden(true);
		let mut announced = consumer.routes();
		let (route, active) = next_update(&mut announced).await.unwrap();
		assert!(active);
		assert_eq!(route.prefix.as_str(), ".stats/node");
		let broadcast = consumer.request(".stats/node", None).await.unwrap();
		let mut tracks = broadcast.tracks().unwrap();
		assert_eq!(next_listed(&mut drain, start, &mut tracks).await, ("acme".into(), true));

		let beta = registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("beta")));
		assert_eq!(next_listed(&mut drain, start, &mut tracks).await, ("beta".into(), true));

		// Empty, acme lingers: still listed, its totals keeping the ended session.
		drop(acme);
		let lingering = start.saturating_add(Duration::from_secs(9));
		let stats = crate::Consumer::new(broadcast.clone());
		let mut acme = stats.bucket(moq_net::Path::from_static("acme")).unwrap();
		let mut frame = pumping_at(&mut drain, lingering, acme.next()).await.unwrap().unwrap();
		while !frame.tiers[""].labels.is_empty() {
			frame = pumping_at(&mut drain, lingering, acme.next()).await.unwrap().unwrap();
		}
		assert_eq!(frame.tiers[""].sessions.sessions_ended, 1);
		let old_epoch = frame.epoch.clone();

		// Past the linger, acme alone is unlisted: its reader reads the run's end and waits for the
		// next run rather than ending.
		let lingered = start.saturating_add(Duration::from_secs(20));
		assert_eq!(
			next_listed(&mut drain, lingered, &mut tracks).await,
			("acme".into(), false)
		);
		while let Some(read) = futures::FutureExt::now_or_never(acme.next()) {
			read.unwrap().expect("the broadcast lives on");
		}
		let mut beta_reader = stats.bucket(moq_net::Path::from_static("beta")).unwrap();
		let frame = pumping_at(&mut drain, lingered, beta_reader.next())
			.await
			.unwrap()
			.unwrap();
		assert_eq!(frame.tiers[""].labels.keys().collect::<Vec<_>>(), ["beta"]);

		// A return is listed again on the same broadcast, with no announce.
		let _acme =
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/live",
				)));
		assert_eq!(
			next_listed(&mut drain, lingered, &mut tracks).await,
			("acme".into(), true)
		);
		// The same reader follows the bucket into its new run, counted from zero.
		let frame = pumping_at(&mut drain, lingered, acme.next()).await.unwrap().unwrap();
		assert_ne!(frame.epoch, old_epoch, "a returning bucket is a new run");
		assert_eq!(frame.tiers[""].sessions.sessions_started, 1);
		drop(beta);
		assert!(
			futures::FutureExt::now_or_never(next_update(&mut announced)).is_none(),
			"bucket churn costs no announce"
		);
	}

	/// A bucket that returns after its linger starts a new counter run: a new
	/// epoch counted from zero under its own track name, so a reader summing each
	/// epoch never counts the old one twice, and its first MoQ group is where its
	/// counters start.
	#[tokio::test(start_paused = true)]
	async fn a_relisted_bucket_starts_a_new_epoch_from_zero() {
		let (producer, origin) = bucketed_producer(Duration::ZERO);
		let registry = producer.registry();
		let (_, broadcast) = announced(&origin).await;
		let stats = crate::Consumer::new(broadcast.clone());
		// The listed run's name, and the start of its first group, which nothing comes before.
		let run = async |broadcast: &moq_net::broadcast::Consumer| {
			let name = crate::listed_bucket_track(broadcast, &moq_net::Path::from_static("acme"))
				.await
				.expect("listed");
			let mut track = subscribe(broadcast, &name).await;
			let mut first = None;
			while let Some(group) = futures::FutureExt::now_or_never(track.next_group()) {
				let start = group.unwrap().unwrap().start;
				first = Some(first.map_or(start, |first: u64| first.min(start)));
			}
			let first = first.expect("a run's first group is listed");
			assert!(
				track.is_skipped(0..first),
				"a run says nothing precedes its first group"
			);
			(name, Some(first))
		};

		let session =
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/live",
				)));
		drive_tick().await;
		let mut reader = stats.bucket(moq_net::Path::from_static("acme")).expect("follow acme");
		let first = reader.next().await.unwrap().unwrap();
		assert_eq!(first.tiers[""].sessions.sessions_started, 1);
		let (old_name, old_first) = run(&broadcast).await;
		assert!(old_first.is_some(), "a run's first group is listed");

		drop(session);
		for _ in 0..3 {
			drive_tick().await;
		}
		// The run's last counters, read without error, before the reader waits for the next run.
		let mut last = first.clone();
		while let Some(read) = futures::FutureExt::now_or_never(reader.next()) {
			last = read.unwrap().expect("the broadcast lives on");
		}
		assert_eq!(last.epoch, first.epoch);
		assert_eq!(last.tiers[""].sessions.sessions_ended, 1);

		let _session =
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/live",
				)));
		drive_tick().await;
		// The same reader follows the bucket into its next run.
		let mut second = reader.next().await.unwrap().unwrap();
		while second.epoch == first.epoch {
			second = reader.next().await.unwrap().unwrap();
		}
		assert!(
			second.epoch.as_str() > first.epoch.as_str(),
			"a returning bucket mints a newer UUIDv7"
		);
		assert_eq!(
			second.tiers[""].sessions.sessions_started, 1,
			"a new epoch counts from zero"
		);
		let (new_name, new_first) = run(&broadcast).await;
		assert_ne!(new_name, old_name, "a run never reuses a track name");
		assert!(new_first > old_first, "the new run starts at its own first drain");
		assert_eq!(
			default_totals(&broadcast).await.sessions.sessions_started,
			2,
			"the node totals carry both epochs"
		);
	}

	/// One bucket's frame outgrowing the cache drops that bucket's track alone: a bucket track is
	/// created upfront, so its reader reads it dropped rather than asking for it again.
	#[tokio::test(start_paused = true)]
	async fn an_oversize_bucket_leaves_other_buckets_readable() {
		let registry = Registry::new(moq_net::stats::Config::new());
		let mut drain = Drain::new(Task {
			registry: registry.clone(),
			origin: produce_origin(),
			prefix: moq_net::Path::from_static(".stats"),
			node: None,
			depth: 1,
			linger: Duration::ZERO,
			interval: Duration::from_secs(1),
			roots: false,
			observer: None,
			hold: None,
		})
		.unwrap();
		let stats = crate::Consumer::new(drain.node.route.broadcast().consume());

		let _acme = registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		let _big = registry
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("big")));
		let mut acme = stats.bucket(moq_net::Path::from_static("acme")).unwrap();
		let mut big = stats.bucket(moq_net::Path::from_static("big")).unwrap();
		assert!(pumping(&mut drain, acme.next()).await.unwrap().is_some());
		assert!(pumping(&mut drain, big.next()).await.unwrap().is_some());

		let _huge: Vec<_> = oversized_paths("big/")
			.into_iter()
			.map(|path| {
				registry
					.tier(Tier::default())
					.session(moq_net::stats::SessionInfo::new(path))
			})
			.collect();
		let (end, _) = pumping(&mut drain, drain_bucket(&mut big)).await;
		assert!(
			matches!(
				end,
				Err(crate::Error::Json(moq_json::Error::Net(moq_net::Error::Dropped)))
			),
			"{end:?}"
		);

		let _more =
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
					"acme/more",
				)));
		let mut frame = pumping(&mut drain, acme.next()).await.unwrap().unwrap();
		while frame.tiers[""].labels.len() < 2 {
			frame = pumping(&mut drain, acme.next()).await.unwrap().unwrap();
		}
		assert_eq!(frame.tiers[""].labels.keys().collect::<Vec<_>>(), ["acme", "acme/more"]);
	}

	#[tokio::test(start_paused = true)]
	async fn viewer_lag_reaches_totals_and_prefixes_but_not_path_rows() {
		for &version in moq_net::Version::ALL {
			let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
			let (_, stats) = announced(&origin).await;
			let session = producer
				.registry()
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(Path::empty()));
			let source = produce_origin();
			let route = source.route("demo/live", Default::default()).unwrap();
			let video = route.broadcast().create_track("video", timed()).unwrap();
			let (edge, _cache) = relay();
			let _link = metered_link(&source, &edge, version, session).await;
			let consumer = edge.consume();
			let mut routes = consumer.routes();
			let (_, active) = next_update(&mut routes).await.unwrap();
			assert!(active);
			let broadcast = consumer.request("demo/live", None).await.unwrap();
			let mut viewer = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
			let mut open = video
				.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0; 10]))
				.unwrap();
			let mut group = viewer.recv_group().await.unwrap().unwrap();
			for total in [10, 20] {
				if total > 10 {
					open.write_frame(moq_net::frame::Frame::new(
						Timestamp::from_millis(100).unwrap(),
						vec![0; 10],
					))
					.unwrap();
				}
				assert_eq!(group.read_frame().await.unwrap().unwrap().payload.len(), 10);
				drive_tick().await;
				let traffic = default_totals(&stats).await.publisher;
				assert_eq!(traffic.lag.total(), total, "{version}");
				assert_eq!(traffic.lag.buckets()[0], total, "{version}");
				assert_eq!(traffic.dropped.frames, 0);
			}
			let mut track = hold_prefix(&stats, "demo").await;
			let frame = last_prefix(&mut track).unwrap();
			assert_eq!(frame[""].publisher.lag.total(), 20);
			assert_eq!(frame[""].children["live"].publisher.lag.total(), 20);
			let bucket = read_bucket(&stats, "demo").await;
			let tier = &bucket.tiers[""];
			assert_eq!(tier.publisher.lag.total(), 20);
			let row = &tier.paths["demo/live"].publisher;
			assert_eq!(row.bytes, 20);
			assert!(row.lag.is_empty());
		}
	}

	/// The ingress timeliness counters reach the totals, the prefix tracks, and a bucket's
	/// totals, while the bucket's per-path rows leave them out.
	#[tokio::test(start_paused = true)]
	async fn timeliness_reaches_totals_and_prefixes_but_not_path_rows() {
		let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
		let registry = producer.registry();
		let (_, stats) = announced(&origin).await;

		let ingress = produce_origin().with_stats(
			registry
				.tier(Tier::default())
				.session(moq_net::stats::SessionInfo::new(Path::from_static("feed"))),
		);
		let route = ingress
			.route("acme/live", moq_net::origin::RouteOptions::default())
			.expect("route");
		let video = route.broadcast().create_track("video", timed()).expect("create_track");
		let group = video
			.append_group(moq_net::frame::Frame::new(Timestamp::ZERO, vec![0u8; 10]))
			.expect("group");
		group.finish().expect("close");
		drive_tick().await;

		assert_eq!(default_totals(&stats).await.subscriber.drift.total(), 10);
		let mut track = hold_prefix(&stats, "acme").await;
		let frame = last_prefix(&mut track).expect("answered at once");
		assert_eq!(frame[""].subscriber.drift.total(), 10);
		assert_eq!(frame[""].children["live"].subscriber.drift.total(), 10);
		let bucket = read_bucket(&stats, "acme").await;
		let tier = &bucket.tiers[""];
		assert_eq!(tier.subscriber.drift.total(), 10);
		let row = &tier.paths["acme/live"];
		assert_eq!(row.subscriber.bytes, 10);
		assert!(row.subscriber.drift.is_empty());
	}

	#[tokio::test(start_paused = true)]
	async fn bucket_counts_a_publisher_watching_two_broadcasts_once() {
		let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
		let (_, stats) = announced(&origin).await;
		let tier = producer.registry().tier(Tier::default());
		let session = || tier.session(moq_net::stats::SessionInfo::new(Path::from_static("room")));
		let a = session();
		let b = session();
		let data = produce_origin().with_stats(a.clone());
		let mut sources = Vec::new();
		let mut readers = Vec::new();
		for path in ["room/one", "room/two"] {
			let source = data.route(path, Default::default()).unwrap();
			let track = source.broadcast().create_track("audio", timed()).unwrap();
			let broadcast = data.consume().with_stats(a.clone()).request(path, None).await.unwrap();
			readers.push(broadcast.track("audio").unwrap().subscribe(None).await.unwrap());
			sources.push((source, track));
		}
		let check = async |want| {
			drive_tick().await;
			let frame = read_bucket(&stats, "room").await;
			let row = &frame.tiers[""];
			assert_eq!(row.labels["room"].active(), 2);
			assert_eq!(row.labels["room"].subscribers, Some(want));
			assert_eq!(row.sessions.subscribers, Some(want));
		};
		check(1).await;
		let broadcast = data.consume().with_stats(b).request("room/two", None).await.unwrap();
		let second = broadcast.track("audio").unwrap().subscribe(None).await.unwrap();
		check(2).await;
		drop(readers);
		check(1).await;
		drop(second);
		check(0).await;
	}

	/// A bucket's track carries only its own paths and labels, and there are no
	/// per-tier tracks.
	#[tokio::test(start_paused = true)]
	async fn a_bucket_track_carries_only_its_own_entries() {
		let (producer, origin) = bucketed_producer(DEFAULT_LINGER);
		let registry = producer.registry();
		let (_, broadcast) = announced(&origin).await;
		let stats = crate::Consumer::new(broadcast.clone());

		// Each feed holds a session labelled `feed`, its own bucket.
		let _acme = feed(registry, Tier::default(), "acme/live", true, 1, 100).await;
		let _beta = feed(registry, Tier::default(), "beta/live", true, 1, 50).await;
		drive_tick().await;

		let frame = stats
			.bucket(moq_net::Path::from_static("acme"))
			.unwrap()
			.next()
			.await
			.unwrap()
			.unwrap();
		let acme = &frame.tiers[""];
		assert_eq!(acme.paths.keys().collect::<Vec<_>>(), ["acme/live"]);
		assert_eq!(acme.paths["acme/live"].publisher.bytes, 100);
		assert_eq!(acme.publisher.bytes, 100, "the totals are the bucket's alone");
		assert!(acme.labels.is_empty());

		let frame = stats
			.bucket(moq_net::Path::from_static("beta"))
			.unwrap()
			.next()
			.await
			.unwrap()
			.unwrap();
		assert_eq!(frame.tiers[""].paths.keys().collect::<Vec<_>>(), ["beta/live"]);
		assert_eq!(frame.tiers[""].publisher.bytes, 50);

		let frame = stats
			.bucket(moq_net::Path::from_static("feed"))
			.unwrap()
			.next()
			.await
			.unwrap()
			.unwrap();
		assert!(frame.tiers[""].paths.is_empty());
		assert_eq!(frame.tiers[""].labels["feed"].sessions_started, 2);

		assert_eq!(
			default_totals(&broadcast).await.publisher.bytes,
			150,
			"the node totals sum every bucket"
		);
		let refused = broadcast.track("publisher.json").unwrap().subscribe(None);
		let (refused, ()) = tokio::join!(refused, drive_tick());
		assert!(refused.is_err(), "no per-tier tracks");
	}
}
