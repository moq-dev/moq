use anyhow::Context as _;
use kio::clock::Wall;
use moq_net::frame::Frame;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use moq_net::{broadcast, group, track};
use moq_tokio::connection::Phase;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::Stats;

pub(crate) mod churn;

/// The single track name every broadcast publishes and subscribers look up.
const TRACK: &str = "data";

/// Per-connection parameters, rolled once from the configured ranges.
#[derive(Clone, Copy, Debug)]
pub struct Rolled {
	pub broadcasts: u64,
	pub subscribe: u64,
	pub fps: u64,
	pub frame_size: u64,
	pub group_size: u64,
}

/// The JSON keyframe written at the start of every group, describing the rolled
/// parameters so a subscriber (or a packet capture) can reconstruct the shape.
#[derive(Serialize)]
struct GroupHeader<'a> {
	connection: u64,
	broadcast: &'a str,
	group: u64,
	fps: u64,
	frame_size: u64,
	group_size: u64,
	broadcasts: u64,
	subscribe: u64,
	/// Wall-clock milliseconds, handy for rough one-way latency when clocks agree.
	timestamp_ms: u128,
	/// Zero padding sizing the keyframe up to the rolled frame size, so a
	/// lone-keyframe group (`group_size = 0`, the chat shape) still costs
	/// `frame_size` bytes on the wire.
	pad: String,
}

/// The subset of [`GroupHeader`] a subscriber reads back to learn the shape of a
/// broadcast it didn't publish. Extra fields on the wire are ignored.
#[derive(Deserialize)]
struct RecvHeader {
	/// The publisher's count of its groups, which group starts, being times, don't give.
	group: u64,
	fps: u64,
	frame_size: u64,
	group_size: u64,
	timestamp_ms: u128,
}

/// The role one connection plays in the selected benchmark shape.
pub(crate) enum Role {
	Churn(churn::Slot),
	/// Publish and discover broadcasts within this invocation's namespace.
	Mesh,
	/// Publish the one broadcast every fan-out subscriber targets.
	FanoutPublisher {
		path: String,
	},
	/// Subscribe to the exact fan-out broadcast, waiting for its announcement.
	FanoutSubscriber {
		path: String,
	},
}

/// Everything one benchmark connection needs to run: its identity, the rolled
/// parameters, and the shared client/stats handles. Bundled into a struct so
/// `run` and its call site aren't drowning in positional arguments.
pub struct Connection {
	pub index: u64,
	pub run_id: u64,
	pub role: Role,
	pub rolled: Rolled,
	pub config: Arc<crate::Config>,
	pub client: moq_tokio::Client,
	pub stats: Arc<Stats>,
}

/// Publish `broadcasts` tracks and subscribe to `subscribe` peer broadcasts
/// discovered via announcements.
///
/// Returns only when the underlying reconnect loop permanently gives up.
pub async fn run(ctx: Connection) -> anyhow::Result<()> {
	let Connection {
		index: connection,
		run_id,
		role,
		rolled,
		config,
		client,
		stats,
	} = ctx;

	let url = config.client.target.url.clone().expect("url required");

	// Publish side: an origin we fill with our broadcasts and hand to the session.
	let publish = moq_tokio::origin::spawn();
	// Consume side: the session fills this with peer announcements.
	let consume = moq_tokio::origin::spawn();

	let namespace = format!("{}/{run_id:08x}", config.name());
	let discovery = if config.publishes() {
		namespace.as_str()
	} else {
		config.name()
	};

	let mut routes = Vec::new();
	let mut publishing = Vec::new();
	let mut own = HashSet::new();
	let mut tasks = JoinSet::new();

	let paths: Vec<(String, String)> = match &role {
		Role::Mesh => (0..rolled.broadcasts)
			.map(|index| {
				let relative = format!("{connection}/{index}");
				let path = format!("{namespace}/{relative}");
				(relative, path)
			})
			.collect(),
		Role::FanoutPublisher { path } => vec![(path.clone(), path.clone())],
		Role::FanoutSubscriber { .. } | Role::Churn(_) => Vec::new(),
	};

	for (relative, path) in paths {
		let route = match publish.route(&path, moq_net::origin::RouteOptions::hidden()) {
			Ok(route) => route,
			Err(err) => {
				tracing::error!(connection, %err, "failed to create broadcast");
				continue;
			}
		};
		let track = match route.broadcast().create_track(
			TRACK,
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		) {
			Some(track) => track,
			None => {
				tracing::error!(connection, "the track already exists");
				continue;
			}
		};
		if let Err(err) = route.announce() {
			tracing::error!(connection, %err, "failed to announce broadcast");
			continue;
		}
		own.insert(relative);
		// Hold the route for the connection's lifetime so it stays published and
		// advertised.
		routes.push(route);

		let published = Published::new(stats.clone());
		publishing.push(Arc::downgrade(&published));
		tasks.spawn(produce(connection, path, rolled, track, published));
	}

	let client = client.with_publisher(&publish).with_subscriber(consume.clone());
	let reconnect = client.connect(url);

	match &role {
		Role::Mesh if rolled.subscribe > 0 => {
			tasks.spawn(subscribe(
				discover(&consume, discovery),
				own,
				rolled.subscribe,
				config.startup(),
				config.max_delay(),
				stats.clone(),
			));
		}
		Role::FanoutSubscriber { path } => {
			tasks.spawn(subscribe_named(
				consume.consume(),
				path.clone(),
				config.max_delay(),
				stats.clone(),
			));
		}
		Role::Churn(slot) => {
			tasks.spawn(slot.run(churn::Driver {
				index: connection,
				namespace,
				rolled,
				publish: publish.clone(),
				consume: consume.consume(),
				config: config.clone(),
				stats: stats.clone(),
			}));
		}
		Role::Mesh | Role::FanoutPublisher { .. } => {}
	}

	// The state loop doubles as the keep-alive: it tracks connect/disconnect for
	// the gauge and returns once the reconnect loop gives up.
	let monitor = reconnect.monitor();
	let mut observed = monitor.state();
	let mut connected = false;
	loop {
		// A GOAWAY's migration still serves on the old session, so it stays connected.
		let serving = matches!(observed.phase, Phase::Connected { .. } | Phase::Migrating { .. });
		// Edge-triggered so repeated same-state events can't drift the gauge.
		if serving && !connected {
			stats.connections.fetch_add(1, Ordering::Relaxed);
			for published in publishing.iter().filter_map(std::sync::Weak::upgrade) {
				published.establish();
			}
		} else if !serving && connected {
			stats.connections.fetch_sub(1, Ordering::Relaxed);
		}
		connected = serving;
		tokio::select! {
			changed = monitor.state_changed(observed.revision) => match changed {
				Ok(next) => observed = next,
				Err(err) => {
					tracing::warn!(connection, %err, "connection gave up");
					break;
				}
			},
			// Surface a fatal task error, but keep running otherwise.
			Some(res) = tasks.join_next() => {
				if matches!(role, Role::Churn(_)) {
					res??;
					anyhow::bail!("churn task ended early");
				}
				if let Ok(Err(err)) = res {
					tracing::debug!(connection, %err, "task ended");
				}
			}
		}
	}

	if connected {
		stats.connections.fetch_sub(1, Ordering::Relaxed);
	}
	anyhow::ensure!(!matches!(role, Role::Churn(_)), "churn connection ended early");
	Ok(())
}

/// Milliseconds on this process's monotonic clock since its origin, what frames are stamped with.
fn millis() -> u64 {
	let elapsed = kio::clock::now().saturating_duration_since(kio::clock::origin().0);
	u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Produce frames for one track at `fps`, opening a new group every `group_size`
/// frames. Each group starts with a JSON keyframe; the rest are zeroed.
async fn produce(
	connection: u64,
	path: String,
	rolled: Rolled,
	track: track::Producer,
	published: Arc<Published>,
) -> anyhow::Result<()> {
	let _gauge = Gauge::inc(&published.stats.broadcasts);
	produce_track(connection, &path, rolled, track, &published).await
}

async fn produce_track(
	connection: u64,
	path: &str,
	rolled: Rolled,
	track: track::Producer,
	published: &Published,
) -> anyhow::Result<()> {
	let stats = &published.stats;

	// Zero fps means an idle track: keep it published but never produce.
	if rolled.fps == 0 {
		std::future::pending::<()>().await;
		return Ok(());
	}

	let zeros = Bytes::from(vec![0u8; rolled.frame_size as usize]);
	let period = Duration::from_secs_f64(1.0 / rolled.fps as f64);
	// Missed ticks catch up, so the stream returns to its cadence after a stall.
	let mut ticker = kio::clock::interval(period);

	// Frames are stamped on the cadence rather than the clock, so a group's end, where the next one
	// starts, is known as its last frame is written.
	let base = millis();
	let at = |frame: u64| base + frame * 1000 / rolled.fps;

	let mut sequence = 0u64;
	let mut next = 0u64;
	let mut start = base;
	loop {
		// Keyframe: the JSON header describing this connection's rolled parameters.
		ticker.tick().await;
		// A group starts at its keyframe, in the track's milliseconds.
		let mut latest = start;
		next += 1;
		let mut header = GroupHeader {
			connection,
			broadcast: path,
			group: sequence,
			fps: rolled.fps,
			frame_size: rolled.frame_size,
			group_size: rolled.group_size,
			broadcasts: rolled.broadcasts,
			subscribe: rolled.subscribe,
			timestamp_ms: kio::clock::wall()
				.saturating_duration_since(Wall::UNIX_EPOCH)
				.as_millis(),
			pad: String::new(),
		};
		let mut payload = serde_json::to_vec(&header)?;
		// Pad the keyframe up to the rolled frame size, so `frame_size` holds even
		// when the keyframe is the only frame (`group_size = 0`, the chat shape).
		// A header already at or past the target is sent as-is.
		if let Some(n) = (rolled.frame_size as usize).checked_sub(payload.len())
			&& n > 0
		{
			header.pad = "0".repeat(n);
			payload = serde_json::to_vec(&header)?;
		}
		let header = Bytes::from(payload);
		let mut group = track
			.append_group(Frame::new(moq_net::Timestamp::from_millis(start)?, header.clone()))
			.with_context(|| {
				format!(
					"failed to open group {sequence} at {start}ms on broadcast {path} track {}",
					track.name()
				)
			})?;
		stats.frame_sent(header.len());

		// The remaining frames in the group are zeroed payload.
		for frame in 1..=rolled.group_size {
			ticker.tick().await;
			let at = at(next).max(start);
			latest = at;
			next += 1;
			group
				.write_frame(Frame::new(moq_net::Timestamp::from_millis(at)?, zeros.clone()))
				.with_context(|| {
					format!(
						"failed to write frame {frame} at {at}ms in group {sequence} on broadcast {path} track {}",
						track.name()
					)
				})?;
			stats.frame_sent(zeros.len());
		}

		// A start must pass the group before it, so a cadence under a millisecond still moves on by one.
		let end = at(next).max(latest + 1);
		group.finish_at(end).with_context(|| {
			format!(
				"failed to finish group {sequence} on broadcast {path} track {}",
				track.name()
			)
		})?;
		if sequence == 0 {
			published.establish();
		}
		start = end;
		sequence += 1;
	}
}

/// Announce consumer scoped to the bench namespace, emitting paths relative to it.
///
/// The relay announces its own broadcasts too (`.stats/...` when stats publishing
/// is on, which production relays enable), and a subscription slot burned on one
/// of those is never retried, so an unscoped consumer starves the subscribe side.
fn discover(consume: &moq_net::origin::Producer, name: &str) -> moq_net::origin::Consumer {
	consume
		.consume()
		.scope(name, &moq_net::Prefixes::all())
		.expect("origin must permit the bench namespace")
}

/// Wait for one exact broadcast and drain it for the lifetime of the source.
async fn subscribe_named(
	consume: moq_net::origin::Consumer,
	path: String,
	max_delay: Duration,
	stats: Arc<Stats>,
) -> anyhow::Result<()> {
	let broadcast = consume
		.follow(path.as_str(), None)?
		.available()
		.await?
		.ok_or_else(|| anyhow::anyhow!("the first change is an identity"))?;
	drain(broadcast, max_delay, &stats).await
}

/// Watch announcements and drain up to `want` peer broadcasts (excluding our own).
///
/// Candidates are gathered over the `startup` window and picked at random. The
/// relay replays existing announcements in deterministic path order, so a
/// first-come pick would put every subscriber on the same first few broadcasts
/// and collapse the 1:N presets into hotspots. Announcements arriving after the
/// window fill any remaining slots in arrival order.
///
/// The gather window is the only delay added here: connections are already
/// staggered across `startup` by main, so subscriptions land spread over the
/// second startup window of the run, and the whole swarm is subscribed within
/// two of them.
async fn subscribe(
	consume: moq_net::origin::Consumer,
	own: HashSet<String>,
	want: u64,
	startup: Duration,
	max_delay: Duration,
	stats: Arc<Stats>,
) -> anyhow::Result<()> {
	let mut announced = consume.announced();
	let mut tasks = JoinSet::new();
	let mut seen: HashSet<String> = HashSet::new();
	let mut pool = Vec::new();
	let mut eligible = 0;

	// Gather candidates until the startup window closes (or the announce stream ends).
	let deadline = kio::clock::sleep(startup);
	tokio::pin!(deadline);
	loop {
		tokio::select! {
			// Deadline first: with random polling, a stream that always has another
			// announcement ready could keep gathering past the startup window.
			biased;
			_ = &mut deadline => break,
			update = announced.next() => {
				let update = match update {
					Some(
						moq_net::announce::Event::Present(update),
					) => update,
					Some(_) => continue,
					None => break,
				};
				let path = update.prefix.to_string();
				if own.contains(&path) || !seen.insert(path.clone()) {
					continue;
				}
				eligible += 1;
				reservoir_push(&mut pool, want as usize, eligible, path);
			}
		}
	}

	let mut selected = pool.len() as u64;
	for path in pool {
		let Ok(broadcast) = consume.request(path.as_str(), None).await else {
			continue;
		};
		spawn_drain(&mut tasks, path, broadcast, max_delay, stats.clone());
	}

	// Top up from late announcements, first-come: the pool was too small, so
	// there is nothing to spread over.
	while selected < want {
		let update = match announced.next().await {
			Some(moq_net::announce::Event::Present(update)) => update,
			Some(_) => continue,
			None => break,
		};
		let path = update.prefix.to_string();
		if own.contains(&path) || !seen.insert(path.clone()) {
			continue;
		}
		let Ok(broadcast) = consume.request(path.as_str(), None).await else {
			continue;
		};
		selected += 1;
		spawn_drain(&mut tasks, path, broadcast, max_delay, stats.clone());
	}

	// Keep the drain tasks alive; they run until their broadcasts close.
	while tasks.join_next().await.is_some() {}
	Ok(())
}

/// Reservoir-sample (Algorithm R): offer the `eligible`-th stream item (1-based)
/// to a pool holding at most `want` uniform picks. Bounded memory, so a big
/// namespace never piles a copy of itself into every subscriber; dropped
/// candidates release their broadcast handles immediately.
fn reservoir_push<T>(pool: &mut Vec<T>, want: usize, eligible: usize, item: T) {
	if pool.len() < want {
		pool.push(item);
		return;
	}
	let slot = rand::rng().random_range(0..eligible);
	if slot < want {
		pool[slot] = item;
	}
}

/// Queue one broadcast for draining. No extra delay: the caller's gather window
/// and main's connection stagger already spread subscription starts.
fn spawn_drain(
	tasks: &mut JoinSet<()>,
	path: String,
	broadcast: broadcast::Consumer,
	max_delay: Duration,
	stats: Arc<Stats>,
) {
	tasks.spawn(async move {
		if let Err(err) = drain(broadcast, max_delay, &stats).await {
			tracing::debug!(%path, %err, "subscription ended");
		}
	});
}

/// Subscribe to the broadcast's track and read it in key order, counting every frame
/// received and the groups skipped between those delivered.
///
/// Only a track- or session-level failure ends the subscription. A group that
/// fails mid-read is the relay giving up on that one group, which a real player
/// skips over while it keeps watching.
///
/// `max_delay` is the player's staleness budget: the ordered read waits that long for a
/// group still in flight before it gives the group up and moves on.
async fn drain(broadcast: broadcast::Consumer, max_delay: Duration, stats: &Stats) -> anyhow::Result<()> {
	drain_track(broadcast.track(TRACK)?, max_delay, max_delay, stats).await
}

async fn drain_track(
	source: track::Consumer,
	join_lag: Duration,
	max_delay: Duration,
	stats: &Stats,
) -> anyhow::Result<()> {
	let _gauge = Gauge::inc(&stats.subscriptions);

	let subscription = track::Subscription::default().with_ranges([track::Range::from(track::Start::Live {
		min: Some(join_lag),
		max: Some(max_delay),
	})]);
	let mut arrivals = Arrivals::new();
	let mut track = source.subscribe(subscription).await?.ordered();
	let mut sequence = Sequence::new(stats);
	let mut learned_shape = false;
	let mut established = None;

	while let Some(item) = track.next_item().await? {
		// A gap names the starts given up, which are times rather than a count of groups, so
		// loss is counted from the sequence numbers either side of it instead.
		let mut group = match item {
			track::Item::Group(group) => group,
			track::Item::Gap { range, error, .. } => {
				tracing::debug!(?range, %error, "groups given up");
				arrivals.lost("gap");
				continue;
			}
			_ => continue,
		};
		let mut number = None;
		match read_group(&mut group, &mut arrivals, &mut learned_shape, &mut number, stats).await {
			// Only a group read end to end counts as delivered.
			Ok(()) => {
				if established.is_none() {
					established = Some(Gauge::inc(&stats.subscriptions_established));
				}
				stats.groups_recv.fetch_add(1, Ordering::Relaxed);
				if let Some(number) = number {
					sequence.reached(number, true)?;
				}
			}
			// The relay failed this one group: `Error::Lagged` once we fall behind. One that
			// failed before its header named it is counted by the next group's gap instead.
			Err(err) => {
				if let Some(number) = number {
					sequence.reached(number, false)?;
				}
				tracing::debug!(start = group.start, ?number, %err, "group ended early");
				arrivals.lost("group");
			}
		}
	}
	Ok(())
}

/// Read one group to its end, counting every frame and sampling the keyframe header, whose
/// group number lands in `sequence`.
async fn read_group(
	group: &mut group::Consumer,
	arrivals: &mut Arrivals,
	learned_shape: &mut bool,
	sequence: &mut Option<u64>,
	stats: &Stats,
) -> moq_net::Result<()> {
	let mut first = true;
	while let Some(frame) = group.read_frame().await? {
		arrivals.frame(group.start);
		// The first frame of every group is the JSON keyframe. Parse it once to
		// learn the publisher's shape (we may be watching a peer, not ourselves).
		if first && let Ok(header) = serde_json::from_slice::<RecvHeader>(&frame.payload) {
			*sequence = Some(header.group);
			stats.latency(header.timestamp_ms);
			if !*learned_shape {
				tracing::debug!(
					fps = header.fps,
					frame_size = header.frame_size,
					group_size = header.group_size,
					"subscribed broadcast shape"
				);
				*learned_shape = true;
			}
		}
		first = false;
		stats.frame_recv(frame.payload.len());
	}
	Ok(())
}

/// The log target of [`Arrivals`], off by default: enable it with `RUST_LOG=moq_bench::arrivals=debug`.
const ARRIVALS: &str = "moq_bench::arrivals";

/// A gap between two frames of one subscription a viewer would see as a stall: six frames
/// at 60 fps.
const STALL: Duration = Duration::from_millis(100);

/// When one subscription's frames arrive, logged where a viewer would notice: how long it
/// waited for its first (`first frame`), every later gap past [`STALL`] (`frame gap`), and any
/// group it gave up or failed before its first frame (`lost before first frame`), which the
/// sequence count misses since it starts at the first delivered keyframe. The keyframe latency
/// samples miss a stall inside a group.
struct Arrivals {
	subscribed: kio::clock::Instant,
	last: Option<kio::clock::Instant>,
}

impl Arrivals {
	fn new() -> Self {
		Self {
			subscribed: kio::clock::now(),
			last: None,
		}
	}

	/// A gap or failed group: logged when no frame has arrived yet.
	fn lost(&self, what: &str) {
		if self.last.is_none() {
			tracing::debug!(target: ARRIVALS, what, "lost before first frame");
		}
	}

	fn frame(&mut self, group: u64) {
		let now = kio::clock::now();
		match self.last {
			None => {
				let ms = now.saturating_duration_since(self.subscribed).as_millis() as u64;
				tracing::debug!(target: ARRIVALS, ms, group, "first frame");
			}
			Some(last) => {
				let gap = now.saturating_duration_since(last);
				if gap > STALL {
					tracing::debug!(target: ARRIVALS, ms = gap.as_millis() as u64, group, "frame gap");
				}
			}
		}
		self.last = Some(now);
	}
}

/// Counts one subscription's lost groups from the numbers their keyframe headers carry.
///
/// The ordered read hands out groups in increasing order, so every number skipped
/// between two groups it reached was given up, as is a reached group that failed. The
/// first group reached sets the baseline: groups before the subscription's start are
/// not loss. A number that does not increase, as from a publisher that restarted its
/// count, sets a new baseline.
struct Sequence<'a> {
	stats: &'a Stats,
	/// The last group number reached, delivered or failed.
	last: Option<u64>,
}

impl<'a> Sequence<'a> {
	fn new(stats: &'a Stats) -> Self {
		Self { stats, last: None }
	}

	/// The ordered read reached group `number`, which was `delivered` end to end or failed.
	///
	/// Fails when a peer's numbers jump far enough to overflow the shared count, rather
	/// than wrap it and report less loss.
	fn reached(&mut self, number: u64, delivered: bool) -> anyhow::Result<()> {
		let skipped = match self.last {
			Some(last) if number > last => number - last - 1,
			_ => 0,
		};
		if skipped > 0 {
			tracing::debug!(last = ?self.last, number, "groups skipped");
		}
		// Grow the denominator first, so a snapshot that acquires `groups_lost` before
		// reading `groups_expected` never sees more lost than expected. Lost never exceeds
		// expected, so only expected can overflow.
		self.stats
			.groups_expected
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |expected| {
				expected.checked_add(skipped.checked_add(1)?)
			})
			.map_err(|_| anyhow::anyhow!("group number {number} overflows the expected count"))?;
		self.last = Some(number);
		self.stats
			.groups_lost
			.fetch_add(skipped + u64::from(!delivered), Ordering::Release);
		Ok(())
	}
}

/// Shared only while the producer lives; the connection keeps a weak handle.
/// Connecting and completing the first group may race, but count this broadcast once.
struct Published {
	stats: Arc<Stats>,
	established: AtomicBool,
}

impl Published {
	fn new(stats: Arc<Stats>) -> Arc<Self> {
		Arc::new(Self {
			stats,
			established: AtomicBool::new(false),
		})
	}
	fn establish(&self) {
		if !self.established.swap(true, Ordering::Relaxed) {
			self.stats.broadcasts_established.fetch_add(1, Ordering::Relaxed);
		}
	}
}

impl Drop for Published {
	fn drop(&mut self) {
		if *self.established.get_mut() {
			self.stats.broadcasts_established.fetch_sub(1, Ordering::Relaxed);
		}
	}
}

/// RAII counter: bumps a gauge on creation and restores it on drop, so a gauge
/// reflects live state even when the owning task is aborted.
struct Gauge<'a>(&'a AtomicU64);

impl<'a> Gauge<'a> {
	fn inc(counter: &'a AtomicU64) -> Self {
		counter.fetch_add(1, Ordering::Relaxed);
		Self(counter)
	}
}

impl Drop for Gauge<'_> {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::Relaxed);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use moq_net::frame::Frame;

	#[test]
	fn a_broadcast_is_established_once_and_its_gauge_drops_with_the_producer() {
		let stats = Arc::new(Stats::new(crate::stats::Targets {
			broadcasts: 1,
			..Default::default()
		}));
		let published = Published::new(stats.clone());
		assert!(!stats.ready());
		assert_eq!(stats.broadcasts_established.load(Ordering::Relaxed), 0);
		published.establish(); // connected
		published.establish(); // first group
		assert_eq!(stats.broadcasts_established.load(Ordering::Relaxed), 1);
		assert!(stats.ready());
		drop(published);
		assert_eq!(stats.broadcasts_established.load(Ordering::Relaxed), 0);
		assert!(stats.ready());
	}

	#[tokio::test]
	async fn a_subscription_is_established_only_after_a_complete_group() {
		tokio::time::pause();
		let stats = Arc::new(Stats::new(crate::stats::Targets {
			subscriptions: 1,
			..Default::default()
		}));
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();
		let task = {
			let stats = stats.clone();
			tokio::spawn(async move { drain(consumer, Duration::ZERO, &stats).await })
		};
		let failed = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::from_static(b"{}")))
			.unwrap();
		wait_for(&stats.frames_recv, 1).await;
		assert!(!stats.ready());
		assert_eq!(stats.subscriptions.load(Ordering::Relaxed), 1);
		assert_eq!(stats.subscriptions_established.load(Ordering::Relaxed), 0);
		failed.abort();
		let complete = track
			.append_group(Frame::new(
				moq_net::Timestamp::from_millis(1).unwrap(),
				Bytes::from_static(b"{}"),
			))
			.unwrap();
		wait_for(&stats.frames_recv, 2).await;
		assert!(!stats.ready());
		complete.finish().unwrap();
		wait_for(&stats.subscriptions_established, 1).await;
		assert!(stats.ready());
		let _track = track.finish().unwrap();
		task.await.unwrap().unwrap();
		assert_eq!(stats.subscriptions_established.load(Ordering::Relaxed), 0);
		assert!(stats.ready());
	}

	#[tokio::test]
	async fn an_idle_producer_counts_before_it_establishes() {
		tokio::time::pause();
		let stats = Arc::new(Stats::new(crate::stats::Targets {
			broadcasts: 1,
			..Default::default()
		}));
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let published = Published::new(stats.clone());
		let connection = Arc::downgrade(&published);
		let task = tokio::spawn(produce(0, "bench/test".into(), rolled(0, 0, 0), track, published));
		wait_for(&stats.broadcasts, 1).await;
		assert_eq!(stats.broadcasts_established.load(Ordering::Relaxed), 0);
		assert!(!stats.ready());
		connection.upgrade().unwrap().establish();
		assert_eq!(stats.broadcasts_established.load(Ordering::Relaxed), 1);
		assert!(stats.ready());
		task.abort();
		assert!(task.await.unwrap_err().is_cancelled());
		assert_eq!(stats.broadcasts.load(Ordering::Relaxed), 0);
		assert_eq!(stats.broadcasts_established.load(Ordering::Relaxed), 0);
		assert!(stats.ready());
	}

	/// Sweep connection count and the broadcast fan-out touched by connection establishment.
	#[test]
	#[ignore = "benchmark, run nightly"]
	#[expect(
		clippy::disallowed_methods,
		clippy::disallowed_types,
		reason = "the benchmark measures real establishment time"
	)]
	fn benchmark_readiness_establishment() {
		println!("connections,broadcasts_per_connection,elapsed_ns");
		for connections in [1, 16, 128] {
			for broadcasts in [1, 16, 128] {
				let count = connections * broadcasts;
				let stats = Arc::new(Stats::new(crate::stats::Targets {
					connections,
					broadcasts: count,
					subscriptions: 0,
				}));
				let publishers: Vec<_> = (0..connections)
					.map(|_| {
						(0..broadcasts)
							.map(|_| Published::new(stats.clone()))
							.collect::<Vec<_>>()
					})
					.collect();
				let weak: Vec<Vec<_>> = publishers
					.iter()
					.map(|connection| connection.iter().map(Arc::downgrade).collect())
					.collect();
				let start = std::time::Instant::now();
				for connection in &weak {
					stats.connections.fetch_add(1, Ordering::Relaxed);
					for published in connection.iter().filter_map(std::sync::Weak::upgrade) {
						published.establish();
					}
				}
				assert!(std::hint::black_box(stats.ready()));
				println!("{connections},{broadcasts},{}", start.elapsed().as_nanos());
				assert_eq!(stats.broadcasts_established.load(Ordering::Relaxed), count);
			}
		}
	}

	/// A millisecond track with no publisher max age, for tests that write timestamps and
	/// rely on the subscription's own delay rather than the authored zero default.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None)
	}

	/// A keyframe header numbering its group `group`.
	fn header(group: u64) -> Bytes {
		let header = serde_json::json!({
			"group": group,
			"fps": 1,
			"frame_size": 0,
			"group_size": 0,
			"timestamp_ms": 0,
		});
		Bytes::from(serde_json::to_vec(&header).unwrap())
	}

	async fn wait_for(counter: &AtomicU64, value: u64) {
		while counter.load(Ordering::Relaxed) < value {
			tokio::task::yield_now().await;
		}
	}

	fn rolled(fps: u64, frame_size: u64, group_size: u64) -> Rolled {
		Rolled {
			broadcasts: 1,
			subscribe: 0,
			fps,
			frame_size,
			group_size,
		}
	}

	fn replay() -> track::Subscription {
		track::Subscription::default().with_ranges([track::Range::ALL])
	}

	/// A produced group must start with the JSON keyframe describing the rolled
	/// parameters, followed by `group_size` zeroed payload frames.
	#[tokio::test]
	async fn produce_keyframe_then_zeroed_payload() {
		tokio::time::pause();

		let stats = Arc::new(Stats::default());
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();

		// 10fps (100ms/frame), 8-byte frames, 2 payload frames per group.
		let task = tokio::spawn(produce(
			7,
			"bench/test".into(),
			rolled(10, 8, 2),
			track,
			Published::new(stats.clone()),
		));

		// Advance past one full group (keyframe + 2 payload) into the next.
		tokio::time::advance(Duration::from_millis(350)).await;

		let mut sub = consumer
			.track(TRACK)
			.unwrap()
			.subscribe(replay())
			.await
			.unwrap()
			.ordered();
		let mut group = sub.next_group().await.unwrap().expect("a group");

		let keyframe = group.read_frame().await.unwrap().expect("keyframe");
		let header: serde_json::Value = serde_json::from_slice(&keyframe.payload).unwrap();
		assert_eq!(header["connection"], 7);
		assert_eq!(header["broadcast"], "bench/test");
		assert_eq!(header["group"], 0);
		assert_eq!(header["fps"], 10);
		assert_eq!(header["frame_size"], 8);
		assert_eq!(header["group_size"], 2);

		for _ in 0..2 {
			let payload = group.read_frame().await.unwrap().expect("payload").payload;
			assert_eq!(payload.len(), 8);
			assert!(payload.iter().all(|&b| b == 0));
		}

		assert!(stats.frames_sent.load(Ordering::Relaxed) >= 3);
		task.abort();
	}

	/// A new group's keyframe must start strictly after the previous group's final frame,
	/// not only after the previous group's start. When a high frame rate finishes group 0
	/// and opens group 1 in the same millisecond, flooring only against group 0's start
	/// collides with group 0's final frame and fails `append_group`.
	#[kio::test]
	async fn produce_next_group_starts_after_previous_group_last_frame() {
		let stats = Arc::new(Stats::default());
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();

		// 2000fps (0.5ms/frame) with 2 payload frames per group:
		// group 0 ticks at 0.0ms (0ms), 0.5ms (0ms), 1.0ms (1ms);
		// group 1 opens at 1.5ms (still 1ms on the millisecond clock).
		let producer = kio::clock::sim::spawn(produce(
			0,
			"bench/test".into(),
			rolled(2_000, 4, 2),
			track,
			Published::new(stats.clone()),
		));

		let mut sub = consumer
			.track(TRACK)
			.unwrap()
			.subscribe(replay())
			.await
			.unwrap()
			.ordered();

		let mut prev_last_ts = None;
		for expected_group in 0..4u64 {
			let mut group = sub.next_group().await.unwrap().expect("group");
			let keyframe = group.read_frame().await.unwrap().expect("keyframe");
			if let Some(prev) = prev_last_ts {
				assert!(
					keyframe.timestamp > prev,
					"group {expected_group} start ({:?}) must strictly exceed previous group's final frame ({prev:?})",
					keyframe.timestamp,
				);
			}
			let mut last_ts = keyframe.timestamp;
			let mut count = 1;
			while let Some(frame) = group.read_frame().await.unwrap() {
				assert!(frame.timestamp >= last_ts);
				last_ts = frame.timestamp;
				count += 1;
			}
			assert_eq!(count, 3, "keyframe plus two payload frames");
			prev_last_ts = Some(last_ts);
		}

		drop(producer);
	}

	/// Frames carry cadence timestamps, so one behind the clock for good reads as a slow relay.
	#[tokio::test]
	async fn produce_catches_up_after_a_stall() {
		tokio::time::pause();
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let mut consumer = broadcast.consume().track(TRACK).unwrap();
		let base = millis();
		let task = tokio::spawn(produce(
			0,
			"bench/test".into(),
			rolled(10, 4, 0),
			track,
			Published::new(Arc::default()),
		));
		tokio::task::yield_now().await;
		// One jump, so the producer misses every tick inside it.
		tokio::time::advance(Duration::from_secs(2)).await;
		kio::clock::sleep(Duration::from_millis(50)).await;
		assert_eq!(consumer.largest().await.unwrap().group, base + 2_000);
		task.abort();
	}

	/// `group_size = 0` is the documented edge case: each group is a lone keyframe.
	#[tokio::test]
	async fn produce_zero_group_size_is_keyframe_only() {
		tokio::time::pause();

		let stats = Arc::new(Stats::default());
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();

		let task = tokio::spawn(produce(
			0,
			"bench/test".into(),
			rolled(10, 4, 0),
			track,
			Published::new(stats.clone()),
		));
		tokio::time::advance(Duration::from_millis(250)).await;

		let mut sub = consumer
			.track(TRACK)
			.unwrap()
			.subscribe(replay())
			.await
			.unwrap()
			.ordered();
		let mut group = sub.next_group().await.unwrap().expect("a group");

		// Just the keyframe, then the group ends.
		assert!(group.read_frame().await.unwrap().is_some(), "keyframe");
		assert!(group.read_frame().await.unwrap().is_none(), "no payload frames");

		task.abort();
	}

	/// A lone-keyframe group (`group_size = 0`) must still cost `frame_size`
	/// bytes: the keyframe is padded via its `pad` field, and stays valid JSON.
	/// Without this, the chat presets' frame_size setting had no effect at all.
	#[tokio::test]
	async fn keyframe_padded_to_frame_size() {
		tokio::time::pause();

		let stats = Arc::new(Stats::default());
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();

		// 10fps, 300-byte messages, lone-keyframe groups (the chat shape).
		let task = tokio::spawn(produce(
			3,
			"bench/test".into(),
			rolled(10, 300, 0),
			track,
			Published::new(stats.clone()),
		));
		tokio::time::advance(Duration::from_millis(250)).await;

		let mut sub = consumer.track(TRACK).unwrap().subscribe(None).await.unwrap().ordered();
		let mut group = sub.next_group().await.unwrap().expect("a group");
		let keyframe = group.read_frame().await.unwrap().expect("keyframe").payload;

		assert_eq!(keyframe.len(), 300, "keyframe padded to the rolled frame size");
		let header: serde_json::Value = serde_json::from_slice(&keyframe).expect("padded keyframe is valid JSON");
		assert_eq!(header["frame_size"], 300);

		task.abort();
	}

	/// A frame size below the JSON header's own length is a floor, not an error:
	/// the keyframe goes out at its natural size and still parses. The chat
	/// presets stay above the floor so their configured sizes hold exactly.
	#[tokio::test]
	async fn keyframe_below_header_floor_is_unpadded() {
		tokio::time::pause();

		let stats = Arc::new(Stats::default());
		let broadcast = broadcast::Info::new().produce();
		let track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();

		// 50 bytes is well under the serialized header (roughly 170 bytes).
		let task = tokio::spawn(produce(
			3,
			"bench/test".into(),
			rolled(10, 50, 0),
			track,
			Published::new(stats.clone()),
		));
		tokio::time::advance(Duration::from_millis(250)).await;

		let mut sub = consumer.track(TRACK).unwrap().subscribe(None).await.unwrap().ordered();
		let mut group = sub.next_group().await.unwrap().expect("a group");
		let keyframe = group.read_frame().await.unwrap().expect("keyframe").payload;

		assert!(keyframe.len() > 50, "header is the floor; no truncation to fit");
		let header: serde_json::Value = serde_json::from_slice(&keyframe).expect("unpadded keyframe is valid JSON");
		assert_eq!(header["pad"], "");

		task.abort();
	}

	/// Discovery must skip broadcasts outside the bench namespace: a relay with
	/// stats publishing enabled announces `.stats/...` too, and a subscription
	/// slot burned on it is never retried, so a chat-shaped run (`subscribe = 1`)
	/// used to end up with zero working subscriptions.
	#[tokio::test]
	async fn subscribe_ignores_relay_internal_broadcasts() {
		tokio::time::pause();

		let stats = Arc::new(Stats::default());
		let origin = moq_tokio::origin::spawn();

		// The relay-internal broadcast: announced, but with no bench data track.
		let _internal = origin
			.route(".stats/node/host", moq_net::origin::RouteOptions::default())
			.unwrap();

		// Our own broadcast: in the namespace, but excluded via the `own` set
		// (paths relative to the namespace, matching the scoped announce consumer).
		let _previous = origin
			.route("bench/previous/0/0", moq_net::origin::RouteOptions::default())
			.unwrap();

		let _own = origin
			.route("bench/current/9/9", moq_net::origin::RouteOptions::default())
			.unwrap();
		let own = HashSet::from(["9/9".to_string()]);

		// One legitimate peer under the bench namespace with a single finished group.
		let peer = origin
			.route("bench/current/0/0", moq_net::origin::RouteOptions::default())
			.unwrap();
		let track = peer.broadcast().create_track(TRACK, timed()).unwrap();
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::from_static(b"{}")))
			.unwrap();
		group.finish().unwrap();
		let _track = track.finish().unwrap();

		let announced = discover(&origin, "bench/current");
		subscribe(announced, own, 1, Duration::ZERO, Duration::ZERO, stats.clone())
			.await
			.unwrap();

		// The one wanted slot went to the peer, not `.stats` and not our own.
		assert_eq!(stats.frames_recv.load(Ordering::Relaxed), 1);
		assert_eq!(stats.groups_recv.load(Ordering::Relaxed), 1);
	}

	#[tokio::test]
	async fn named_subscription_waits_for_the_exact_broadcast() {
		let stats = Arc::new(Stats::default());
		let origin = moq_tokio::origin::spawn();
		let consume = origin.consume();
		let task = tokio::spawn(subscribe_named(
			consume,
			"bench/run/chat".into(),
			Duration::ZERO,
			stats.clone(),
		));

		let broadcast = origin
			.route("bench/run/chat", moq_net::origin::RouteOptions::default())
			.unwrap();
		let track = broadcast.broadcast().create_track(TRACK, timed()).unwrap();
		tokio::task::yield_now().await;
		let header = serde_json::json!({
			"fps": 1,
			"frame_size": 200,
			"group_size": 0,
			"timestamp_ms": 0,
		});
		let group = track
			.append_group(Frame::new(
				moq_net::Timestamp::ZERO,
				serde_json::to_vec(&header).unwrap(),
			))
			.unwrap();
		group.finish().unwrap();
		let _track = track.finish().unwrap();

		task.await.unwrap().unwrap();
		assert_eq!(stats.groups_recv.load(Ordering::Relaxed), 1);
		broadcast.broadcast().close();
	}

	/// The relay fails a group it gave up on (`Error::Lagged` once a subscriber
	/// falls behind). That ends the group, not the subscription: the drain must
	/// keep consuming later groups, and charge the failed one as a gap. Treating
	/// it as terminal shrank the offered load as a run went on, so the relay was
	/// measured under fewer subscribers than it was asked to serve.
	#[tokio::test(start_paused = true)]
	async fn drain_survives_a_failed_group() {
		// Group `n` starts at `n` milliseconds.
		fn write_group(track: &mut track::Producer, n: u64) {
			let group = track
				.append_group(Frame::new(moq_net::Timestamp::from_millis(n).unwrap(), header(n)))
				.unwrap();
			group.finish().unwrap();
		}

		let stats = Arc::new(Stats::default());
		let broadcast = broadcast::Info::new().produce();
		let mut track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();

		// Group 0 lands intact.
		write_group(&mut track, 0);

		let task = {
			let stats = stats.clone();
			tokio::spawn(async move { drain(consumer, Duration::ZERO, &stats).await })
		};
		// A zero max delay starts at the live frontier. Let the drain consume
		// group 0 before opening group 1, or the task may subscribe to group 1
		// and the frame count can never reach two.
		wait_for(&stats.frames_recv, 1).await;

		// Group 1 opens and is picked up by the drain, then the relay gives up on it.
		// Aborting a group nobody is reading drops its cached frames, so wait for the
		// drain to be parked inside it before failing it.
		let group = track
			.append_group(Frame::new(moq_net::Timestamp::from_millis(1).unwrap(), header(1)))
			.unwrap();
		wait_for(&stats.frames_recv, 2).await;
		group.abort();

		// Groups 2 and 3 land intact, then the publisher is done.
		write_group(&mut track, 2);
		wait_for(&stats.groups_recv, 2).await;
		write_group(&mut track, 3);
		wait_for(&stats.groups_recv, 3).await;
		let _track = track.finish().unwrap();
		broadcast.close();

		task.await
			.unwrap()
			.expect("a failed group must not end the subscription");

		assert_eq!(stats.groups_recv.load(Ordering::Relaxed), 3, "the three intact groups");
		assert_eq!(lost(&stats), 1, "the failed group counts as a gap");
	}

	/// Drain a group that a newer one overtook, then report the groups lost and expected.
	///
	/// The drain is parked in group 0 while groups 1 and 2 are written, so when it
	/// asks for the next group, group 1 already trails group 2 by 500ms of media
	/// time. Timestamps are explicit, so no wall clock is involved.
	async fn lost_to_an_overtaken_group(max_delay: Duration) -> (u64, u64) {
		// Group `n` starts at its first frame, which carries the header numbering it.
		fn write_group(track: &mut track::Producer, n: u64, millis: &[u64]) {
			let mut group = track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(millis[0]).unwrap(),
					header(n),
				))
				.unwrap();
			for &millis in &millis[1..] {
				let at = moq_net::Timestamp::from_millis(millis).unwrap();
				group.write_frame(Frame::new(at, Bytes::from_static(b"{}"))).unwrap();
			}
			group.finish().unwrap();
		}

		let stats = Arc::new(Stats::default());
		let broadcast = broadcast::Info::new().produce();
		let mut track = broadcast.create_track(TRACK, timed()).unwrap();
		let consumer = broadcast.consume();

		let task = {
			let stats = stats.clone();
			tokio::spawn(async move { drain(consumer, max_delay, &stats).await })
		};

		let first = track
			.append_group(Frame::new(moq_net::Timestamp::from_millis(1_000).unwrap(), header(0)))
			.unwrap();
		wait_for(&stats.frames_recv, 1).await;

		write_group(&mut track, 1, &[1_100]);
		write_group(&mut track, 2, &[1_500, 1_600]);
		first.finish().unwrap();
		wait_for(&stats.groups_recv, 2).await;

		// A last group, then the track's end settles every group.
		write_group(&mut track, 3, &[2_000]);
		let _track = track.finish().unwrap();
		broadcast.close();

		task.await.unwrap().unwrap();
		(lost(&stats), stats.groups_expected.load(Ordering::Relaxed))
	}

	/// A player waits out a late group within its budget. A zero budget skips group 1
	/// as soon as group 2 is ahead of it, which charged short groups as loss that no
	/// player would see.
	#[tokio::test(start_paused = true)]
	async fn drain_waits_for_a_late_group_within_max_delay() {
		assert_eq!(lost_to_an_overtaken_group(Duration::from_secs(2)).await, (0, 4));
		assert_eq!(lost_to_an_overtaken_group(Duration::ZERO).await, (1, 4));
	}

	/// Subscription targets must be picked at random from the announced stream.
	/// Announcements replay in deterministic path order, so a first-come pick
	/// put every subscriber on the same first rooms and turned the 1:N presets
	/// into hotspots on one or two broadcasts.
	#[test]
	fn reservoir_spreads_selections() {
		let mut distinct = HashSet::new();
		for _ in 0..64 {
			let mut pool = Vec::new();
			for item in 0..8 {
				reservoir_push(&mut pool, 1, item + 1, item);
			}
			distinct.insert(pool[0]);
		}
		// First-come always yields element 0. Randomness missing this over 64
		// draws from 8 elements has probability (1/8)^63, i.e. never.
		assert!(distinct.len() > 1, "selection must not be deterministic");

		// Fewer eligible items than want: everything survives.
		let mut pool = Vec::new();
		reservoir_push(&mut pool, 5, 1, 1);
		reservoir_push(&mut pool, 5, 2, 2);
		assert_eq!(pool, vec![1, 2]);
	}

	fn lost(stats: &Stats) -> u64 {
		stats.groups_lost.load(Ordering::Relaxed)
	}

	fn expected(stats: &Stats) -> u64 {
		stats.groups_expected.load(Ordering::Relaxed)
	}

	/// Numbers skipped between groups reached are lost; the first group reached is the baseline.
	#[test]
	fn sequence_counts_skipped_numbers() {
		let stats = Stats::default();
		let mut sequence = Sequence::new(&stats);
		for number in [10, 11, 14, 15] {
			sequence.reached(number, true).unwrap();
		}
		assert_eq!((lost(&stats), expected(&stats)), (2, 6));
	}

	/// A failed group is lost, and the groups after it count from it, so it is counted once.
	#[test]
	fn sequence_counts_a_failed_group_once() {
		let stats = Stats::default();
		let mut sequence = Sequence::new(&stats);
		sequence.reached(0, false).unwrap();
		assert_eq!((lost(&stats), expected(&stats)), (1, 1));
		sequence.reached(1, true).unwrap();
		sequence.reached(2, false).unwrap();
		sequence.reached(4, true).unwrap();
		assert_eq!((lost(&stats), expected(&stats)), (3, 5));
	}

	/// A number that does not increase starts a new baseline rather than counting backwards.
	#[test]
	fn sequence_rebases_on_a_restarted_count() {
		let stats = Stats::default();
		let mut sequence = Sequence::new(&stats);
		for number in [7, 8, 0, 1, 3] {
			sequence.reached(number, true).unwrap();
		}
		assert_eq!((lost(&stats), expected(&stats)), (1, 6));
	}

	/// A jump that would overflow the shared count fails and counts nothing, instead of wrapping.
	#[test]
	fn sequence_refuses_an_overflowing_jump() {
		let stats = Stats::default();
		let mut sequence = Sequence::new(&stats);
		sequence.reached(0, true).unwrap();
		assert!(sequence.reached(u64::MAX, true).is_err());
		assert_eq!((lost(&stats), expected(&stats)), (0, 1));
	}
}
