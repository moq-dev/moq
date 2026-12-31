//! The publishing half: drain a [`Registry`] on an interval into stats tracks.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use std::task::{Poll, ready};

use kio::clock::Instant;
use moq_net::stats::{Presence, Registry, Report, SessionEntry, Tier, Traffic, TrafficEntry};
use moq_net::{Path, broadcast, origin, track};
use serde::Serialize;

use crate::{Epoch, Prefix, TOTALS_TRACK, Totals, Usage, parse_prefix_track, prefix_track};

/// Settings for a [`Producer`]. Share a full [`Registry`] with the sessions it meters.
/// Give each registry one drainer. [`Registry::report`] prunes retired entries, so
/// another drainer could take the last counters before this publisher sees them.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// Origin the stats broadcast is created on.
	pub origin: origin::Producer,
	/// The registry shared with the metered sessions.
	registry: Registry,
	/// Publish at `<prefix>/node/<node>` (or `<prefix>/node` without a node).
	/// The prefix defaults to `.stats` and must be nonempty and excluded from
	/// metering by the registry. [`with_exclude`](moq_net::stats::Config::with_exclude)
	/// only affects metering. On a shared origin, keep non-relay publish grants
	/// off this prefix and restrict reads to trusted subscribers.
	///
	/// The publisher emits one node-wide broadcast. It carries totals, bounded bucket
	/// runs, and on-demand prefix tracks.
	pub prefix: moq_net::Prefix,
	/// Node suffix that disambiguates broadcasts from different relays sharing a
	/// cluster origin. Set this on every node in multi-relay deployments. May be
	/// multi-segment (e.g. `sjc/1`, `sjc/2`) so a region with multiple hosts can
	/// nest under a shared region key. An empty path is treated as unset.
	/// During handoff, give overlapping processes distinct names such as `sjc/1`
	/// and `sjc/2`, so each can finish its own broadcast. Default none.
	pub node: Option<Path>,
	/// How long the publish task waits between drains. Default 1s. At least a
	/// millisecond: group numbers are wall-clock milliseconds, so a track opens at
	/// most one group per interval and two drains never share a group number.
	pub interval: Duration,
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
	/// Bucket tracks remain listed for this duration after their last row leaves.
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
			.field("registry", self.registry.config())
			.field("prefix", &self.prefix)
			.field("node", &self.node)
			.field("interval", &self.interval)
			.field("linger", &self.linger)
			.field("observer", &self.observer)
			.finish_non_exhaustive()
	}
}

impl Config {
	/// A config publishing on `origin` with default settings: `.stats` prefix, 1s
	/// interval, and no node suffix.
	pub fn new(origin: origin::Producer, registry: Registry) -> Self {
		Self {
			origin,
			registry,
			prefix: ".stats".parse().expect("a constant prefix parses"),
			node: None,
			interval: Duration::from_secs(1),
			linger: DEFAULT_LINGER,
			observer: None,
		}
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

/// Publishes a [`Registry`]'s counters as MoQ broadcasts. Cheap to clone.
///
/// Run the [`Publisher`] returned by [`Producer::new`] alongside the sessions. The
/// publisher drains the registry every interval and writes a frame per changed
/// track, running until [`Producer::finish`] or the last [`Producer`] clone is dropped.
#[derive(Clone)]
pub struct Producer {
	registry: Registry,
	/// Closes when the last clone drops.
	finished: kio::Producer<bool>,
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
	/// if it is no broadcast path. Also refuses disabled and aggregate registries
	/// and any registry whose exclusions do not cover the prefix.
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
			linger,
			observer,
		} = config;
		// An empty node is indistinguishable from "no node set"; collapse it so
		// downstream code only sees a single representation. We do this here
		// (not in `with_node`) so a directly-assigned `config.node` is covered too.
		let node = node.filter(|p| !p.is_empty());

		let path = Path::new(prefix.as_str()).map_err(crate::Error::InvalidPrefix)?;
		if !registry.is_full() {
			return Err(crate::Error::NotFull);
		}
		if !registry.config().exclude.matches(prefix.as_str()) {
			return Err(crate::Error::MeteredPrefix);
		}
		let finished = kio::Producer::new(false);
		let task = Task {
			registry: registry.clone(),
			origin,
			prefix: path,
			node,
			linger,
			interval,
			observer,
		};
		let publisher = Publisher(Run::Idle(Box::new(task), finished.consume(), tracing::Span::current()));
		Ok((Self { registry, finished }, publisher))
	}

	/// Publish the final counters at once, without waiting for the interval, then end the
	/// stats broadcasts, even while clones of this producer live.
	///
	/// Does nothing once finished. A publisher not yet running announces
	/// nothing. The registry keeps counting afterwards, but nothing publishes or drains it.
	pub fn finish(&self) {
		if let Ok(mut finished) = self.finished.write() {
			*finished = true;
		}
	}

	/// The registry this producer drains. Hand sessions tier-scoped handles via
	/// [`Registry::tier`]; read node totals back with [`Registry::snapshot`].
	pub fn registry(&self) -> &Registry {
		&self.registry
	}
}

/// The publish task of one [`Producer`], returned by [`Producer::new`].
#[must_use = "nothing is published until the publisher runs"]
pub struct Publisher(Run);

/// Where a [`Publisher`] is in its run.
enum Run {
	/// Not polled yet: announces on the first poll.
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
			// Scheduled instants are at least an interval apart, even after a late tick,
			// so each drain gets an interval of its own to open its groups in.
			let tick = self.ticker.poll_tick(&mut waiter.context());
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
	linger: Duration,
	interval: Duration,
	observer: Option<Observer>,
}

/// The publish task's state, kept across drains so a steady-state drain
/// reuses its buffers instead of allocating per entry.
struct Drain {
	task: Task,
	/// The single node-wide stats broadcast.
	node: Option<NodePublisher>,
	/// Set after the first failed announcement so a refused publisher keeps
	/// draining counters without retrying and logging every interval.
	node_failed: bool,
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
			node: None,
			node_failed: false,
			report: Report::default(),
			tick: 0,
			base: (now, since_epoch(now)),
			last: None,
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
		if self.node.is_none() && !self.node_failed {
			self.node_failed = true;
			self.node = NodePublisher::create(&self.task);
		}
		if let Some(node) = &mut self.node {
			node.collect(&self.report, self.tick);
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
		if let Some(node) = &mut self.node {
			node.flush(self.tick, stamp, linger);
			node.serve_requests(&self.report, self.tick, stamp);
		}
	}

	/// The largest bucket snapshot still held, and the largest bucket frame this
	/// tick wrote.
	#[cfg(feature = "bench")]
	fn bucket_frame_bytes(&self) -> bench::FrameBytes {
		let mut bytes = bench::FrameBytes::default();
		let buckets = self.node.iter().flat_map(|node| node.buckets.values());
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

/// The node's stats broadcast and its counters.
struct NodePublisher {
	/// The node's route, which owns its broadcast.
	route: origin::Route,
	/// Holds the broadcast's request queue open, so a subscriber asking for a
	/// prefix track parks until the next drain serves it.
	dynamic: broadcast::Requests,
	totals: TotalsTrack,
	/// Held prefix tracks, keyed by broadcast prefix. A `String` key, so a
	/// drain looks each row's ancestors up by `&str` without allocating.
	/// The number of held prefix tracks is capped by `max_buckets`, so requests
	/// cannot force an unbounded per-drain prefix scan.
	prefixes: HashMap<String, PrefixTrack>,
	/// Each live bucket's track, keyed by bucket.
	buckets: HashMap<String, BucketTrack>,
	bucket_depth: usize,
	max_buckets: usize,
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
	output: Output<Totals>,
	sums: Cumulative<Totals>,
}

impl TotalsTrack {
	fn publish(&mut self, stamp: Stamp) {
		self.sums.fill(&mut self.output.frame);
		self.output.publish(TOTALS_TRACK, stamp);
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
	/// keeps the label listed while its session row remains active.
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
	/// Create the bucket's track.
	fn create(broadcast: &broadcast::Producer, bucket: &Path) -> Result<Self, moq_net::Error> {
		// A new counter run under its own name: readers keep its counters apart from
		// an earlier epoch's, and its first MoQ group is where they start.
		let epoch = Epoch::mint();
		let name = crate::bucket_track(bucket, &epoch);
		let track = broadcast
			.create_track(name.as_str(), info())
			.ok_or(moq_net::Error::Duplicate)?;
		Ok(Self {
			name,
			snapshot: Some(Snapshot::new(track, config())),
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
			// Sessions under one label are one row.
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
	fn finish(mut self) {
		if let Some(snapshot) = &mut self.snapshot {
			let _ = snapshot.finish();
		}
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

/// The bucket carrying an admitted path or label: its first `depth` segments, or all of a
/// shorter one. The registry reports rows by what it admitted, so this matches the bucket it
/// counted the row against.
fn bucket_key(admitted: &Path, depth: usize) -> Path {
	if depth == 0 {
		return Path::empty();
	}
	admitted
		.head(depth.min(admitted.parts().count()))
		.unwrap_or_else(Path::empty)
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
	/// Announce a broadcast at `advertised` with its
	/// totals track and, at depth 0, the one bucket's track, which are both listed for the
	/// publisher's life and exist when `serve` says.
	fn create(task: &Task) -> Option<Self> {
		let advertised = match advertised_path(&task.prefix, task.node.as_ref()) {
			Ok(path) => path,
			Err(err) => {
				tracing::warn!(%err, "stats: node path too long");
				return None;
			}
		};
		// A fresh identity per announcement: a restart is a new broadcast, so no relay
		// resumes it from groups cached under the old one.
		let route = match task.origin.route(&advertised, origin::RouteOptions::default()) {
			Ok(route) => route,
			Err(err) => {
				tracing::warn!(advertised = ?advertised.as_str(), ?err, "stats: origin rejected stats broadcast");
				return None;
			}
		};
		tracing::debug!(advertised = %advertised, "stats: publishing broadcast");

		let dynamic = route.broadcast().requests();
		let name = TOTALS_TRACK;
		let output = match Output::create(route.broadcast(), name) {
			Ok(output) => output,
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
		if task.registry.config().bucket_depth == 0 {
			match BucketTrack::create(route.broadcast(), &Path::empty()) {
				Ok(track) => {
					buckets.insert(String::new(), track);
				}
				Err(err) => {
					tracing::warn!(?err, "stats: failed to create bucket track");
					return None;
				}
			}
		}

		Some(Self {
			route,
			dynamic,
			totals,
			prefixes: HashMap::new(),
			buckets,
			bucket_depth: task.registry.config().bucket_depth,
			max_buckets: task.registry.config().max_buckets,
			retired: HashMap::new(),
		})
	}

	/// Count one traffic row in the totals and its bucket, listing its path when `list`.
	fn add_traffic(&mut self, entry: &TrafficEntry, list: bool) {
		self.totals.sums.add(&entry.tier, entry.closed, |sum| {
			sum.publisher.add(entry.publisher);
			sum.subscriber.add(entry.subscriber);
		});
		if let Some(track) = self
			.buckets
			.get_mut(bucket_key(&entry.path, self.bucket_depth).as_str())
		{
			track.add_traffic(entry, list);
		}
	}

	/// Count one sessions row in the totals and its bucket, listing its label when `list`.
	fn add_sessions(&mut self, entry: &SessionEntry, list: bool) {
		self.totals
			.sums
			.add(&entry.tier, entry.closed, |sum| sum.sessions.add(entry.presence));
		if let Some(track) = self
			.buckets
			.get_mut(bucket_key(&entry.label, self.bucket_depth).as_str())
		{
			track.add_sessions(entry, list);
		}
	}

	/// Add this drain's rows to the pending frames, the totals, and every held presence and
	/// prefix track.
	fn collect(&mut self, report: &Report, tick: u64) {
		for track in self.buckets.values_mut() {
			track.reset();
		}
		// Admit all buckets present in this report before adding rows. This keeps
		// a newly admitted bucket from evicting another bucket whose closing rows
		// arrive in the same drain.
		let needed: HashSet<Path> = report
			.traffic
			.iter()
			.map(|entry| bucket_key(&entry.path, self.bucket_depth))
			.chain(
				report
					.sessions
					.iter()
					.map(|entry| bucket_key(&entry.label, self.bucket_depth)),
			)
			.collect();
		for bucket in &needed {
			self.ensure_bucket(bucket, &needed);
		}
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
		for entry in &report.traffic {
			self.add_traffic(entry, true);
		}
		for entry in &report.sessions {
			self.add_sessions(entry, true);
		}
	}

	/// Get or create the track for bucket `key`, `None` if the broadcast refused it.
	fn bucket(&mut self, key: &Path, protected: Option<&HashSet<Path>>) -> Option<&mut BucketTrack> {
		if !self.buckets.contains_key(key.as_str()) {
			// The empty overflow bucket is built in and does not consume a slot.
			if !key.is_empty() && self.non_root_buckets() >= self.max_buckets {
				let victim = self
					.buckets
					.iter()
					.filter(|(name, track)| {
						!name.is_empty()
							&& !track.live && protected
							.is_none_or(|protected| !protected.iter().any(|path| path.as_str() == name.as_str()))
					})
					.min_by_key(|(_, track)| (track.empty_since.is_none(), track.empty_since))
					.map(|(name, _)| name.clone());
				if let Some(victim) = victim {
					if let Some(track) = self.buckets.remove(&victim) {
						track.finish();
					}
				} else {
					tracing::warn!(max_buckets = self.max_buckets, bucket = %key, "stats bucket track limit reached");
					return None;
				}
			}
			match BucketTrack::create(self.route.broadcast(), key) {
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

	fn ensure_bucket(&mut self, key: &Path, protected: &HashSet<Path>) {
		if !self.buckets.contains_key(key.as_str()) {
			let _ = self.bucket(key, Some(protected));
		}
	}

	fn non_root_buckets(&self) -> usize {
		self.buckets.keys().filter(|name| !name.is_empty()).count()
	}

	/// End bucket tracks that lingered empty, then publish the pending frames.
	fn flush(&mut self, tick: u64, stamp: Stamp, linger: Duration) {
		// At depth 0 the one bucket's track lives for the producer's life.
		if self.bucket_depth > 0 {
			for (_, track) in self.buckets.extract_if(|_, track| track.lingered(stamp.at, linger)) {
				track.finish();
			}
		}
		for track in self.buckets.values_mut() {
			track.publish(stamp);
		}

		self.totals.publish(stamp);
		for track in self.prefixes.values_mut() {
			track.publish(tick, stamp);
		}
	}

	/// Serve requests for on-demand prefix tracks.
	///
	/// A prefix track is held only while requested and reclaimed once its last
	/// consumer leaves.
	fn serve_requests(&mut self, report: &Report, tick: u64, stamp: Stamp) {
		// Drop the unwanted before adopting, so a reader that joined as one dropped is
		// served again by this very drain.
		self.retired.clear();
		let prefixes = self.prefixes.extract_if(|_, track| track.output.unwanted());
		self.retired.extend(
			prefixes.filter_map(|(_, track)| track.output.snapshot.largest.map(|largest| (track.name, largest))),
		);
		// Pop everything queued, keeping one request per name so each track is
		// built from an actual request.
		let mut paths: HashMap<Path, track::Request> = HashMap::new();
		let noop = kio::Waiter::noop();
		while let Poll::Ready(Ok(request)) = self.dynamic.poll_requested_track(&noop) {
			let Some(key) = parse_prefix_track(request.name()).filter(|path| path.parts().count() <= Path::MAX_PARTS)
			else {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
				continue;
			};
			let held = &mut paths;

			// A duplicate is dropped into a retry, which finds the live track.
			held.entry(key).or_insert(request);
		}

		for (path, request) in paths {
			self.adopt_prefix(report, path, Some(request), tick, stamp);
		}
	}

	/// Hold a requested prefix track, publishing its current counters so the
	/// subscription resolves at once. Cumulative from here on.
	fn adopt_prefix(&mut self, report: &Report, path: Path, request: Option<track::Request>, tick: u64, stamp: Stamp) {
		// Defensive only, as in the other track adopters.
		if self.prefixes.contains_key(path.as_str()) {
			if let Some(request) = request {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
			}
			return;
		}
		if self.prefixes.len() >= self.max_buckets {
			tracing::warn!(max_buckets = self.max_buckets, prefix = %path, "stats prefix track limit reached");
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
		self.totals.output.finish();
		for track in self.prefixes.values_mut() {
			track.output.finish();
		}
		for (_, track) in self.buckets.drain() {
			track.finish();
		}
		self.route.broadcast().close();
	}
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

#[cfg(test)]
mod tests;
