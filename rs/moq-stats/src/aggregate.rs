//! The aggregating half: fold every node's stats broadcast into one view.
//!
//! A single-broadcast [`Consumer`](crate::Consumer) reads one
//! `<prefix>/node/<node>` broadcast. This reader watches an origin's announce
//! stream for *every* node broadcast and folds their cumulative counters into
//! one merged frame per track, so a downstream sees a project's whole live
//! traffic as if it came from a single node.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use kio::clock::Instant;
use kio::{Pending, Waiter};
use moq_net::stats::{Presence, Traffic};
use moq_net::{Identity, Path, Timestamp, broadcast, origin};

use crate::{
	Announced, Bucket, BucketFrame, Epoch, Prefix, PrefixFrame, PresenceFrame, Result, TOTALS_TRACK, Totals,
	TotalsFrame, Usage, parse_bucket_track, parse_node_path, prefix_track, presence_track,
};

/// Configuration for an [`Consumer`]. Construct with [`Config::new`] and chain
/// the `with_*` setters.
///
/// The `prefix` must match the producing side's
/// [`produce::Config`](crate::produce::Config): it is how announced paths are
/// recognized as node broadcasts and filtered from sibling categories under the
/// same prefix.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
	/// Top-level path stats are published under (default `.stats`). Must match
	/// the producer's prefix.
	pub prefix: Path,
	/// How long a departed node's traffic waits for its path to return before
	/// folding into the retired total (default 10 minutes). A return within it
	/// under the same identity, or a minted one after a minted one with its
	/// counters intact, resumes the node's own counters; a return after it with counters intact counts its
	/// earlier traffic twice, so size this above reconnect times.
	pub grace: Duration,
}

impl Config {
	/// A config with default settings: the `.stats` prefix.
	pub fn new() -> Self {
		Self::default()
	}

	/// Override the top-level prefix (default `.stats`). Must match the producer.
	pub fn with_prefix(mut self, prefix: impl Into<Path>) -> Self {
		self.prefix = prefix.into();
		self
	}

	/// Override how long a departed node waits to return (default 10 minutes).
	pub fn with_grace(mut self, grace: Duration) -> Self {
		self.grace = grace;
		self
	}
}

impl Default for Config {
	fn default() -> Self {
		Self {
			prefix: Path::from_static(".stats"),
			// Well above reconnect times; a longer grace only costs memory.
			grace: Duration::from_secs(600),
		}
	}
}

/// Folds every node's stats broadcast into one merged view.
///
/// Hand it an [`origin::Consumer`] that sees the node broadcasts (e.g. scoped
/// to `.stats`); each [`Self::totals`] / [`Self::bucket`] / [`Self::presence`]
/// / [`Self::prefix`] call opens its own announce cursor and subscribes to that
/// track on every node broadcast, summing the cumulative counters per key, so
/// the merged track has the same format as one node's. A bucket's track is
/// read only while the node's track listing lists it, so it needs a hop that
/// carries listings (moq-lite 07, or moq-transport draft 18 and later).
///
/// Every contribution is sticky: a node dropping out (its broadcast
/// unannounces or its reader ends) keeps its last contribution with its open
/// pairs (announces, subscriptions, sessions) closed, so a relay that returns
/// within [`Config::grace`] with its counters intact never looks like new
/// traffic. After the grace, a departed node's contribution folds into one
/// retired total and the node is forgotten, so memory follows live nodes and
/// the keys ever reported, not every node ever seen. Each route identity is its
/// own node: a restarted producer announces a new identity whose counters add to
/// the old one's kept contribution instead of regressing it, and a bucket
/// track's new [`BucketFrame::epoch`] adds to the old epoch's counters the same
/// way. A reader stays pinned to its broadcast identity, so a
/// replacement never feeds it. A wire that carries no identity has its relay
/// mint one per announcement. A minted identity following a minted one at the
/// same path, while the departed one is still within [`Config::grace`], takes
/// over its entry, and its first frame decides: counters that continue are the
/// same node reached anew, while a new bucket epoch or a counter going down is
/// a restart whose new counters add to the old ones.
///
/// A bucket's per-label sessions are the exception: they are a gauge, so a
/// departed node stops counting them immediately.
///
/// The totals, presence, and prefix counters never regress: a node's counter
/// going down is that node resetting (a presence or prefix track held again
/// from zero), so its previous
/// readout is kept as a baseline the new one adds to. A prefix's children are
/// the exception: they sum the live nodes' current children, so a child leaves
/// the merged map with the last node carrying it while its tail stays in the
/// rollup. A node that resumes after its departure closed its open pairs
/// reopens them as new starts rather than lowering their ends. A bucket's
/// per-path traffic also reopens pairs when a node resumes without regressing,
/// but keeps the reset contract of a single node: a new counter epoch on a
/// node it keeps reading regresses the merged counter. A minted node that
/// returns within the grace from a restart is the exception: its first frame
/// folds the earlier run into the rollup, as an expired grace would.
pub struct Consumer {
	origin: origin::Consumer,
	config: Config,
}

impl Consumer {
	/// Wrap an origin consumer. `config`'s `prefix` must match the producing
	/// side.
	///
	/// Returns [`Error::ZeroGrace`](crate::Error::ZeroGrace) if `config.grace` is zero: a
	/// returning node's counters would be folded into the total and then added again.
	pub fn new(origin: origin::Consumer, config: Config) -> crate::Result<Self> {
		if config.grace.is_zero() {
			return Err(crate::Error::ZeroGrace);
		}
		Ok(Self { origin, config })
	}

	/// A merged reader over the node-wide totals track, folding every node
	/// broadcast. Nodes are subscribed lazily as they announce, so this returns
	/// without a handshake.
	pub fn totals(&self) -> TotalsConsumer {
		TotalsConsumer {
			inner: self.merged(TOTALS_TRACK.to_string()),
		}
	}

	/// A merged reader over bucket `bucket`'s track on every node broadcast that
	/// lists it; see [`Self::totals`].
	pub fn bucket(&self, bucket: impl Into<Path>) -> BucketConsumer {
		BucketConsumer {
			// Each counter run is its own track, found through the listing.
			inner: self.merged(bucket.into().as_str().to_string()),
		}
	}

	/// A merged reader over `label`'s presence track, holding it on every
	/// node broadcast; see [`Self::totals`].
	pub fn presence(&self, label: impl Into<Path>) -> PresenceConsumer {
		PresenceConsumer {
			inner: self.merged(presence_track(label)),
		}
	}

	/// A merged reader over broadcast prefix `path`'s track, holding it on
	/// every node broadcast; see [`Self::totals`].
	pub fn prefix(&self, path: impl Into<Path>) -> PrefixConsumer {
		PrefixConsumer {
			inner: self.merged(prefix_track(path)),
		}
	}

	fn merged<S: Shape>(&self, name: String) -> Merged<S> {
		Merged::new(self.origin.clone(), &self.config, name)
	}
}

/// A merged reader over the totals track across every node. Yields the latest
/// merged [`TotalsFrame`]; a slow reader collapses intermediate frames, which
/// is safe because the counters are cumulative.
pub struct TotalsConsumer {
	inner: Merged<Keyed<Totals>>,
}

impl TotalsConsumer {
	/// The next merged frame, or `None` once the announce stream ends (the
	/// source origin went away).
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &Waiter) -> Poll<Result<Option<TotalsFrame>>> {
		self.inner.poll_next(waiter)
	}
}

/// A merged reader over one bucket's track across every node; see
/// [`TotalsConsumer`].
pub struct BucketConsumer {
	inner: Merged<Bucketed>,
}

impl BucketConsumer {
	/// The next merged frame, each tier's [`Bucket`] keyed by tier label as in
	/// [`BucketFrame::tiers`], or `None` once the announce stream ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &Waiter) -> Poll<Result<Option<BTreeMap<String, Bucket>>>> {
		self.inner.poll_next(waiter)
	}
}

/// A merged reader over one label's presence track across every node; see
/// [`TotalsConsumer`].
pub struct PresenceConsumer {
	inner: Merged<Keyed<Presence>>,
}

impl PresenceConsumer {
	/// The next merged frame, or `None` once the announce stream ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &Waiter) -> Poll<Result<Option<PresenceFrame>>> {
		self.inner.poll_next(waiter)
	}
}

/// A merged reader over one broadcast prefix's track across every node; see
/// [`TotalsConsumer`].
pub struct PrefixConsumer {
	inner: Merged<Keyed<Prefix>>,
}

impl PrefixConsumer {
	/// The next merged frame, or `None` once the announce stream ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &Waiter) -> Poll<Result<Option<PrefixFrame>>> {
		self.inner.poll_next(waiter)
	}
}

/// A per-key cumulative counter that folds across nodes.
trait Mergeable: serde::de::DeserializeOwned + Default + Clone + PartialEq + 'static {
	/// Whether a node's last contribution survives its departure, with its
	/// open pairs closed. Only the sessions gauge drops it instead.
	const STICKY: bool = true;

	/// Whether a node's counter going down, or a key leaving its frame, means
	/// that node reset, so its previous readout becomes a baseline. A per-path
	/// map drops keys and restarts counters as entries end, so it does not.
	const RESETS: bool;

	/// Fold `other` into `acc`.
	fn merge(acc: &mut Self, other: Self);

	/// Close every open counter pair, so a departed node stops reporting live
	/// state while its cumulative counters stay.
	fn retire(self) -> Self;

	/// The pairs [`Self::retire`] closes that `next` has not since ended, as
	/// that many starts and ends and nothing else. Added to a node that resumes
	/// with `next` after a departure, so those pairs reopen as new starts
	/// instead of their ends going back down.
	fn reopen(self, next: &Self) -> Self;

	/// Whether any counter in `self` is below `prev`.
	fn regressed(&self, prev: &Self) -> bool;
}

/// Close an open started/ended pair.
fn close(started: u64, ended: &mut u64) {
	*ended = (*ended).max(started);
}

/// Set a pair to as many starts and ends as `next_ended` falls short of the
/// closed pair's `started`.
fn reopen(started: u64, next_ended: u64, into_started: &mut u64, into_ended: &mut u64) {
	let open = started.saturating_sub(next_ended);
	*into_started = open;
	*into_ended = open;
}

impl Mergeable for Traffic {
	const RESETS: bool = false;

	fn merge(acc: &mut Self, other: Self) {
		acc.add(other);
	}

	/// A departed relay can no longer carry its broadcasts or subscriptions,
	/// so the merged view must not keep counting them as live.
	fn retire(mut self) -> Self {
		close(self.announces_started, &mut self.announces_ended);
		close(self.broadcasts_started, &mut self.broadcasts_ended);
		close(self.subscriptions_started, &mut self.subscriptions_ended);
		self
	}

	fn reopen(self, next: &Self) -> Self {
		let mut open = Self::default();
		reopen(
			self.announces_started,
			next.announces_ended,
			&mut open.announces_started,
			&mut open.announces_ended,
		);
		reopen(
			self.broadcasts_started,
			next.broadcasts_ended,
			&mut open.broadcasts_started,
			&mut open.broadcasts_ended,
		);
		reopen(
			self.subscriptions_started,
			next.subscriptions_ended,
			&mut open.subscriptions_started,
			&mut open.subscriptions_ended,
		);
		open
	}

	fn regressed(&self, prev: &Self) -> bool {
		self.announces_started < prev.announces_started
			|| self.announces_ended < prev.announces_ended
			|| self.announced_bytes < prev.announced_bytes
			|| self.broadcasts_started < prev.broadcasts_started
			|| self.broadcasts_ended < prev.broadcasts_ended
			|| self.subscriptions_started < prev.subscriptions_started
			|| self.subscriptions_ended < prev.subscriptions_ended
			|| self.fetches < prev.fetches
			|| self.bytes < prev.bytes
			|| self.frames < prev.frames
			|| self.groups < prev.groups
			|| self.datagrams < prev.datagrams
			|| self.inflated < prev.inflated
			|| self.stale.bytes < prev.stale.bytes
			|| self.stale.frames < prev.stale.frames
			|| self.stale.groups < prev.stale.groups
			|| self.dropped.bytes < prev.dropped.bytes
			|| self.dropped.frames < prev.dropped.frames
			|| self.dropped.groups < prev.dropped.groups
			|| self.dropped.datagrams < prev.dropped.datagrams
			|| self
				.lag
				.buckets()
				.iter()
				.zip(prev.lag.buckets())
				.any(|(now, prev)| now < prev)
			|| self.timestamp_regressions < prev.timestamp_regressions
			|| self.stalls < prev.stalls
			|| self
				.drift
				.buckets()
				.iter()
				.zip(prev.drift.buckets())
				.any(|(now, prev)| now < prev)
	}
}

impl Mergeable for Presence {
	const RESETS: bool = true;

	fn merge(acc: &mut Self, other: Self) {
		acc.add(other);
	}

	/// A departed relay's sessions are gone.
	fn retire(mut self) -> Self {
		close(self.sessions_started, &mut self.sessions_ended);
		self.subscribers = Some(0);
		self
	}

	fn reopen(self, next: &Self) -> Self {
		let mut open = Self::default();
		reopen(
			self.sessions_started,
			next.sessions_ended,
			&mut open.sessions_started,
			&mut open.sessions_ended,
		);
		open
	}

	fn regressed(&self, prev: &Self) -> bool {
		self.wire_tx < prev.wire_tx
			|| self.wire_rx < prev.wire_rx
			|| self.credit_stalls < prev.credit_stalls
			|| self.credit_stalled_us < prev.credit_stalled_us
			|| self.credit_held_readers_us < prev.credit_held_readers_us
			|| self.credit_held_evicted_us < prev.credit_held_evicted_us
			|| self.wire_lost < prev.wire_lost
			|| self.cwnd_blocked_us < prev.cwnd_blocked_us
			|| self.pacing_blocked_us < prev.pacing_blocked_us
			|| self.sessions_refused.regressed(&prev.sessions_refused)
			|| self.sessions_failed.regressed(&prev.sessions_failed)
			|| self.requests < prev.requests
			|| self.sessions_started < prev.sessions_started
			|| self.sessions_ended < prev.sessions_ended
			|| self.sent_bytes < prev.sent_bytes
			|| self.received_bytes < prev.received_bytes
			// Lost to a node without it is no reset: the merged readout only stops knowing it.
			|| matches!((self.transmitted_bytes, prev.transmitted_bytes), (Some(now), Some(before)) if now < before)
			|| self.announces_peak < prev.announces_peak
			|| self.subscriptions_peak < prev.subscriptions_peak
			|| self.routes.regressed(&prev.routes)
	}
}

/// One label's sessions on a bucket track, merged as a gauge: a departed
/// node's contribution leaves at once rather than staying with its pairs
/// closed, and a label leaving a node's frame is not a reset.
#[derive(Debug, Default, Clone, Copy, PartialEq, serde::Deserialize)]
#[serde(transparent)]
struct Gauge(Presence);

impl Mergeable for Gauge {
	const STICKY: bool = false;
	const RESETS: bool = false;

	fn merge(acc: &mut Self, other: Self) {
		acc.0.add(other.0);
	}

	fn retire(self) -> Self {
		Self(self.0.retire())
	}

	fn reopen(self, next: &Self) -> Self {
		Self(self.0.reopen(&next.0))
	}

	fn regressed(&self, prev: &Self) -> bool {
		self.0.regressed(&prev.0)
	}
}

impl Mergeable for Totals {
	const RESETS: bool = true;

	fn merge(acc: &mut Self, other: Self) {
		acc.add(other);
	}

	fn retire(mut self) -> Self {
		self.publisher = self.publisher.retire();
		self.subscriber = self.subscriber.retire();
		self.sessions = self.sessions.retire();
		self
	}

	fn reopen(self, next: &Self) -> Self {
		Self {
			publisher: self.publisher.reopen(&next.publisher),
			subscriber: self.subscriber.reopen(&next.subscriber),
			sessions: self.sessions.reopen(&next.sessions),
		}
	}

	fn regressed(&self, prev: &Self) -> bool {
		self.publisher.regressed(&prev.publisher)
			|| self.subscriber.regressed(&prev.subscriber)
			|| self.sessions.regressed(&prev.sessions)
	}
}

/// One broadcast path's traffic on a bucket track. Like any per-path entry, a
/// path leaves the frame and restarts its counters when its entry ends, which
/// is not a reset.
impl Mergeable for Usage {
	const RESETS: bool = false;

	fn merge(acc: &mut Self, other: Self) {
		acc.add(other);
	}

	/// A departed node holds nothing announced.
	fn retire(self) -> Self {
		Self {
			publisher: self.publisher.retire(),
			subscriber: self.subscriber.retire(),
			announced: Announced::default(),
		}
	}

	fn reopen(self, next: &Self) -> Self {
		Self {
			publisher: self.publisher.reopen(&next.publisher),
			subscriber: self.subscriber.reopen(&next.subscriber),
			announced: Announced::default(),
		}
	}

	fn regressed(&self, prev: &Self) -> bool {
		self.publisher.regressed(&prev.publisher) || self.subscriber.regressed(&prev.subscriber)
	}
}

impl Mergeable for Prefix {
	const RESETS: bool = true;

	fn merge(acc: &mut Self, other: Self) {
		acc.publisher.add(other.publisher);
		acc.subscriber.add(other.subscriber);
		acc.own.add(other.own);
		for (segment, child) in other.children {
			acc.children.entry(segment).or_default().add(child);
		}
	}

	/// A departed node's children leave the map; their tails stay in the rollup.
	fn retire(self) -> Self {
		Self {
			publisher: self.publisher.retire(),
			subscriber: self.subscriber.retire(),
			own: self.own.retire(),
			children: BTreeMap::new(),
		}
	}

	fn reopen(self, next: &Self) -> Self {
		Self {
			publisher: self.publisher.reopen(&next.publisher),
			subscriber: self.subscriber.reopen(&next.subscriber),
			own: self.own.reopen(&next.own),
			children: BTreeMap::new(),
		}
	}

	/// Children are left out: one leaving or returning lower is not a reset.
	fn regressed(&self, prev: &Self) -> bool {
		self.publisher.regressed(&prev.publisher)
			|| self.subscriber.regressed(&prev.subscriber)
			|| self.own.regressed(&prev.own)
	}
}

/// What one node contributes to a merged track, rebuilt from each frame it
/// reads.
trait Shape: Default {
	/// One frame off the track.
	type Frame: serde::de::DeserializeOwned + 'static;
	/// The merged frame.
	type Merged: Default + Clone;
	/// Whether the track is read only while the node's broadcast lists it, so
	/// a reader waits for its next listing instead of re-resolving. A listed
	/// shape's name is the bucket it reads, under whichever run's track is listed.
	const LISTED: bool;

	/// Take a fresh frame.
	fn observe(&mut self, frame: Self::Frame);

	/// The node stopped reading: keep what is sticky with its open pairs
	/// closed. Returns whether the contribution changed.
	fn depart(&mut self) -> bool;

	/// Add this contribution to `acc`.
	fn contribute(&self, acc: &mut Self::Merged);

	/// Forget the contribution, once it has folded into the retired total.
	fn clear(&mut self);

	/// Whether `frame` comes from a restarted producer rather than the one this
	/// contribution was read from.
	fn restarted(&self, frame: &Self::Frame) -> bool;
}

/// One node's fold of a keyed frame of [`Mergeable`] values.
struct Keyed<V, K = String> {
	/// Previous reset readouts with closed pairs, plus starts and ends added
	/// when stale pairs reopen. Traffic discards its additions on a reset.
	base: BTreeMap<K, V>,
	/// The last frame the node produced, as read.
	last: Option<BTreeMap<K, V>>,
	/// Whether `last` is from a reader that has since ended, so its open pairs
	/// count as closed until a fresh frame arrives.
	stale: bool,
}

impl<V, K> Default for Keyed<V, K> {
	fn default() -> Self {
		Self {
			base: BTreeMap::new(),
			last: None,
			stale: false,
		}
	}
}

impl<V: Mergeable, K: Ord + Clone> Keyed<V, K> {
	/// Take a fresh frame. A resume reopens the closed pairs still open as new
	/// starts. On a reset (`reset` for every key, or a counter going down),
	/// totals and presence keep the closed readout as a baseline, while
	/// per-path traffic discards its additions to preserve per-path resets.
	fn update(&mut self, frame: BTreeMap<K, V>, reset: bool) {
		if (reset || V::RESETS || self.stale || !self.base.is_empty())
			&& let Some(last) = self.last.take()
		{
			for (key, prev) in last {
				let base = match frame.get(&key) {
					Some(next) if !reset && !next.regressed(&prev) => match self.stale {
						true => prev.reopen(next),
						false => continue,
					},
					_ if V::RESETS => prev.retire(),
					_ => {
						self.base.remove(&key);
						continue;
					}
				};
				if V::RESETS || base != V::default() {
					V::merge(self.base.entry(key).or_default(), base);
				}
			}
		}
		self.last = Some(frame);
		self.stale = false;
	}

	/// Keep the last frame with its open pairs closed, or drop it for a
	/// gauge. Returns whether the contribution changed.
	fn leave(&mut self) -> bool {
		if !V::STICKY {
			return self.last.take().is_some_and(|last| !last.is_empty());
		}
		if self.stale {
			return false;
		}
		self.stale = true;
		self.last
			.iter()
			.flatten()
			.any(|(_, value)| value.clone().retire() != *value)
	}

	/// Hand each key's contribution to `f`.
	fn each(&self, mut f: impl FnMut(&K, V)) {
		for (key, value) in &self.base {
			f(key, value.clone());
		}
		for (key, value) in self.last.iter().flatten() {
			f(
				key,
				match self.stale {
					true => value.clone().retire(),
					false => value.clone(),
				},
			);
		}
	}

	fn forget(&mut self) {
		self.base.clear();
		self.last = None;
	}

	/// Whether any counter in `frame` went down from the last one read.
	fn regressed(&self, frame: &BTreeMap<K, V>) -> bool {
		self.last
			.iter()
			.flatten()
			.any(|(key, prev)| frame.get(key).is_some_and(|next| next.regressed(prev)))
	}
}

impl<V: Mergeable> Shape for Keyed<V> {
	type Frame = BTreeMap<String, V>;
	type Merged = BTreeMap<String, V>;
	const LISTED: bool = false;

	fn observe(&mut self, frame: Self::Frame) {
		self.update(frame, false);
	}

	fn depart(&mut self) -> bool {
		self.leave()
	}

	fn contribute(&self, acc: &mut Self::Merged) {
		self.each(|key, value| V::merge(acc.entry(key.clone()).or_default(), value));
	}

	fn clear(&mut self) {
		self.forget();
	}

	fn restarted(&self, frame: &Self::Frame) -> bool {
		self.regressed(frame)
	}
}

/// One node's fold of a bucket track: the tiers' totals, each `(tier, path)`'s
/// traffic, and each `(tier, label)`'s sessions.
#[derive(Default)]
struct Bucketed {
	/// The bucket counter epoch the last frame came from.
	epoch: Option<Epoch>,
	totals: Keyed<Totals>,
	paths: Keyed<Usage, (String, String)>,
	labels: Keyed<Gauge, (String, String)>,
}

impl Shape for Bucketed {
	type Frame = BucketFrame;
	type Merged = BTreeMap<String, Bucket>;
	const LISTED: bool = true;

	fn observe(&mut self, frame: BucketFrame) {
		// A new epoch counts from zero, whatever its counters read by the time
		// this reader sees them.
		let reset = self.epoch.as_ref().is_some_and(|epoch| *epoch != frame.epoch);
		self.epoch = Some(frame.epoch);
		let mut totals = BTreeMap::new();
		let mut paths = BTreeMap::new();
		let mut labels = BTreeMap::new();
		for (tier, bucket) in frame.tiers {
			for (path, usage) in bucket.paths {
				paths.insert((tier.clone(), path), usage);
			}
			for (label, presence) in bucket.labels {
				labels.insert((tier.clone(), label), Gauge(presence));
			}
			totals.insert(
				tier,
				Totals {
					publisher: bucket.publisher,
					subscriber: bucket.subscriber,
					sessions: bucket.sessions,
				},
			);
		}
		self.totals.update(totals, reset);
		self.paths.update(paths, reset);
		self.labels.update(labels, reset);
	}

	fn depart(&mut self) -> bool {
		self.totals.leave() | self.paths.leave() | self.labels.leave()
	}

	fn contribute(&self, acc: &mut Self::Merged) {
		self.totals.each(|tier, totals| {
			let bucket = acc.entry(tier.clone()).or_default();
			bucket.publisher.add(totals.publisher);
			bucket.subscriber.add(totals.subscriber);
			bucket.sessions.add(totals.sessions);
		});
		self.paths.each(|(tier, path), usage| {
			let bucket = acc.entry(tier.clone()).or_default();
			bucket.paths.entry(path.clone()).or_default().add(usage);
		});
		self.labels.each(|(tier, label), gauge| {
			let bucket = acc.entry(tier.clone()).or_default();
			bucket.labels.entry(label.clone()).or_default().add(gauge.0);
		});
	}

	fn clear(&mut self) {
		self.epoch = None;
		self.totals.forget();
		self.paths.forget();
		self.labels.forget();
	}

	/// A restarted node mints a new epoch for every bucket track.
	fn restarted(&self, frame: &BucketFrame) -> bool {
		self.epoch.as_ref().is_some_and(|epoch| *epoch != frame.epoch)
	}
}

/// One node's subscription to the merged track.
enum Reader<F> {
	/// Resolving the identity while owning discovery and retrying route churn.
	Resolving(Box<Pending<origin::Requesting>>),
	/// Re-resolving once to subscribe `failed` again, because it failed while
	/// still listed.
	Retrying {
		pending: Box<Pending<origin::Requesting>>,
		failed: Arc<str>,
	},
	/// Waiting for the node's listing to offer the track.
	Waiting,
	/// Waiting after the retry for `failed` was spent. Only a route update or
	/// the listing's next offer starts another attempt.
	Stalled { failed: Arc<str> },
	/// Awaiting the subscription handshake: the reader has subscribed, and the
	/// track's info resolving shows whether the track exists.
	Subscribing(Box<SnapshotReader<F>>),
	/// Reading frames. Boxed: the snapshot consumer dwarfs the other variants,
	/// and one lives per node in a map.
	Active(Box<SnapshotReader<F>>),
	/// The subscription failed or the track ended; the node no longer reads. It
	/// lingers until it reannounces or, once unannounced, its grace elapses,
	/// still contributing its last frame.
	Ended,
}

impl<F> Reader<F> {
	/// Restore a spent retry: new evidence that another attempt could succeed.
	fn rearm(&mut self) {
		match self {
			Self::Retrying { .. } => {
				let Self::Retrying { pending, .. } = std::mem::replace(self, Self::Waiting) else {
					unreachable!("matched above");
				};
				*self = Self::Resolving(pending);
			}
			Self::Stalled { .. } => *self = Self::Waiting,
			Self::Subscribing(reader) | Self::Active(reader) => {
				if let Some(listed) = &mut reader.listed {
					listed.rearm();
				}
			}
			_ => {}
		}
	}
}

struct SnapshotReader<F> {
	consumer: moq_json::snapshot::Consumer<F>,
	/// The bucket track the listing offered, for a [`Shape::LISTED`] track.
	listed: Option<ListedTrack>,
}

/// A bucket track a reader subscribed to from its node's listing.
struct ListedTrack {
	/// Kept even after the listing withdraws it, to name what a retry subscribes again.
	name: Arc<str>,
	retry: Retry,
}

impl ListedTrack {
	fn rearm(&mut self) {
		if matches!(self.retry, Retry::Spent) {
			self.retry = Retry::Armed;
		}
	}
}

/// What a listed read's failure earns.
enum Retry {
	/// One re-resolution, while the listing still offers the track.
	Armed,
	/// The retry went to this track already. A newer snapshot, a route update,
	/// or a fresh offer re-arms it.
	Spent,
	/// The listing withdrew the track: wait for its next offer instead.
	Withdrawn,
}

struct Listing {
	tracks: broadcast::Tracks,
	/// The newest offer since the last subscription.
	offered: Option<Arc<str>>,
}

/// One node's reader plus what it contributes to the merged view.
struct Node<S: Shape> {
	reader: Reader<S::Frame>,
	/// The resolved broadcast's track listing, for a [`Shape::LISTED`] track.
	listing: Option<Listing>,
	/// The newest snapshot timestamp accepted from any of the node's reads,
	/// kept across re-resolves, adoption, and folds so an older one never applies.
	newest: Option<Timestamp>,
	/// The announced path, relative to the announce cursor: what a re-resolve
	/// after the reader ends requests again.
	path: Path,
	/// The identity every initial and retry resolution must serve.
	identity: Identity,
	shape: S,
	/// When the path unannounced, starting its grace; cleared by a reannounce.
	/// Only an unannounced node folds, so a still-announced node whose reader
	/// failed keeps its own counters.
	departed: Option<Instant>,
	/// The shape was taken over from the path's previous minted identity, which
	/// may be the same node reached anew or a restart: the first frame decides.
	adopted: bool,
}

impl<S: Shape> Node<S> {
	/// The node's broadcast went away (unannounced, replaced by one without
	/// this track, or its subscription ended): stop reading and keep the last
	/// frame with its open pairs closed, so a departed node stops reporting
	/// live state while its cumulative counters stay. Returns whether the
	/// merged view changed.
	fn depart(&mut self) -> bool {
		self.reader = Reader::Ended;
		self.listing = None;
		self.shape.depart()
	}

	/// A listed read ended. A failure retries once while the track is still
	/// listed and nothing newer is offered, or stalls once that retry is spent.
	fn end_listed(&mut self, origin: &origin::Consumer, listed: Option<ListedTrack>, failed: bool) -> bool {
		let offered = self.listing.as_ref().is_some_and(|listing| listing.offered.is_some());
		self.reader = match listed {
			Some(ListedTrack {
				name,
				retry: Retry::Spent,
			}) if failed => Reader::Stalled { failed: name },
			Some(ListedTrack {
				name,
				retry: Retry::Armed,
			}) if failed && !offered => {
				let pending = origin.request(&self.path, self.identity.clone());
				Reader::Retrying {
					pending: Box::new(pending),
					failed: name,
				}
			}
			_ => Reader::Waiting,
		};
		self.shape.depart()
	}

	/// Take a fresh frame.
	fn observe(&mut self, frame: S::Frame) {
		self.shape.observe(frame);
	}

	/// Accept a snapshot unless the node already delivered a newer one.
	///
	/// The timestamp totally orders one producer process's snapshots: it writes
	/// one frame per drain, drains are at least a millisecond apart, the
	/// timescale is milliseconds, and its clock never moves back (see
	/// `produce.rs`). A restart on a clock behind the watermark is ignored
	/// until it catches up, which the adoption design accepts. A
	/// re-resolve or retry can join a lagging relay behind the newest snapshot,
	/// and an adopted identity can re-reach an older one; applying either would
	/// fold its counters as a reset or a restart.
	fn observe_snapshot(&mut self, frame: moq_json::Timed<S::Frame>, retired: &mut S::Merged) -> bool {
		if self.newest.is_some_and(|newest| frame.at < newest) {
			return false;
		}
		// A replay of the newest snapshot can restore live gauges, without re-arming a retry.
		if self.newest.is_none_or(|newest| frame.at > newest) {
			self.newest = Some(frame.at);
			if let Reader::Active(reader) = &mut self.reader
				&& let Some(listed) = &mut reader.listed
			{
				listed.rearm();
			}
		}
		self.settle_adopted(&frame.value, retired);
		self.observe(frame.value);
		true
	}

	/// Settle an adopted contribution on the new identity's first frame: one the
	/// frame shows came from before a restart folds into `retired`, as a
	/// departed identity's would, instead of resetting under the new counters.
	fn settle_adopted(&mut self, frame: &S::Frame, retired: &mut S::Merged) {
		if std::mem::take(&mut self.adopted) && self.shape.restarted(frame) {
			self.shape.contribute(retired);
			self.shape.clear();
		}
	}

	/// Fold the contribution into `retired` if the node departed at least
	/// `grace` before `now`, leaving the merged view unchanged. Returns whether
	/// it folded. A grace too long to represent never folds.
	fn fold_expired(&mut self, retired: &mut S::Merged, grace: Duration, now: Instant) -> bool {
		let Some(departed) = self.departed else { return false };
		if departed.checked_add(grace).is_none_or(|at| at > now) {
			return false;
		}
		self.shape.contribute(retired);
		self.shape.clear();
		true
	}
}

/// Watches node announces and folds one track across all of them.
struct Merged<S: Shape> {
	/// Resolves announced node paths into broadcasts.
	origin: origin::Consumer,
	announce: moq_net::origin::Routes,
	prefix: Path,
	/// Track name subscribed on each node broadcast, or the bucket a
	/// [`Shape::LISTED`] shape reads.
	name: String,
	config: moq_json::snapshot::consumer::Config,
	/// One entry per live or recently departed node broadcast, keyed by
	/// absolute announced path and route identity, so each named identity is its
	/// own entry; a minted one takes over the path's previous minted entry until
	/// its first frame shows a restart.
	nodes: HashMap<(Path, Identity), Node<S>>,
	/// The identity last announced at each path, including while it remains in grace.
	last_announced: HashMap<Path, Identity>,
	/// How long a departed node waits before folding into `retired`.
	grace: Duration,
	/// The summed last frames of every node whose grace elapsed, plus each
	/// minted takeover's earlier run once its first frame shows a restart.
	retired: S::Merged,
}

impl<S: Shape> Merged<S> {
	fn new(origin: origin::Consumer, config: &Config, name: String) -> Self {
		Self {
			// Stats live under a `.`-named prefix, which discovery hides by default.
			announce: origin.clone().with_hidden(true).routes(),
			origin,
			prefix: config.prefix.clone(),
			name,
			config: Default::default(),
			nodes: HashMap::new(),
			last_announced: HashMap::new(),
			grace: config.grace,
			retired: S::Merged::default(),
		}
	}

	/// Poll for the next merged frame. Returns `Ready(Some(_))` whenever the
	/// merged view changed (a node produced a frame, a departed node's open
	/// pairs closed, or a gauge's contribution left), `Ready(None)` once the
	/// announce stream closes, else `Pending`.
	fn poll_next(&mut self, waiter: &Waiter) -> Poll<Result<Option<S::Merged>>> {
		let mut changed = false;

		// Drain announce membership updates: add/replace on announce, drop on
		// unannounce. A closed stream ends the merged view.
		loop {
			match self.announce.poll_next(waiter) {
				Poll::Ready(Some(moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::Start | moq_net::origin::RouteKind::Update,
					announce: update,
					..
				})) => {
					let identity = update.route.identity().clone();
					changed |= self.apply_announce(&update, identity, true)
				}
				Poll::Ready(Some(moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
					announce: update,
					..
				})) => {
					let identity = update.route.identity().clone();
					changed |= self.apply_announce(&update, identity, false)
				}
				// Another identity: the one tracked at the path ends, then the new one
				// starts, so its reader resolves afresh.
				Poll::Ready(Some(moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::Restart,
					announce: update,
					..
				})) => {
					// An announced prefix is a path beneath the root, so rooting it fits.
					let absolute = self.announce.absolute(&update.prefix).ok();
					if let Some(previous) = absolute.and_then(|absolute| self.last_announced.get(&absolute).cloned()) {
						changed |= self.apply_announce(&update, previous, false);
					}
					let identity = update.route.identity().clone();
					changed |= self.apply_announce(&update, identity, true);
				}
				// A route change this version does not know changes no membership.
				Poll::Ready(Some(_)) => {}
				Poll::Ready(None) => return Poll::Ready(Ok(None)),
				Poll::Pending => break,
			}
		}

		// Advance each node's reader, collapsing any backlog to its latest frame,
		// then fold every departed node whose grace elapsed. A fold leaves the
		// merged view unchanged, and only an announce adds a node, which polls
		// here, so no timer is needed to keep the map bounded.
		let now = kio::clock::now();
		let config = &self.config;
		let name = self.name.as_str();
		let origin = &self.origin;
		let grace = self.grace;
		let retired = &mut self.retired;
		let last_announced = &mut self.last_announced;
		self.nodes.retain(|(path, identity), node| {
			changed |= advance(node, origin, config, name, waiter, retired);
			if node.fold_expired(retired, grace, now) {
				if last_announced.get(path) == Some(identity) {
					last_announced.remove(path);
				}
				false
			} else {
				true
			}
		});
		// Release a churn peak's buckets: walking a map costs its capacity, so a
		// map that once held thousands of nodes would slow every frame.
		if self.nodes.capacity() > 4 * self.nodes.len().max(16) {
			self.nodes.shrink_to_fit();
		}

		if changed {
			Poll::Ready(Ok(Some(self.merged())))
		} else {
			Poll::Pending
		}
	}

	/// Apply one announce update to the node set. Returns whether the merged view
	/// changed (only a departure closing open pairs, or a gauge's contribution
	/// leaving, does).
	/// Fold `update` in under `identity`: the route's own, or the one a restart replaced.
	fn apply_announce(
		&mut self,
		update: &moq_net::announce::Announce,
		identity: moq_net::Identity,
		active: bool,
	) -> bool {
		let path = &update.prefix;
		// An announced prefix is a path beneath the root, so rooting it fits.
		let Ok(absolute) = self.announce.absolute(path) else {
			return false;
		};

		// Only fold node-category routes; skip sibling categories a producer
		// may publish under the same prefix. A route names a prefix, and node
		// broadcasts are announced at their exact path by convention.
		if parse_node_path(&self.prefix, &absolute).is_none() {
			return false;
		}
		// Publisher replacement can race reader polling on another worker, so every
		// reader pins the identity it contributes to, independent of announce order.
		let key = (absolute, identity);

		if !active {
			// Unannounce: keep the cumulative counters, close the open pairs,
			// and stop reading. The entry stays so a reannounce within the
			// grace re-arms it.
			return match self.nodes.get_mut(&key) {
				Some(node) => {
					node.departed = Some(kio::clock::now());
					node.depart()
				}
				None => false,
			};
		}

		let mut changed = false;
		let previous = self.last_announced.insert(key.0.clone(), key.1.clone());
		// Below lite-07 each session mints a fresh identity per announcement, so
		// a minted identity after a minted one is likely the same node reached
		// anew (a redial, a failover, a relay restart): it takes over the
		// previous entry until its first frame shows whether the node restarted.
		if let Some(previous) = previous
			&& previous != key.1
			&& previous.is_minted()
			&& key.1.is_minted()
			&& !self.nodes.contains_key(&key)
			&& let Some(mut node) = self.nodes.remove(&(key.0.clone(), previous))
		{
			// Stop reading the old identity; the arm below re-resolves the new one.
			changed = node.depart();
			node.identity = key.1.clone();
			node.adopted = true;
			self.nodes.insert(key.clone(), node);
		}
		// A route update on a node already tracked (a reprice, or another route
		// of the same identity) keeps the live reader: existing
		// subscriptions survive it, and the reader re-resolves through
		// the current best route the moment it actually ends. A fresh route
		// also re-arms an ended node or one waiting after a failed retry. A sticky
		// contribution holds the total until a fresh frame replaces it.
		match self.nodes.entry(key) {
			Entry::Occupied(mut entry) => {
				let node = entry.get_mut();
				// A return after the grace starts over, even when this announce
				// is the first poll since the grace elapsed.
				node.fold_expired(&mut self.retired, self.grace, kio::clock::now());
				node.departed = None;
				match node.reader {
					Reader::Ended | Reader::Stalled { .. } => {
						changed |= node.depart();
						node.reader = resolve(&self.origin, &node.path, node.identity.clone());
					}
					_ => node.reader.rearm(),
				}
			}
			Entry::Vacant(entry) => {
				let identity = entry.key().1.clone();
				entry.insert(Node {
					reader: resolve(&self.origin, path, identity.clone()),
					listing: None,
					newest: None,
					identity,
					path: path.clone(),
					shape: S::default(),
					departed: None,
					adopted: false,
				});
			}
		}
		changed
	}

	/// Sum the retired total and every node's contribution, per key.
	fn merged(&self) -> S::Merged {
		let mut acc = self.retired.clone();
		for node in self.nodes.values() {
			node.shape.contribute(&mut acc);
		}
		acc
	}
}

/// Drive one node's reader as far as it goes, updating its contribution.
/// Returns whether that contribution to the merged view changed.
fn advance<S: Shape>(
	node: &mut Node<S>,
	origin: &origin::Consumer,
	config: &moq_json::snapshot::consumer::Config,
	name: &str,
	waiter: &Waiter,
	retired: &mut S::Merged,
) -> bool {
	let mut changed = false;
	// Without a listing, at most one re-resolve per call: a subscription that terminates
	// synchronously twice in a row is done, not failing over.
	let mut rearmed = false;
	loop {
		// Follow the listing's word on the track, so a reader whose subscription
		// ended subscribes again once the track's next identity is listed. A
		// listing that ends took its broadcast with it.
		while let Some(listing) = &mut node.listing {
			match listing.tracks.poll_next(waiter) {
				Poll::Ready(Ok(Some(broadcast::TracksEvent::Added {
					name: listed,
					info: broadcast::Listed::Track(_),
					..
				}))) => {
					if parse_bucket_track(&listed).is_some_and(|(bucket, _)| bucket.as_str() == name) {
						// A pending retry yields only to an offer that survives the drain.
						if !matches!(node.reader, Reader::Retrying { .. }) {
							node.reader.rearm();
						}
						listing.offered = Some(listed);
					}
				}
				Poll::Ready(Ok(Some(
					broadcast::TracksEvent::Removed {
						kind: broadcast::Kind::Track,
						name: listed,
						..
					}
					| broadcast::TracksEvent::Finished {
						kind: broadcast::Kind::Track,
						name: listed,
						..
					},
				))) => {
					if listing.offered.as_ref() == Some(&listed) {
						listing.offered = None;
					}
					match &mut node.reader {
						Reader::Subscribing(reader) | Reader::Active(reader) => {
							if let Some(read) = &mut reader.listed
								&& read.name == listed
							{
								read.retry = Retry::Withdrawn;
							}
						}
						// Its next listing is new evidence, as after a withdrawal mid-read.
						Reader::Retrying { failed, .. } | Reader::Stalled { failed } if *failed == listed => {
							node.reader.rearm()
						}
						_ => {}
					}
				}
				// SYNCED, and datagram tracks: buckets are tracks of groups.
				Poll::Ready(Ok(Some(_))) => {}
				Poll::Ready(result) => {
					if let Err(err) = result {
						tracing::debug!(?err, name, "stats: node listing ended");
					}
					node.listing = None;
				}
				Poll::Pending => break,
			}
		}

		match &mut node.reader {
			// Take a surviving offer now rather than wait on a retry, or the lookup a
			// withdrawn retry became, that may stay pending.
			Reader::Resolving(_) | Reader::Retrying { .. }
				if node.listing.as_ref().is_some_and(|listing| listing.offered.is_some()) =>
			{
				node.reader = Reader::Waiting;
			}
			// Subscribe the failed track again through the fresh resolution. The
			// current listing keeps reporting offers, where a new one would first
			// replay its inventory as if it were news.
			Reader::Retrying { pending, .. } if node.listing.is_some() => {
				let result = match pending.poll_ok(waiter) {
					Poll::Ready(result) => result,
					Poll::Pending => return changed,
				};
				let Reader::Retrying { failed, .. } = std::mem::replace(&mut node.reader, Reader::Waiting) else {
					unreachable!("matched above");
				};
				let listed = ListedTrack {
					name: failed,
					retry: Retry::Spent,
				};
				match result.and_then(|broadcast| broadcast.track(&listed.name)) {
					Ok(track) => node.reader = subscribing(track, config, Some(listed)),
					Err(err) => {
						tracing::debug!(?err, name, "stats: node retry failed");
						changed |= node.end_listed(origin, Some(listed), true);
					}
				}
			}
			// A retry whose listing ended starts over, as the first resolution does.
			Reader::Resolving(pending) | Reader::Retrying { pending, .. } if S::LISTED => {
				let result = match pending.poll_ok(waiter) {
					Poll::Ready(result) => result.and_then(|broadcast| broadcast.tracks()),
					Poll::Pending => return changed,
				};
				match result {
					Ok(tracks) => {
						node.listing = Some(Listing { tracks, offered: None });
						node.reader = Reader::Waiting;
					}
					Err(err) => {
						tracing::debug!(?err, name, "stats: node listing unavailable");
						if node.listing.is_none() {
							return changed | node.depart();
						}
						node.reader = Reader::Waiting;
					}
				}
			}
			Reader::Resolving(pending) => match pending.poll_ok(waiter) {
				Poll::Ready(Ok(broadcast)) => match broadcast.track(name) {
					Ok(track) => node.reader = subscribing(track, config, None),
					Err(err) => {
						tracing::debug!(?err, name, "stats: node missing track");
						return changed | node.depart();
					}
				},
				Poll::Ready(Err(err)) => {
					tracing::debug!(?err, name, "stats: node broadcast unresolvable");
					return changed | node.depart();
				}
				Poll::Pending => return changed,
			},
			Reader::Retrying { .. } => unreachable!("only a listed read retries"),
			Reader::Waiting | Reader::Stalled { .. } => {
				let Some(listing) = &mut node.listing else {
					// The listing ended with the broadcast: re-resolve, as for a
					// subscription that ended.
					changed |= node.depart();
					if rearmed {
						return changed;
					}
					rearmed = true;
					node.reader = resolve(origin, &node.path, node.identity.clone());
					continue;
				};
				let Some(offered) = listing.offered.take() else {
					return changed;
				};
				// A stalled node holding an offer keeps its retry spent: any offer since would have re-armed it.
				let retry = match node.reader {
					Reader::Stalled { .. } => Retry::Spent,
					_ => Retry::Armed,
				};
				let track = listing.tracks.broadcast().track(&offered);
				let listed = ListedTrack { name: offered, retry };
				match track {
					Ok(track) => node.reader = subscribing(track, config, Some(listed)),
					Err(err) => {
						tracing::debug!(?err, name, "stats: node missing track");
						changed |= node.end_listed(origin, Some(listed), true);
					}
				}
			}
			Reader::Subscribing(reader) => match reader.consumer.poll_info(waiter) {
				Poll::Ready(Ok(_)) => {
					let Reader::Subscribing(reader) = std::mem::replace(&mut node.reader, Reader::Waiting) else {
						unreachable!("matched above");
					};
					node.reader = Reader::Active(reader);
				}
				Poll::Ready(Err(err)) => {
					tracing::debug!(?err, name, "stats: node subscribe failed");
					if node.listing.is_none() {
						return changed | node.depart();
					}
					let listed = reader.listed.take();
					changed |= node.end_listed(origin, listed, true);
				}
				Poll::Pending => return changed,
			},
			Reader::Active(reader) => match reader.consumer.poll_latest(waiter) {
				Poll::Ready(Ok(Some(frame))) => changed |= node.observe_snapshot(frame, retired),
				// The subscription ended: the serving session died (a failover to
				// an identical route delivers no announce update) or the track
				// finished. Keep the last frame with its open pairs closed, then
				// follow the listing's offer or, without a listing,
				// re-resolve through the current best route; an authoritative
				// refusal on the way ends the node instead.
				Poll::Ready(result @ (Ok(None) | Err(_))) => {
					if let Err(err) = &result {
						// One bad node must not tear down the whole merged view;
						// re-resolve just this node and keep folding the rest.
						tracing::debug!(?err, name, "stats: node read error");
					}
					if node.listing.is_some() {
						let listed = reader.listed.take();
						changed |= node.end_listed(origin, listed, result.is_err());
						continue;
					}
					// `depart` drops the dead reader before the re-request: our
					// own handle is what keeps a dying served broadcast cached,
					// and releasing it first lets the request materialize a
					// fresh one.
					changed |= node.depart();
					if rearmed {
						return changed;
					}
					rearmed = true;
					node.reader = resolve(origin, &node.path, node.identity.clone());
				}
				Poll::Pending => return changed,
			},
			Reader::Ended => return changed,
		}
	}
}

/// Start resolving `path` (relative to the announce cursor) into a broadcast of `identity`.
fn resolve<F>(origin: &origin::Consumer, path: &Path, identity: Identity) -> Reader<F> {
	let pending = origin.request(path, identity);
	Reader::Resolving(Box::new(pending))
}

/// Subscribe a node's reader to `track`, awaiting the handshake.
fn subscribing<F: serde::de::DeserializeOwned>(
	track: moq_net::track::Consumer,
	config: &moq_json::snapshot::consumer::Config,
	listed: Option<ListedTrack>,
) -> Reader<F> {
	Reader::Subscribing(Box::new(SnapshotReader {
		consumer: moq_json::snapshot::Consumer::new(track, config.clone()),
		listed,
	}))
}

#[cfg(test)]
mod tests {
	use moq_net::frame::Frame;
	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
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

	use std::time::Duration;

	use moq_net::{Path, Timestamp, broadcast, origin, track};

	use moq_net::stats::Tier;

	use crate::{Producer, produce};

	use super::*;

	type TrafficFrame = BTreeMap<String, Traffic>;
	type SessionsFrame = BTreeMap<String, Presence>;

	/// The default tier's egress per path, off bucket `acme`'s merged track.
	struct TrafficConsumer {
		inner: Merged<Bucketed>,
	}

	impl TrafficConsumer {
		async fn next(&mut self) -> Result<Option<TrafficFrame>> {
			let frame = kio::wait(|waiter| self.inner.poll_next(waiter)).await?;
			Ok(frame.map(|tiers| publisher(&tiers)))
		}
	}

	fn publisher(tiers: &BTreeMap<String, Bucket>) -> TrafficFrame {
		let paths = tiers.get("").map(|bucket| &bucket.paths).into_iter().flatten();
		paths.map(|(path, usage)| (path.clone(), usage.publisher)).collect()
	}

	fn traffic(agg: &Consumer) -> TrafficConsumer {
		TrafficConsumer {
			inner: agg.bucket(moq_net::Path::from_static("acme")).inner,
		}
	}

	/// The retired egress bytes on `path`.
	fn retired_bytes(traffic: &TrafficConsumer, path: &str) -> Option<u64> {
		publisher(&traffic.inner.retired).get(path).map(|t| t.bytes)
	}

	/// The default tier's sessions per label, off bucket `acme`'s merged track.
	struct SessionsConsumer {
		inner: BucketConsumer,
	}

	impl SessionsConsumer {
		async fn next(&mut self) -> Result<Option<SessionsFrame>> {
			let frame = self.inner.next().await?;
			Ok(frame.map(|mut tiers| tiers.remove("").map(|bucket| bucket.labels).unwrap_or_default()))
		}
	}

	fn sessions(agg: &Consumer) -> SessionsConsumer {
		SessionsConsumer {
			inner: agg.bucket(moq_net::Path::from_static("acme")),
		}
	}

	/// A source of merged frames for [`read_until`].
	trait Frames<V> {
		async fn frame(&mut self) -> BTreeMap<String, V>;
	}

	impl<V: Mergeable> Frames<V> for Merged<Keyed<V>> {
		async fn frame(&mut self) -> BTreeMap<String, V> {
			kio::wait(|waiter| self.poll_next(waiter))
				.await
				.expect("read")
				.expect("frame")
		}
	}

	impl Frames<Traffic> for TrafficConsumer {
		async fn frame(&mut self) -> TrafficFrame {
			self.next().await.expect("read").expect("frame")
		}
	}

	/// The bucket epoch every hand-published bucket frame carries, so a new
	/// [`NodeBroadcast`] at the same path resumes that bucket's counters.
	fn bucket_epoch() -> Epoch {
		"01900000-0000-7000-8000-0000000000ff".parse().unwrap()
	}

	/// A stats producer publishing one node's broadcast on `origin`, bucketed at
	/// depth 1 (so feeding a broadcast under `<bucket>/...` publishes a
	/// `<bucket>/bucket.<epoch>.json` track on `.stats/node/<node>`).
	fn node_producer(origin: &origin::Producer, node: &str) -> Producer {
		crate::produce::spawned(Producer::new(
			produce::Config::new(origin.clone())
				.with_node(Path::try_from(node.to_string()).unwrap())
				.with_depth(1),
		))
	}

	/// Kept-alive handles from [`feed`]: dropping them closes the subscription and
	/// announce, bumping the `_closed` counters.
	#[allow(dead_code, reason = "held for their drop, never read")]
	struct Feed {
		announced: origin::Routes,
		source: origin::Route,
		consumer: broadcast::Consumer,
		sub: track::Subscriber,
		ctx: moq_net::stats::Session,
	}

	/// Record `bytes` of egress traffic on `path` in `producer`'s registry under
	/// `tier`/`label`, by driving a throwaway tagged broadcast. The broadcast lives
	/// on its own origin so it never lands on the stats origin.
	async fn feed(producer: &Producer, tier: Tier, label: &str, path: &str, bytes: usize) -> Feed {
		let ctx = producer
			.registry()
			.tier(tier)
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::new(label).unwrap()));
		let feed_origin = produce_origin();
		let egress = feed_origin.consume().with_stats(ctx.clone());

		let mut announced = egress.routes();
		let source = feed_origin
			.route(path, moq_net::origin::RouteOptions::default())
			.expect("route");
		let track = source.broadcast().create_track("video", timed()).expect("create_track");

		let (_, active) = next_update(&mut announced).await.expect("announce");
		assert!(active);
		let consumer = egress.request(path, None).await.expect("resolve");
		let mut sub = consumer.track("video").unwrap().subscribe(None).await.unwrap();

		let group = track
			.append_group(Frame::new(Timestamp::ZERO, vec![0u8; bytes]))
			.unwrap();
		group.finish().unwrap();
		let mut group = sub.recv_group().await.unwrap().unwrap();
		while group.read_frame().await.unwrap().is_some() {}

		Feed {
			announced,
			source,
			consumer,
			sub,
			ctx,
		}
	}

	/// Advance past one publish interval so every producer task drains and writes.
	async fn drive_tick() {
		tokio::time::advance(Duration::from_millis(1100)).await;
		for _ in 0..8 {
			tokio::task::yield_now().await;
		}
	}

	/// Read merged traffic frames until `path`'s byte count reaches `want` (each
	/// node folds in independently, so a partial frame can arrive first).
	async fn read_until_bytes(consumer: &mut TrafficConsumer, path: &str, want: u64) -> TrafficFrame {
		loop {
			let frame = consumer.next().await.expect("read").expect("frame");
			if frame.get(path).map(|t| t.bytes).unwrap_or(0) >= want {
				return frame;
			}
		}
	}

	/// Read merged traffic frames until `path`'s byte count reaches `want`,
	/// asserting it never regresses below `min` along the way: a departed node's
	/// kept contribution must hold the total through every intermediate frame.
	async fn read_monotonic_until(consumer: &mut TrafficConsumer, path: &str, min: u64, want: u64) -> TrafficFrame {
		loop {
			let frame = consumer.next().await.expect("read").expect("frame");
			let bytes = frame.get(path).map(|t| t.bytes).unwrap_or(0);
			assert!(bytes >= min, "traffic regressed below {min}: {bytes}");
			if bytes >= want {
				return frame;
			}
		}
	}

	/// Each publish opens a new group, including after serving the same track from a new copy.
	fn next_stamp(track: &track::Producer) -> Timestamp {
		let now = Timestamp::from(kio::clock::now()).value();
		Timestamp::from_millis(track.largest().map_or(now, |largest| now.max(largest.group + 1))).unwrap()
	}

	/// A hand-published node broadcast at `.stats/node/<node>` with one plain
	/// bucket track carrying default-tier egress per path, so a test controls
	/// the exact frames and can fail one node's reader alone (the
	/// registry-driven producer only publishes whole broadcasts). Its route
	/// carries one identity per node name, so a new one at the same path is that
	/// node returning.
	/// Dropping it unannounces the node.
	#[allow(dead_code, reason = "held for their drop, never read")]
	struct NodeBroadcast {
		source: origin::Route,
		/// The bucket track and its writer, dropped to fail the node's reader.
		writer: Option<(moq_json::snapshot::Producer<BucketFrame>, track::Producer)>,
		frame: TrafficFrame,
		epoch: Epoch,
	}

	impl NodeBroadcast {
		fn new(origin: &origin::Producer, bucket: &str, node: &str) -> Self {
			Self::with_identity(origin, bucket, node, format!("node-{node}").parse().unwrap())
		}

		fn with_identity(origin: &origin::Producer, bucket: &str, node: &str, identity: moq_net::Identity) -> Self {
			Self::with_epoch(origin, bucket, node, identity, bucket_epoch())
		}

		/// A node publishing a bucket run of its own, as a restarted node does.
		fn with_epoch(
			origin: &origin::Producer,
			bucket: &str,
			node: &str,
			identity: moq_net::Identity,
			epoch: Epoch,
		) -> Self {
			let path = format!(".stats/node/{node}");
			let options = origin::RouteOptions::default().with_identity(identity, 0);
			let source = origin.route(path.as_str(), options).expect("announce");
			let track = source
				.broadcast()
				.create_track(
					crate::bucket_track(moq_net::Path::new(bucket).unwrap(), &epoch),
					timed(),
				)
				.expect("create track");
			let config = moq_json::snapshot::Config::default().with_deltas(false);
			Self {
				writer: Some((moq_json::snapshot::Producer::new(track.clone(), config), track)),
				source,
				frame: TrafficFrame::new(),
				epoch,
			}
		}

		/// Add `bytes` to `path`'s cumulative counter and publish the node's
		/// whole snapshot, like a real node's registry drain would.
		fn publish(&mut self, path: &str, bytes: u64) {
			let entry = self.frame.entry(path.to_string()).or_default();
			entry.bytes += bytes;
			let mut bucket = Bucket::default();
			for (path, traffic) in &self.frame {
				bucket.paths.entry(path.clone()).or_default().publisher = *traffic;
			}
			let frame = BucketFrame {
				epoch: self.epoch.clone(),
				tiers: BTreeMap::from([(String::new(), bucket)]),
			};
			let (bucket, track) = self.writer.as_mut().expect("traffic not failed");
			bucket.update(&frame, next_stamp(track)).expect("publish");
		}

		/// Fail the node's reader while the broadcast stays announced: the track, created upfront,
		/// drops unfinished while read, so its reader reads `Dropped`.
		fn fail_traffic(&mut self) {
			self.writer = None;
		}
	}

	struct Woken(std::sync::atomic::AtomicBool);

	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, std::sync::atomic::Ordering::Relaxed);
		}
	}

	/// A node at `.stats/node/a` listing bucket `acme`'s track, with every
	/// subscription answered by hand through an in-process route.
	struct ListedNode {
		route: origin::Route,
		driver: origin::Driver,
		requests: broadcast::Requests,
		lister: broadcast::Lister,
		epoch: Epoch,
		name: String,
		traffic: TrafficConsumer,
		woken: Arc<Woken>,
		waiter: Waiter,
	}

	impl ListedNode {
		/// Lists the bucket track, syncing the listing only if `synced`.
		fn new(synced: bool) -> Self {
			let (origin, driver) = origin::Producer::new(origin::Config::default());
			let identity = "node-a".parse().unwrap();
			let route = origin
				.route(
					".stats/node/a",
					origin::RouteOptions::default().with_identity(identity, 0),
				)
				.unwrap();
			let requests = route.broadcast().requests();
			let lister = requests.lister().unwrap();
			let epoch = bucket_epoch();
			let name = crate::bucket_track(Path::from_static("acme"), &epoch);
			lister.add(name.clone(), timed()).unwrap();
			if synced {
				lister.synced();
			}
			let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
			let woken = Arc::new(Woken(false.into()));
			let waiter = Waiter::new(std::task::Waker::from(woken.clone()));
			Self {
				route,
				driver,
				requests,
				lister,
				epoch,
				name,
				traffic: traffic(&agg),
				woken,
				waiter,
			}
		}

		/// Run both halves of the in-process route until the aggregate has a
		/// frame or waits for the publisher. No time passes between attempts.
		fn poll(&mut self) -> Poll<Result<Option<BTreeMap<String, Bucket>>>> {
			use std::sync::atomic::Ordering;
			loop {
				self.woken.0.store(false, Ordering::Relaxed);
				self.driver.poll(kio::clock::now(), &self.waiter).unwrap();
				let frame = self.traffic.inner.poll_next(&self.waiter);
				if frame.is_ready() || !self.woken.0.load(Ordering::Relaxed) {
					return frame;
				}
			}
		}

		/// The aggregate's next subscription, once it waits for the publisher.
		fn request(&mut self) -> Option<moq_net::track::Request> {
			assert!(self.poll().is_pending());
			match self.requests.poll_requested_track(&self.waiter) {
				Poll::Ready(Ok(request)) => Some(request),
				_ => None,
			}
		}

		/// Refuse the aggregate's next subscription, which must exist.
		fn refuse(&mut self, why: &str) {
			let request = self.request().unwrap_or_else(|| panic!("expected {why}"));
			request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		}

		/// A snapshot of `bytes` egress on `acme/room`.
		fn snapshot(&self, bytes: u64) -> BucketFrame {
			let mut bucket = Bucket::default();
			bucket.paths.entry("acme/room".into()).or_default().publisher.bytes = bytes;
			BucketFrame {
				epoch: self.epoch.clone(),
				tiers: BTreeMap::from([(String::new(), bucket)]),
			}
		}
	}

	#[kio::test]
	async fn a_listed_subscribe_retries_once_until_relisted() {
		let mut node = ListedNode::new(true);
		node.refuse("the first subscription to the listed track");
		node.refuse("one retry of the listed track");
		assert!(node.request().is_none(), "no third attempt");

		node.lister.remove(broadcast::Kind::Track, node.name.clone()).unwrap();
		node.lister.add(node.name.clone(), timed()).unwrap();
		// The relist re-arms one retry. The in-process route resumes a dropped
		// track itself, so refusing that resume is what ends the read and spends
		// the retry. Each newer snapshot re-arms it for one more copy; a copy
		// holding only replays earns none.
		for values in [
			&[(0, 100, true)][..],
			&[(1, 120, true)][..],
			&[(0, 100, false), (1, 120, true)][..],
		] {
			let request = node
				.request()
				.unwrap_or_else(|| panic!("expected a fresh subscription for {values:?}"));
			let track = request.accept(timed());
			let mut writer = moq_json::snapshot::Producer::new(track.clone(), Default::default());
			for &(stamp, bytes, yielded) in values {
				writer
					.update(&node.snapshot(bytes), Timestamp::from_millis(stamp).unwrap())
					.unwrap();
				let update = node.poll();
				if yielded {
					let Poll::Ready(Ok(Some(frame))) = update else {
						panic!("expected {bytes} bytes at {stamp}");
					};
					assert_eq!(publisher(&frame)["acme/room"].bytes, bytes);
				} else {
					assert!(update.is_pending(), "replayed {bytes} bytes at {stamp}");
				}
			}
			drop(writer);
			drop(track);
			node.refuse("the route to resume the dropped track");
		}
		assert!(node.request().is_none(), "a replay re-armed the retry");
	}

	#[kio::test]
	async fn a_route_update_keeps_a_cleanly_ended_listed_read() {
		let mut node = ListedNode::new(true);
		let stamp = Timestamp::from_millis(1).unwrap();
		let track = node
			.request()
			.expect("a subscription to the listed track")
			.accept(timed());
		let mut writer = moq_json::snapshot::Producer::new(track.clone(), Default::default());
		writer.update(&node.snapshot(100), stamp).unwrap();
		assert!(node.poll().is_ready());
		drop(writer);
		drop(track);
		node.refuse("the route to resume the dropped track");

		// The retry's copy replays the last snapshot, which re-arms nothing, then
		// ends cleanly: the node waits for the listing's next offer, with nothing
		// failed for a route update to recover.
		let track = node.request().expect("one retry of the listed track").accept(timed());
		let mut writer = moq_json::snapshot::Producer::new(track.clone(), Default::default());
		writer.update(&node.snapshot(100), stamp).unwrap();
		drop(writer);
		// Release the finished track, so any later subscription is a fresh request.
		drop(track.finish().unwrap());
		assert!(node.request().is_none(), "a clean end retries nothing");

		node.route.set_cost(5).unwrap();
		assert!(node.request().is_none(), "the route update re-resolved a waiting node");
	}

	#[kio::test]
	async fn an_unsynced_listing_offers_a_new_track_with_its_own_retry() {
		let mut node = ListedNode::new(false);
		node.refuse("the first subscription to the listed track");
		node.refuse("one retry of the listed track");
		assert!(node.request().is_none(), "no third attempt");

		// The publisher lists a new epoch's track without ever syncing. It is
		// new evidence, so its failure earns a retry of its own.
		node.epoch = "01900000-0000-7000-8000-000000000100".parse().unwrap();
		node.name = crate::bucket_track(Path::from_static("acme"), &node.epoch);
		node.lister.add(node.name.clone(), timed()).unwrap();
		node.refuse("a subscription to the newly listed track");
		node.refuse("one retry of the newly listed track");
		assert!(node.request().is_none(), "a replay re-armed the retry");
	}

	/// A node at `.stats/node/a` whose read of bucket `acme`'s listed track
	/// just failed with its retry armed, listed by `old` and resolving `a` on `origin`.
	fn failed_listed_read(
		origin: &origin::Consumer,
		old: &broadcast::Producer,
	) -> (Node<Bucketed>, broadcast::Lister, Arc<str>) {
		let lister = old.requests().lister().unwrap();
		let track: Arc<str> = crate::bucket_track(Path::from_static("acme"), &bucket_epoch()).into();
		lister.add(track.clone(), timed()).unwrap();
		lister.synced();
		let mut tracks = old.consume().tracks().unwrap();
		let waiter = Waiter::noop();
		assert!(matches!(
			tracks.poll_next(&waiter),
			Poll::Ready(Ok(Some(broadcast::TracksEvent::Added { .. })))
		));
		assert!(matches!(
			tracks.poll_next(&waiter),
			Poll::Ready(Ok(Some(broadcast::TracksEvent::Synced)))
		));

		let mut node = Node {
			reader: Reader::Waiting,
			listing: Some(Listing { tracks, offered: None }),
			newest: None,
			path: Path::from_static(".stats/node/a"),
			identity: "a".parse().unwrap(),
			shape: Bucketed::default(),
			departed: None,
			adopted: false,
		};
		let listed = ListedTrack {
			name: track.clone(),
			retry: Retry::Armed,
		};
		node.end_listed(origin, Some(listed), true);
		(node, lister, track)
	}

	#[test]
	fn a_failed_retry_keeps_the_live_listing() {
		// The old broadcast may still be listing while a new route can't serve the path.
		let (origin, _driver) = origin::Producer::new(origin::Config::default());
		let origin = origin.consume();
		let old = broadcast::Producer::new(broadcast::Info::default());
		let mut requests = old.requests();
		let (mut node, lister, track) = failed_listed_read(&origin, &old);
		let (config, waiter, mut totals) = (Default::default(), Waiter::noop(), BTreeMap::new());
		advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
		assert!(matches!(node.reader, Reader::Stalled { .. }));

		lister.remove(broadcast::Kind::Track, track.clone()).unwrap();
		lister.add(track, timed()).unwrap();
		advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
		assert!(requests.poll_requested_track(&waiter).is_ready());
	}

	#[test]
	fn an_offer_during_a_retry_is_taken_at_once() {
		let (origin, _driver) = origin::Producer::new(origin::Config::default());
		// A claim that never answers keeps the retry's resolution pending.
		let options = origin::RouteOptions::default().with_identity("a".parse().unwrap(), 0);
		let _claim = origin.claim(".stats/node", options).unwrap();
		let origin = origin.consume();
		let old = broadcast::Producer::new(broadcast::Info::default());
		let mut requests = old.requests();
		let (mut node, lister, _) = failed_listed_read(&origin, &old);
		let (config, waiter, mut totals) = (Default::default(), Waiter::noop(), BTreeMap::new());
		advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
		assert!(matches!(node.reader, Reader::Retrying { .. }));

		let next: Arc<str> = crate::bucket_track(
			Path::from_static("acme"),
			&"01900000-0000-7000-8000-000000000100".parse().unwrap(),
		)
		.into();
		lister.add(next, timed()).unwrap();
		advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
		assert!(
			requests.poll_requested_track(&waiter).is_ready(),
			"the offer waited on the retry"
		);
	}

	#[test]
	fn a_replacement_offered_as_the_retried_track_is_withdrawn_is_taken_at_once() {
		let (origin, _driver) = origin::Producer::new(origin::Config::default());
		// A claim that never answers keeps the retry's resolution pending.
		let options = origin::RouteOptions::default().with_identity("a".parse().unwrap(), 0);
		let _claim = origin.claim(".stats/node", options).unwrap();
		let origin = origin.consume();
		let old = broadcast::Producer::new(broadcast::Info::default());
		let mut requests = old.requests();
		let (mut node, lister, track) = failed_listed_read(&origin, &old);
		let (config, waiter, mut totals) = (Default::default(), Waiter::noop(), BTreeMap::new());
		advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
		assert!(matches!(node.reader, Reader::Retrying { .. }));

		let next: Arc<str> = crate::bucket_track(
			Path::from_static("acme"),
			&"01900000-0000-7000-8000-000000000100".parse().unwrap(),
		)
		.into();
		lister.add(next, timed()).unwrap();
		lister.remove(broadcast::Kind::Track, track).unwrap();
		advance(&mut node, &origin, &config, "acme", &waiter, &mut totals);
		assert!(
			requests.poll_requested_track(&waiter).is_ready(),
			"the replacement waited on the lookup"
		);
	}

	#[test]
	fn bucket_retry_ignores_replayed_snapshots() {
		let old = broadcast::Producer::new(broadcast::Info::default());
		let epoch = bucket_epoch();
		let track: Arc<str> = crate::bucket_track(Path::from_static("acme"), &epoch).into();
		let _producer = old.create_track(track.clone(), timed()).unwrap();
		let consumer = old.consume().track(&track).unwrap();
		let mut node = Node {
			reader: Reader::Active(Box::new(SnapshotReader {
				consumer: moq_json::snapshot::Consumer::new(consumer, Default::default()),
				listed: Some(ListedTrack {
					name: track,
					retry: Retry::Armed,
				}),
			})),
			listing: None,
			newest: None,
			path: Path::from_static(".stats/node/a"),
			identity: "a".parse().unwrap(),
			shape: Bucketed::default(),
			departed: None,
			adopted: false,
		};
		let snapshot = |stamp, bytes| {
			let mut bucket = Bucket::default();
			bucket.publisher.bytes = bytes;
			moq_json::Timed::new(
				BucketFrame {
					epoch: epoch.clone(),
					tiers: BTreeMap::from([(String::new(), bucket)]),
				},
				Timestamp::from_millis(stamp).unwrap(),
			)
		};
		let spend = |node: &mut Node<Bucketed>| {
			let Reader::Active(reader) = &mut node.reader else {
				unreachable!()
			};
			reader.listed.as_mut().unwrap().retry = Retry::Spent;
		};
		let spent = |node: &Node<Bucketed>| {
			let Reader::Active(reader) = &node.reader else {
				unreachable!()
			};
			matches!(reader.listed.as_ref().unwrap().retry, Retry::Spent)
		};
		let mut totals = BTreeMap::new();
		assert!(node.observe_snapshot(snapshot(2, 120), &mut totals));
		node.shape.depart();
		spend(&mut node);
		assert!(!node.observe_snapshot(snapshot(1, 100), &mut totals));
		assert!(node.observe_snapshot(snapshot(2, 120), &mut totals));
		assert!(spent(&node));
		assert!(node.observe_snapshot(snapshot(3, 140), &mut totals));
		assert!(!spent(&node));
		node.shape.contribute(&mut totals);
		assert_eq!(totals[""].publisher.bytes, 140);
	}

	#[tokio::test(start_paused = true)]
	async fn merges_traffic_across_nodes() {
		// Two nodes each serve the same broadcast; the merged view sums their
		// cumulative counters per path.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let node_b = node_producer(&origin, "b");

		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 100).await;
		let _fb = feed(&node_b, Tier::default(), "acme", "acme/room", 40).await;
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut traffic = traffic(&agg);

		let frame = read_until_bytes(&mut traffic, "acme/room", 140).await;
		let snap = frame.get("acme/room").expect("entry");
		assert_eq!(snap.bytes, 140, "bytes sum across both nodes");
		assert_eq!(snap.subscriptions_started, 2, "one subscription per node");
		assert_eq!(snap.broadcasts_started, 2, "one viewer per node");
	}

	#[tokio::test(start_paused = true)]
	async fn node_drop_keeps_the_traffic_total() {
		// Dropping a node unannounces its broadcast, but traffic is sticky: its
		// last contribution stays in the total, so a relay that returns with its
		// boot-lifetime counters intact never looks like new traffic.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let node_b = node_producer(&origin, "b");

		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 100).await;
		let fb = feed(&node_b, Tier::default(), "acme", "acme/room", 40).await;
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut traffic = traffic(&agg);
		read_until_bytes(&mut traffic, "acme/room", 140).await;

		// Drop node B entirely: its publish task ends and finishes the broadcast.
		drop(fb);
		drop(node_b);
		drive_tick().await;

		// Node A serves more traffic on another path; the merged frame still
		// carries node B's kept contribution for acme/room.
		let _fa2 = feed(&node_a, Tier::default(), "acme", "acme/other", 10).await;
		drive_tick().await;

		let frame = read_until_bytes(&mut traffic, "acme/other", 10).await;
		assert_eq!(
			frame.get("acme/room").map(|t| t.bytes),
			Some(140),
			"the departed node's contribution stays in the total",
		);
	}

	#[tokio::test(start_paused = true)]
	async fn restarted_producer_adds_a_new_identity() {
		// A restarted node announces a new identity with fresh counters. The new
		// identity adds to the old one's kept contribution instead of regressing
		// the total, and the old identity folds into the retired total once the
		// grace elapses.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let node_b = node_producer(&origin, "b");

		let fa = feed(&node_a, Tier::default(), "acme", "acme/room", 100).await;
		let _fb = feed(&node_b, Tier::default(), "acme", "acme/room", 40).await;
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		read_until_bytes(&mut traffic, "acme/room", 140).await;

		drop(fa);
		drop(node_a);
		drive_tick().await;

		let node_a = node_producer(&origin, "a");
		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 30).await;
		drive_tick().await;

		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 170).await;
		assert_eq!(frame.get("acme/room").expect("entry").bytes, 170, "100 + 30 + 40");
		assert_eq!(traffic.inner.nodes.len(), 3, "the old identity lingers for its grace");

		tokio::time::advance(GRACE).await;
		settle(&mut traffic).await;
		assert_eq!(traffic.inner.nodes.len(), 2, "the old identity folded");
		assert_eq!(retired_bytes(&traffic, "acme/room"), Some(100));
	}

	#[tokio::test(start_paused = true)]
	async fn replaced_identity_keeps_its_own_counters() {
		// A node restarts while its old identity is still announced. The newer
		// identity replaces the old one at the same path; the old entry keeps its
		// last contribution and never reads the new identity, so nothing counts
		// twice while the old identity keeps publishing.
		let origin = produce_origin();
		let old_a = node_producer(&origin, "a");
		let node_b = node_producer(&origin, "b");

		let _old_fa = feed(&old_a, Tier::default(), "acme", "acme/room", 100).await;
		let _fb = feed(&node_b, Tier::default(), "acme", "acme/room", 40).await;
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		read_until_bytes(&mut traffic, "acme/room", 140).await;

		let new_a = node_producer(&origin, "a");
		let _new_fa = feed(&new_a, Tier::default(), "acme", "acme/room", 30).await;
		drive_tick().await;

		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 170).await;
		assert_eq!(frame.get("acme/room").expect("entry").bytes, 170, "100 + 30 + 40");

		for _ in 0..3 {
			drive_tick().await;
			if let Some(frame) = settle(&mut traffic).await {
				assert_eq!(frame.get("acme/room").expect("entry").bytes, 170, "counted once");
			}
		}
		assert_eq!(traffic.inner.nodes.len(), 3, "one entry per identity");
	}

	#[test]
	fn viewer_lag_merges_and_detects_resets_per_counter() {
		let old: Traffic =
			serde_json::from_str(r#"{"lag":{"50ms":7,"inf":1},"dropped":{"bytes":12,"groups":1,"frames":2}}"#).unwrap();
		let mut merged = old;
		Traffic::merge(
			&mut merged,
			serde_json::from_str(r#"{"lag":{"50ms":3,"1s":4},"dropped":{"bytes":9,"frames":1,"groups":1}}"#).unwrap(),
		);
		assert_eq!(merged.lag.buckets(), &[10, 0, 0, 0, 4, 0, 0, 1]);
		assert_eq!(
			(merged.dropped.bytes, merged.dropped.frames, merged.dropped.groups),
			(21, 3, 2)
		);
		assert!(!merged.regressed(&old));
		for field in ["bytes", "groups", "frames"] {
			let mut lower = serde_json::to_value(merged).unwrap();
			lower["dropped"][field] = 0.into();
			assert!(serde_json::from_value::<Traffic>(lower).unwrap().regressed(&old));
		}
		merged.lag = serde_json::from_str(r#"{"50ms":500}"#).unwrap();
		assert!(merged.regressed(&old));
	}

	/// Nodes' timeliness counters merge bucket by bucket, and each is a counter a reset
	/// shows in.
	#[test]
	fn timeliness_merges_and_regresses_like_every_counter() {
		let traffic = |json: &str| serde_json::from_str::<Traffic>(json).expect("traffic");
		let node = traffic(r#"{"drift":{"50ms":5,"inf":2},"timestamp_regressions":3,"stalls":1}"#);
		let mut merged = node;
		Traffic::merge(&mut merged, traffic(r#"{"drift":{"1s":4},"stalls":2}"#));
		assert_eq!(merged.drift.buckets(), &[5, 0, 0, 0, 4, 0, 0, 2]);
		assert_eq!((merged.timestamp_regressions, merged.stalls), (3, 3));

		assert!(!node.regressed(&node));
		for lower in [
			r#"{"drift":{"50ms":4,"inf":2},"timestamp_regressions":3,"stalls":1}"#,
			r#"{"drift":{"50ms":5,"inf":2},"timestamp_regressions":2,"stalls":1}"#,
			r#"{"drift":{"50ms":5,"inf":2},"timestamp_regressions":3}"#,
		] {
			assert!(traffic(lower).regressed(&node), "{lower}");
		}
	}

	#[test]
	fn a_wire_only_drop_starts_a_new_presence_segment() {
		for received in [false, true] {
			let (mut merged, key) = hand_merged::<Presence>();
			let value = |wire| {
				let mut presence = Presence::default();
				presence.sessions_started = 1;
				if received {
					presence.wire_rx = wire;
				} else {
					presence.wire_tx = wire;
				}
				presence
			};
			let node = merged.nodes.get_mut(&key).unwrap();
			node.observe(BTreeMap::from([(String::new(), value(10))]));
			node.observe(BTreeMap::from([(String::new(), value(3))]));
			let combined = &merged.merged()[""];
			assert_eq!(if received { combined.wire_rx } else { combined.wire_tx }, 13);
			assert_eq!(combined.active(), 1, "retiring closes the earlier segment");
		}
	}

	#[tokio::test(start_paused = true)]
	async fn reader_failure_keeps_the_traffic_total() {
		// A node's reader failing while its broadcast is still announced keeps
		// its last contribution in the total.
		let origin = produce_origin();
		let mut node_a = NodeBroadcast::new(&origin, "acme", "a");
		let mut node_b = NodeBroadcast::new(&origin, "acme", "b");
		node_a.publish("acme/room", 100);
		node_b.publish("acme/room", 40);

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut traffic = traffic(&agg);
		read_until_bytes(&mut traffic, "acme/room", 140).await;

		// Node A's subscription errors under its still-announced broadcast.
		node_a.fail_traffic();

		// Node B reports more traffic; node A's kept 100 stays in the total.
		node_b.publish("acme/other", 10);

		let frame = read_until_bytes(&mut traffic, "acme/other", 10).await;
		assert_eq!(
			frame.get("acme/room").map(|t| t.bytes),
			Some(140),
			"the failed node's contribution stays in the total",
		);
	}

	/// Let the origin deliver pending announces, then poll `traffic` once so it
	/// stamps departures and folds expired nodes. Returns a frame if one was
	/// ready.
	async fn settle(traffic: &mut TrafficConsumer) -> Option<TrafficFrame> {
		use futures::FutureExt;
		for _ in 0..8 {
			tokio::task::yield_now().await;
		}
		traffic
			.next()
			.now_or_never()
			.map(|frame| frame.expect("read").expect("frame"))
	}

	/// Node A (100) and node B (40) merged to 140, then node A departs and the
	/// aggregator notices. Returns A's frame so a test can bring it back with its
	/// counters intact, plus the still-live node B.
	async fn depart_node_a(origin: &origin::Producer, traffic: &mut TrafficConsumer) -> (TrafficFrame, NodeBroadcast) {
		let mut node_a = NodeBroadcast::new(origin, "acme", "a");
		let mut node_b = NodeBroadcast::new(origin, "acme", "b");
		node_a.publish("acme/room", 100);
		node_b.publish("acme/room", 40);
		read_until_bytes(traffic, "acme/room", 140).await;

		let frame = node_a.frame.clone();
		drop(node_a);
		settle(traffic).await;
		assert_eq!(traffic.inner.nodes.len(), 2, "a departed node lingers for its grace");
		(frame, node_b)
	}

	const GRACE: Duration = Duration::from_secs(60);

	#[tokio::test(start_paused = true)]
	async fn return_within_grace_resumes_counters() {
		// A node returning within the grace with its counters intact replaces
		// its own kept contribution: no traffic counts twice.
		let origin = produce_origin();
		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		let (frame, _node_b) = depart_node_a(&origin, &mut traffic).await;

		tokio::time::advance(GRACE - Duration::from_secs(1)).await;
		let mut node_a = NodeBroadcast::new(&origin, "acme", "a");
		node_a.frame = frame;
		node_a.publish("acme/room", 20);

		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 160).await;
		assert_eq!(frame.get("acme/room").expect("entry").bytes, 160, "100 + 20 + 40");
		assert!(traffic.inner.retired.is_empty(), "nothing folded");
	}

	#[tokio::test(start_paused = true)]
	async fn return_after_grace_counts_twice() {
		// After the grace, a departed node folds into the retired total and its
		// entry is dropped. If the same path then returns with its counters
		// intact, its pre-departure traffic counts twice: the accepted, bounded
		// cost of forgetting it. The total still never regresses.
		let origin = produce_origin();
		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		let (frame, _node_b) = depart_node_a(&origin, &mut traffic).await;

		tokio::time::advance(GRACE).await;
		assert!(
			settle(&mut traffic).await.is_none(),
			"a fold leaves the merged view alone"
		);
		assert_eq!(traffic.inner.nodes.len(), 1, "the departed node folded");
		assert_eq!(retired_bytes(&traffic, "acme/room"), Some(100));

		let mut node_a = NodeBroadcast::new(&origin, "acme", "a");
		node_a.frame = frame;
		node_a.publish("acme/room", 20);

		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 260).await;
		assert_eq!(
			frame.get("acme/room").expect("entry").bytes,
			260,
			"retired 100 + returned 120 + 40"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn restart_after_grace_adds_to_the_total() {
		// A node returning after the grace with fresh counters (it restarted)
		// adds to the retired total instead of regressing it. No poll runs
		// between the grace elapsing and the return, so the return itself must
		// fold the expired entry.
		let origin = produce_origin();
		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		let (_frame, _node_b) = depart_node_a(&origin, &mut traffic).await;

		tokio::time::advance(GRACE).await;

		let mut node_a = NodeBroadcast::new(&origin, "acme", "a");
		node_a.publish("acme/room", 30);

		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 170).await;
		assert_eq!(frame.get("acme/room").expect("entry").bytes, 170, "100 + 30 + 40");
	}

	/// Node A (100, under a minted identity) and node B (40) merged to 140, then A
	/// departs and returns `after` later through a new session, which mints a new
	/// identity, with its counters intact plus 20.
	async fn reconnect_minted(after: Duration) -> (TrafficConsumer, NodeBroadcast) {
		let origin = produce_origin();
		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		let mut node_a = NodeBroadcast::with_identity(&origin, "acme", "a", moq_net::fuzz::minted_identity());
		let mut node_b = NodeBroadcast::new(&origin, "acme", "b");
		node_a.publish("acme/room", 100);
		node_b.publish("acme/room", 40);
		read_until_bytes(&mut traffic, "acme/room", 140).await;

		let frame = node_a.frame.clone();
		drop(node_a);
		settle(&mut traffic).await;

		tokio::time::advance(after).await;
		let mut node_a = NodeBroadcast::with_identity(&origin, "acme", "a", moq_net::fuzz::minted_identity());
		node_a.frame = frame;
		node_a.publish("acme/room", 20);
		// The node outlives the test's reads, like node B.
		std::mem::forget(node_a);
		(traffic, node_b)
	}

	#[tokio::test(start_paused = true)]
	async fn minted_reconnect_within_grace_counts_once() {
		// A session mints a fresh identity per announcement below lite-07, so a
		// reconnected node arrives under a new identity with its counters intact.
		// It continues its own entry: once the grace passes, nothing it reported
		// before the reconnect folds into the retired total on top of it.
		let (mut traffic, _node_b) = reconnect_minted(GRACE - Duration::from_secs(1)).await;
		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 160).await;
		assert_eq!(frame.get("acme/room").expect("entry").bytes, 160, "100 + 20 + 40");

		tokio::time::advance(GRACE).await;
		settle(&mut traffic).await;
		assert_eq!(traffic.inner.nodes.len(), 2, "one entry per node");
		assert!(traffic.inner.retired.is_empty(), "nothing folded");
		assert_eq!(
			publisher(&traffic.inner.merged())
				.get("acme/room")
				.expect("entry")
				.bytes,
			160
		);
	}

	#[tokio::test(start_paused = true)]
	async fn minted_reconnect_after_grace_starts_over() {
		// Past the grace the departed entry has folded, so a minted return starts
		// over and counts its earlier traffic twice, as for any route.
		let (mut traffic, _node_b) = reconnect_minted(GRACE).await;
		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 260).await;
		assert_eq!(
			frame.get("acme/room").expect("entry").bytes,
			260,
			"retired 100 + returned 120 + 40"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn minted_restart_within_grace_keeps_path_traffic() {
		// A restarted node reached through an older wire also returns under a
		// new minted identity within the grace, but with a new bucket epoch and
		// fresh counters: its earlier per-path traffic stays counted, as for a
		// restart under a named identity, instead of resetting under the new run.
		let origin = produce_origin();
		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		let mut node_a = NodeBroadcast::with_identity(&origin, "acme", "a", moq_net::fuzz::minted_identity());
		let mut node_b = NodeBroadcast::new(&origin, "acme", "b");
		node_a.publish("acme/room", 100);
		node_b.publish("acme/room", 40);
		read_until_bytes(&mut traffic, "acme/room", 140).await;

		drop(node_a);
		settle(&mut traffic).await;

		let epoch: Epoch = "01900000-0000-7000-8000-000000000100".parse().unwrap();
		let mut node_a = NodeBroadcast::with_epoch(&origin, "acme", "a", moq_net::fuzz::minted_identity(), epoch);
		node_a.publish("acme/room", 30);
		let frame = read_monotonic_until(&mut traffic, "acme/room", 140, 170).await;
		assert_eq!(frame.get("acme/room").expect("entry").bytes, 170, "100 + 30 + 40");

		tokio::time::advance(GRACE).await;
		node_a.publish("acme/room", 5);
		let frame = read_monotonic_until(&mut traffic, "acme/room", 170, 175).await;
		assert_eq!(frame.get("acme/room").expect("entry").bytes, 175, "100 + 35 + 40");
	}

	#[tokio::test(start_paused = true)]
	async fn failed_reader_does_not_fold_while_announced() {
		// A node whose reader failed under a still-announced broadcast keeps its
		// own entry past the grace: only an unannounced node is forgotten.
		let origin = produce_origin();
		let mut node_a = NodeBroadcast::new(&origin, "acme", "a");
		node_a.publish("acme/room", 100);

		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);
		read_until_bytes(&mut traffic, "acme/room", 100).await;

		node_a.fail_traffic();
		settle(&mut traffic).await;
		tokio::time::advance(GRACE * 2).await;
		settle(&mut traffic).await;
		assert_eq!(traffic.inner.nodes.len(), 1, "still announced, so not folded");
		assert!(traffic.inner.retired.is_empty());
	}

	#[tokio::test]
	async fn a_zero_grace_is_refused() {
		let built = Consumer::new(produce_origin().consume(), Config::new().with_grace(Duration::ZERO));
		assert!(matches!(built, Err(crate::Error::ZeroGrace)));
	}

	#[test]
	fn peer_counters_saturate() {
		let mut total = Traffic::default();
		total.bytes = u64::MAX - 1;
		let mut other = Traffic::default();
		other.bytes = 5;
		total.add(other);
		assert_eq!(total.bytes, u64::MAX);
	}

	#[tokio::test(start_paused = true)]
	async fn churn_keeps_nodes_bounded() {
		// Distinct nodes come and go, as identities make every restart do. The
		// node map holds only the live node plus those within their grace, while
		// the merged total stays exact and never regresses.
		const CHURN: u64 = 64;
		const STEP: Duration = Duration::from_secs(15);

		let origin = produce_origin();
		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut traffic = traffic(&agg);

		for i in 0..CHURN {
			let mut node = NodeBroadcast::new(&origin, "acme", &format!("n{i}"));
			node.publish("acme/room", 10);
			let want = 10 * (i + 1);
			let frame = read_monotonic_until(&mut traffic, "acme/room", 10 * i, want).await;
			assert_eq!(frame.get("acme/room").expect("entry").bytes, want);

			drop(node);
			settle(&mut traffic).await;
			tokio::time::advance(STEP).await;

			// Departures within the last grace, plus one that came due since the
			// last poll.
			let bound = (GRACE.as_secs() / STEP.as_secs() + 1) as usize;
			assert!(
				traffic.inner.nodes.len() <= bound,
				"{} nodes after {} departures",
				traffic.inner.nodes.len(),
				i + 1
			);
		}

		tokio::time::advance(GRACE).await;
		settle(&mut traffic).await;
		assert!(traffic.inner.nodes.is_empty(), "every departed node folded");
		assert_eq!(retired_bytes(&traffic, "acme/room"), Some(10 * CHURN));
	}

	#[tokio::test(start_paused = true)]
	async fn unannounce_retires_live_gauges() {
		// A departed node's totals stay in the merged view, but its live gauges
		// retire: the aggregate must not show phantom viewers or broadcasts for
		// a node that is gone.
		let origin = produce_origin();
		let mut node_a = NodeBroadcast::new(&origin, "acme", "a");

		let mut published = Traffic::default();
		published.announces_started = 2;
		published.announces_ended = 1;
		published.broadcasts_started = 3;
		published.broadcasts_ended = 1;
		published.subscriptions_started = 4;
		published.subscriptions_ended = 1;
		published.bytes = 100;
		node_a.frame.insert("acme/room".to_string(), published);
		node_a.publish("acme/room", 0);

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut traffic = traffic(&agg);
		let frame = read_until_bytes(&mut traffic, "acme/room", 100).await;
		let snap = frame.get("acme/room").expect("entry");
		assert!(snap.announces_started > snap.announces_ended);
		assert_eq!(snap.active_broadcasts(), 2);
		assert_eq!(snap.active_subscriptions(), 3);

		// The node departs with those sessions still open.
		drop(node_a);

		// The totals stay; the live gauges retire.
		let frame = traffic.next().await.expect("read").expect("frame");
		let snap = frame.get("acme/room").expect("entry");
		assert_eq!(snap.bytes, 100, "cumulative totals stay");
		assert_eq!(snap.announces_started, snap.announces_ended, "no phantom announcement");
		assert_eq!(snap.active_broadcasts(), 0, "no phantom broadcasts");
		assert_eq!(snap.active_subscriptions(), 0, "no phantom subscriptions");
	}

	#[tokio::test(start_paused = true)]
	async fn merges_sessions_across_nodes() {
		// Session presence sums per stats label across nodes.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let node_b = node_producer(&origin, "b");

		// Each node needs a live broadcast to announce; the sessions ride the same
		// bucket.
		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 8).await;
		let _fb = feed(&node_b, Tier::default(), "acme", "acme/room", 8).await;
		let _sa = node_a
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		let _sb = node_b
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut sessions = sessions(&agg);

		loop {
			let frame = sessions.next().await.expect("read").expect("frame");
			// Each feed opens one session ("acme" label) plus the explicit ones,
			// summed across both nodes.
			if frame.get("acme").map(|p| p.active()) >= Some(4) {
				break;
			}
		}
	}

	#[tokio::test(start_paused = true)]
	async fn unannounce_drops_sessions_immediately() {
		// Unlike traffic, the sessions track is a gauge: a node's unannounce must stop
		// counting its sessions immediately, not pin a stale gauge.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let node_b = node_producer(&origin, "b");

		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 8).await;
		let fb = feed(&node_b, Tier::default(), "acme", "acme/room", 8).await;
		let _sa = node_a
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		let sb = node_b
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("acme")));
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut sessions = sessions(&agg);

		loop {
			let frame = sessions.next().await.expect("read").expect("frame");
			// Each feed opens one session ("acme" label) plus the explicit ones,
			// summed across both nodes.
			if frame.get("acme").map(|p| p.active()) >= Some(4) {
				break;
			}
		}

		// Node B departs: its sessions leave the gauge at once.
		drop(fb);
		drop(sb);
		drop(node_b);
		drive_tick().await;

		let frame = sessions.next().await.expect("read").expect("frame");
		let acme = frame.get("acme").expect("node a's sessions");
		assert_eq!(acme.active(), 2, "presence drops immediately");
		assert_eq!(acme.sessions_started, 2, "the departed node's count leaves with it");
	}

	/// Read merged frames until `done` accepts one, asserting `monotonic` holds
	/// between each frame and the one before.
	async fn read_until<V: Mergeable + std::fmt::Debug>(
		merged: &mut impl Frames<V>,
		monotonic: impl Fn(&V, &V) -> bool,
		done: impl Fn(&BTreeMap<String, V>) -> bool,
	) -> BTreeMap<String, V> {
		let mut prev: Option<BTreeMap<String, V>> = None;
		loop {
			let frame = merged.frame().await;
			if let Some(prev) = &prev {
				for (key, before) in prev {
					let after = frame.get(key).cloned().unwrap_or_default();
					assert!(monotonic(before, &after), "{key} regressed: {before:?} -> {after:?}");
				}
			}
			if done(&frame) {
				return frame;
			}
			prev = Some(frame);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn merges_totals_and_keeps_a_departed_node() {
		// The totals sum per tier across nodes, and a departed node keeps its
		// cumulative counters with its sessions closed.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let node_b = node_producer(&origin, "b");
		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 100).await;
		let fb = feed(&node_b, Tier::default(), "acme", "acme/room", 40).await;
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut totals = agg.totals();
		let grew = |before: &Totals, after: &Totals| !after.regressed(before);
		let frame = read_until(&mut totals.inner, grew, |frame| {
			frame
				.get("")
				.is_some_and(|t| t.publisher.bytes == 140 && t.sessions.active() == 2)
		})
		.await;
		assert_eq!(frame[""].publisher.subscriptions_started, 2);

		drop(fb);
		drop(node_b);
		drive_tick().await;
		let frame = read_until(&mut totals.inner, grew, |frame| frame[""].sessions.active() == 1).await;
		assert_eq!(frame[""].publisher.bytes, 140, "the departed node's bytes stay");
		assert_eq!(frame[""].sessions.sessions_started, 2);
		assert_eq!(frame[""].publisher.active_subscriptions(), 1, "no phantom subscription");
	}

	#[tokio::test(start_paused = true)]
	async fn a_relisted_bucket_adds_its_new_epoch() {
		// A bucket's track that lingers out and is listed again starts a new epoch
		// counted from zero: the reader follows the listing to it, and its totals
		// add to the old epoch's instead of regressing.
		let origin = produce_origin();
		let node = crate::produce::spawned(Producer::new(
			produce::Config::new(origin.clone())
				.with_node(Path::from_static("a"))
				.with_depth(1)
				.with_linger(Duration::ZERO),
		));
		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut bucket = agg.bucket(moq_net::Path::from_static("acme"));

		let session = node
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
				"acme/live",
			)));
		drive_tick().await;
		let mut started = 0;
		let mut read_until = async |want: u64, active: u64| loop {
			let frame = bucket.next().await.expect("read").expect("frame");
			let sessions = frame.get("").map(|bucket| bucket.sessions).unwrap_or_default();
			assert!(sessions.sessions_started >= started, "regressed: {sessions:?}");
			started = sessions.sessions_started;
			if (started, sessions.active()) == (want, active) {
				return;
			}
		};
		read_until(1, 1).await;

		// Empty past the zero linger: the track finishes and is unlisted.
		drop(session);
		for _ in 0..3 {
			drive_tick().await;
		}
		let _session = node
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(
				"acme/live",
			)));
		drive_tick().await;
		read_until(2, 1).await;
	}

	/// A hand-published node broadcast at `.stats/node/<node>` with a plain
	/// totals track and no identity, so a new one at the same path is that node
	/// restarting without telling the reader.
	struct TotalsNode {
		_source: origin::Route,
		totals: moq_json::snapshot::Producer<TotalsFrame>,
		track: track::Producer,
	}

	impl TotalsNode {
		fn new(origin: &origin::Producer, node: &str) -> Self {
			Self::from_options(origin, node, moq_net::origin::RouteOptions::default())
		}

		fn with_identity(origin: &origin::Producer, node: &str, identity: moq_net::Identity) -> Self {
			Self::from_options(
				origin,
				node,
				moq_net::origin::RouteOptions::default().with_identity(identity, 0),
			)
		}

		fn from_options(origin: &origin::Producer, node: &str, options: moq_net::origin::RouteOptions) -> Self {
			let source = origin
				.route(format!(".stats/node/{node}").as_str(), options)
				.expect("create broadcast");
			let track = source
				.broadcast()
				.create_track(TOTALS_TRACK, timed())
				.expect("create track");
			let config = moq_json::snapshot::Config::default().with_deltas(false);
			Self {
				_source: source,
				totals: moq_json::snapshot::Producer::new(track.clone(), config),
				track,
			}
		}

		/// Publish the default tier's cumulative byte count.
		fn publish(&mut self, bytes: u64) {
			let mut totals = Totals::default();
			totals.publisher.bytes = bytes;
			self.totals
				.update(&TotalsFrame::from([(String::new(), totals)]), next_stamp(&self.track))
				.expect("publish");
		}
	}

	#[tokio::test(start_paused = true)]
	async fn totals_never_regress_on_a_restart() {
		// A node returning under a new identity with a lower counter: its old
		// readout stays as its own contribution, so the merged totals keep growing.
		let origin = produce_origin();
		let mut node_a = TotalsNode::new(&origin, "a");
		let mut node_b = TotalsNode::new(&origin, "b");
		node_a.publish(100);
		node_b.publish(40);

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut totals = agg.totals();
		let grew = |before: &Totals, after: &Totals| after.publisher.bytes >= before.publisher.bytes;
		read_until(&mut totals.inner, grew, |frame| frame[""].publisher.bytes == 140).await;

		drop(node_a);
		let mut node_a = TotalsNode::new(&origin, "a");
		node_a.publish(30);
		read_until(&mut totals.inner, grew, |frame| frame[""].publisher.bytes == 170).await;

		// It keeps counting from its new readout.
		node_a.publish(35);
		read_until(&mut totals.inner, grew, |frame| frame[""].publisher.bytes == 175).await;
	}

	#[tokio::test(start_paused = true)]
	async fn minted_reconnect_detects_a_restart() {
		// A restarted node reached through an older wire comes back under a new
		// minted identity, which takes over its entry; its counter going down
		// shows the restart, so the old readout folds and the new one adds to
		// it, through and past the grace.
		let origin = produce_origin();
		let mut node_a = TotalsNode::with_identity(&origin, "a", moq_net::fuzz::minted_identity());
		node_a.publish(100);

		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		let mut totals = agg.totals();
		let grew = |before: &Totals, after: &Totals| after.publisher.bytes >= before.publisher.bytes;
		read_until(&mut totals.inner, grew, |frame| frame[""].publisher.bytes == 100).await;

		drop(node_a);
		let mut node_a = TotalsNode::with_identity(&origin, "a", moq_net::fuzz::minted_identity());
		node_a.publish(30);
		read_until(&mut totals.inner, grew, |frame| frame[""].publisher.bytes == 130).await;
		assert_eq!(totals.inner.nodes.len(), 1, "the reconnect continues the node's entry");

		tokio::time::advance(GRACE).await;
		node_a.publish(35);
		read_until(&mut totals.inner, grew, |frame| frame[""].publisher.bytes == 135).await;
		assert_eq!(totals.inner.retired[""].publisher.bytes, 100, "the first run folded");
	}

	/// A node announced at `.stats/node/a`, ready to observe frames by hand.
	fn hand_merged<V: Mergeable>() -> (Merged<Keyed<V>>, (Path, Identity)) {
		let origin = produce_origin();
		let path = Path::from_static(".stats/node/a");
		let identity: Identity = "a".parse().unwrap();
		let mut merged = Merged::<Keyed<V>>::new(origin.consume(), &Config::new(), "p".into());
		merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), identity.clone(), true);
		(merged, (path, identity))
	}

	#[test]
	fn outcomes_survive_node_departure_resume_and_counter_only_reset() {
		let (mut merged, key) = hand_merged::<Presence>();
		let sample = |refused, failed| {
			let mut value = Presence::default();
			value.sessions_refused.forbidden = refused;
			value.sessions_failed.transport = failed;
			value
		};
		let path = Path::from_static(".stats/node/b");
		merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), "b".parse().unwrap(), true);
		let second = (path, "b".parse().unwrap());
		merged
			.nodes
			.get_mut(&second)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), sample(2, 1))]));

		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), sample(5, 3))]));
		merged.nodes.get_mut(&key).unwrap().depart();
		assert_eq!(merged.merged()[""], sample(7, 4));
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), sample(5, 3))]));
		assert_eq!(
			merged.merged()[""],
			sample(7, 4),
			"same identity does not count old errors again"
		);
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), sample(6, 4))]));
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), sample(2, 1))]));
		assert_eq!(
			merged.merged()[""],
			sample(10, 6),
			"outcome-only reset starts a fresh segment"
		);
	}

	#[test]
	fn a_reset_closes_the_old_open_pairs() {
		let (mut merged, key) = hand_merged::<Presence>();
		let presence = |started, ended| {
			let mut presence = Presence::default();
			presence.sessions_started = started;
			presence.sessions_ended = ended;
			presence
		};
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), presence(5, 3))]));
		node.observe(BTreeMap::from([(String::new(), presence(6, 4))]));
		assert_eq!(merged.merged()[""], presence(6, 4), "growth is not a reset");

		// Held again from zero: the two sessions open before the reset ended.
		let node = merged.nodes.values_mut().next().expect("node");
		node.observe(BTreeMap::from([(String::new(), presence(1, 0))]));
		assert_eq!(merged.merged()[""], presence(7, 6));
	}

	#[test]
	fn request_totals_survive_departure_resume_and_request_only_reset() {
		let (mut merged, key) = hand_merged::<Presence>();
		let request = |requests| {
			let mut presence = Presence::default();
			presence.requests = requests;
			presence
		};
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), request(5))]));
		merged.nodes.get_mut(&key).unwrap().depart();
		assert_eq!(merged.merged()[""], request(5));
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), request(5))]));
		assert_eq!(
			merged.merged()[""],
			request(5),
			"resuming does not admit requests again"
		);
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), request(6))]));
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([(String::new(), request(2))]));
		assert_eq!(
			merged.merged()[""],
			request(8),
			"request-only regression begins another segment"
		);
	}

	#[test]
	fn byte_only_regression_begins_another_segment() {
		let (mut merged, key) = hand_merged::<Presence>();
		let bytes = |sent, received| {
			let mut presence = Presence::default();
			presence.sent_bytes = sent;
			presence.received_bytes = received;
			presence
		};
		let node = merged.nodes.get_mut(&key).unwrap();
		node.observe(BTreeMap::from([(String::new(), bytes(6, 4))]));
		node.observe(BTreeMap::from([(String::new(), bytes(2, 1))]));
		assert_eq!(merged.merged()[""], bytes(8, 5));
	}

	#[test]
	fn a_resume_reopens_closed_pairs_without_going_down() {
		let (mut merged, key) = hand_merged::<Presence>();
		let presence = |started, ended| {
			let mut presence = Presence::default();
			presence.sessions_started = started;
			presence.sessions_ended = ended;
			presence.subscribers = Some(started - ended);
			presence
		};
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), presence(5, 3))]));
		assert_eq!(merged.merged()[""], presence(5, 3));

		// The node departs: its two open sessions read as ended.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.depart();
		assert_eq!(merged.merged()[""], presence(5, 5));

		// The same identity resumes with those sessions still open: they start
		// again rather than un-end, so no counter goes down.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), presence(5, 3))]));
		assert_eq!(merged.merged()[""], presence(7, 5));
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), presence(6, 4))]));
		assert_eq!(merged.merged()[""], presence(8, 6));

		// A departure followed by a reset folds the closed readout instead.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.depart();
		assert_eq!(merged.merged()[""], presence(8, 8));
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), presence(1, 0))]));
		assert_eq!(merged.merged()[""], presence(9, 8));
	}

	#[tokio::test(start_paused = true)]
	async fn traffic_resume_reopens_closed_pairs_without_going_down() {
		let origin = produce_origin();
		let identity = "01900000-0000-7000-8000-000000000001".parse().unwrap();
		let mut node = NodeBroadcast::with_identity(&origin, "acme", "a", identity);
		let mut raw = Traffic::default();
		raw.announces_started = 5;
		raw.announces_ended = 3;
		raw.broadcasts_started = 4;
		raw.broadcasts_ended = 1;
		raw.subscriptions_started = 6;
		raw.subscriptions_ended = 2;
		raw.bytes = 100;
		node.frame.insert("acme/room".into(), raw);
		node.publish("acme/room", 0);

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut traffic = traffic(&agg);
		let grew = |before: &Traffic, after: &Traffic| !after.regressed(before);
		read_until(&mut traffic, grew, |frame| frame.get("acme/room") == Some(&raw)).await;
		node.source.withdraw();
		let departed = raw.retire();
		read_until(&mut traffic, grew, |frame| {
			assert!(!frame["acme/room"].regressed(&raw));
			frame["acme/room"] == departed
		})
		.await;

		// The same publisher identity returns with all three pairs still open.
		node.source.announce().expect("reannounce identity");
		let mut expected = raw;
		expected.announces_started = 7;
		expected.announces_ended = 5;
		expected.broadcasts_started = 7;
		expected.broadcasts_ended = 4;
		expected.subscriptions_started = 10;
		expected.subscriptions_ended = 6;
		let resumed = read_until(&mut traffic, grew, |frame| {
			assert!(!frame["acme/room"].regressed(&departed), "{departed:?} -> {frame:?}");
			frame["acme/room"] == expected
		})
		.await;
		let resumed = resumed["acme/room"];
		assert_eq!(resumed.announces_started - resumed.announces_ended, 2);
		assert_eq!(resumed.active_broadcasts(), raw.active_broadcasts());
		assert_eq!(resumed.active_subscriptions(), raw.active_subscriptions());
		assert_eq!(resumed.bytes, raw.bytes, "flow counters are not reopened");

		node.publish("acme/room", 20);
		expected.bytes = 120;
		read_until(&mut traffic, grew, |frame| {
			assert!(!frame["acme/room"].regressed(&resumed));
			frame["acme/room"] == expected
		})
		.await;
	}

	#[test]
	fn a_resume_reopens_only_the_pairs_still_open() {
		let (mut merged, key) = hand_merged::<Traffic>();
		let traffic = |started, ended| {
			let mut traffic = Traffic::default();
			traffic.subscriptions_started = started;
			traffic.subscriptions_ended = ended;
			traffic
		};
		let frame = |started, ended| BTreeMap::from([("room".into(), traffic(started, ended))]);
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(frame(5, 3));
		node.depart();
		assert_eq!(merged.merged()["room"], traffic(5, 5));

		// One of the two open subscriptions ended while the node was away.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(frame(5, 4));
		assert_eq!(merged.merged()["room"], traffic(6, 5));
		let node = merged.nodes.get_mut(&key).expect("node");
		node.depart();
		assert_eq!(merged.merged()["room"], traffic(6, 6));

		// Every subscription ended while away: nothing reopens.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(frame(5, 5));
		assert_eq!(merged.merged()["room"], traffic(6, 6));
	}

	#[test]
	fn traffic_reset_discards_reopened_pairs() {
		let (mut merged, key) = hand_merged::<Traffic>();
		let mut raw = Traffic::default();
		raw.subscriptions_started = 4;
		raw.subscriptions_ended = 1;
		raw.bytes = 100;
		let frame = || BTreeMap::from([("room".into(), raw)]);
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(frame());
		node.depart();
		node.observe(frame());
		let mut expected = raw;
		expected.subscriptions_started = 7;
		expected.subscriptions_ended = 4;
		assert_eq!(merged.merged()["room"], expected);
		let node = merged.nodes.get_mut(&key).expect("node");
		node.depart();
		node.observe(frame());
		expected.subscriptions_started = 10;
		expected.subscriptions_ended = 7;
		assert_eq!(merged.merged()["room"], expected);

		// Regressing counters reset within the same identity, even after a resume.
		let mut reset = Traffic::default();
		reset.subscriptions_started = 1;
		reset.bytes = 10;
		let node = merged.nodes.get_mut(&key).expect("node");
		node.depart();
		node.observe(BTreeMap::from([("room".into(), reset)]));
		assert_eq!(merged.merged()["room"], reset);

		// Removing a path also resets its counters when it returns.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.depart();
		node.observe(BTreeMap::from([("room".into(), reset)]));
		node.observe(BTreeMap::new());
		assert!(merged.merged().is_empty());
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([("room".into(), reset)]));
		assert_eq!(merged.merged()["room"], reset);
	}

	#[test]
	fn a_resume_reopens_the_pairs_inside_totals() {
		let (mut merged, key) = hand_merged::<Totals>();
		let mut totals = Totals::default();
		totals.publisher.bytes = 10;
		totals.publisher.subscriptions_started = 4;
		totals.publisher.subscriptions_ended = 1;
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), totals)]));
		node.depart();
		let departed = merged.merged()[""];
		assert_eq!(departed.publisher.subscriptions_ended, 4);

		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), totals)]));
		let resumed = merged.merged()[""];
		assert!(!resumed.regressed(&departed), "{departed:?} -> {resumed:?}");
		assert_eq!(resumed.publisher.bytes, 10, "flow counters are not reopened");
		assert_eq!(resumed.publisher.active_subscriptions(), 3);
	}

	#[tokio::test(start_paused = true)]
	async fn presence_survives_join_leave_and_restart() {
		// One label held across nodes: a node joining adds its sessions, one
		// leaving closes its sessions but keeps its count, and a restarted node
		// is a new identity that adds to it. The merged count never goes down.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 8).await;
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut presence = agg.presence(moq_net::Path::from_static("acme"));
		let grew = |before: &Presence, after: &Presence| !after.regressed(before);
		read_until(&mut presence.inner, grew, |frame| {
			frame.get("").is_some_and(|p| p.active() == 1)
		})
		.await;

		// Join.
		let node_b = node_producer(&origin, "b");
		let fb = feed(&node_b, Tier::default(), "acme", "acme/room", 8).await;
		read_until(&mut presence.inner, grew, |frame| frame[""].active() == 2).await;

		// Leave.
		drop(fb);
		drop(node_b);
		let frame = read_until(&mut presence.inner, grew, |frame| frame[""].active() == 1).await;
		assert_eq!(frame[""].sessions_started, 2);

		// Restart: a new identity at node b's path.
		let node_b = node_producer(&origin, "b");
		let _fb = feed(&node_b, Tier::default(), "acme", "acme/room", 8).await;
		let frame = read_until(&mut presence.inner, grew, |frame| frame[""].active() == 2).await;
		assert_eq!(frame[""].sessions_started, 3);
	}

	#[tokio::test(start_paused = true)]
	async fn prefix_survives_join_leave_and_restart() {
		// One prefix held across nodes: a node joining adds its traffic and its
		// children, one leaving closes its subscriptions and drops its children
		// but keeps its rollup, and a restarted node is a new identity that adds to
		// it. The merged rollup never goes down.
		let origin = produce_origin();
		let node_a = node_producer(&origin, "a");
		let _fa = feed(&node_a, Tier::default(), "acme", "acme/room", 8).await;
		drive_tick().await;

		let agg = Consumer::new(origin.consume(), Config::new()).unwrap();
		let mut prefix = agg.prefix(moq_net::Path::from_static("acme"));
		let grew = |before: &Prefix, after: &Prefix| !after.regressed(before);
		let live = |count| {
			move |frame: &PrefixFrame| {
				frame
					.get("")
					.is_some_and(|p| p.publisher.active_subscriptions() == count)
			}
		};
		let frame = read_until(&mut prefix.inner, grew, live(1)).await;
		assert_eq!(frame[""].children["room"].publisher.bytes, 8);

		// Join.
		let node_b = node_producer(&origin, "b");
		let fb = feed(&node_b, Tier::default(), "acme", "acme/other", 5).await;
		let frame = read_until(&mut prefix.inner, grew, live(2)).await;
		assert_eq!(frame[""].publisher.bytes, 13);
		assert_eq!(frame[""].children.len(), 2);

		// Leave: node b's child leaves the map, its tail stays in the rollup.
		drop(fb);
		drop(node_b);
		let frame = read_until(&mut prefix.inner, grew, live(1)).await;
		assert_eq!(frame[""].publisher.bytes, 13);
		assert_eq!(frame[""].publisher.subscriptions_started, 2);
		assert!(!frame[""].children.contains_key("other"), "{frame:?}");

		// Restart: a new identity at node b's path.
		let node_b = node_producer(&origin, "b");
		let _fb = feed(&node_b, Tier::default(), "acme", "acme/other", 3).await;
		let frame = read_until(&mut prefix.inner, grew, |frame| {
			live(2)(frame) && frame[""].publisher.bytes == 16
		})
		.await;
		assert_eq!(frame[""].publisher.subscriptions_started, 3);
		assert_eq!(
			frame[""].children["other"].publisher.bytes, 3,
			"the new identity's child"
		);
	}

	#[test]
	fn a_path_announced_on_two_nodes_reads_its_earliest_start() {
		let (mut merged, key) = hand_merged::<Usage>();
		let usage = |since| {
			let mut usage = Usage::default();
			usage.subscriber.announces_started = 1;
			usage.announced.subscriber = Some(since);
			usage
		};
		let path = Path::from_static(".stats/node/b");
		merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), "b".parse().unwrap(), true);
		let second = (path, "b".parse().unwrap());
		merged
			.nodes
			.get_mut(&key)
			.unwrap()
			.observe(BTreeMap::from([("live".to_string(), usage(2_000))]));
		merged
			.nodes
			.get_mut(&second)
			.unwrap()
			.observe(BTreeMap::from([("live".to_string(), usage(1_000))]));
		assert_eq!(merged.merged()["live"].announced.subscriber, Some(1_000));

		// The earlier node leaves: its start goes with it.
		merged.nodes.get_mut(&second).unwrap().depart();
		assert_eq!(merged.merged()["live"].announced.subscriber, Some(2_000));
	}

	#[test]
	fn a_prefix_reset_keeps_the_rollup_and_drops_the_children() {
		let (mut merged, key) = hand_merged::<Prefix>();
		let prefix = |bytes, child: Option<u64>| {
			let mut prefix = Prefix::default();
			prefix.publisher.bytes = bytes;
			prefix.own.publisher.bytes = bytes;
			if let Some(child) = child {
				let mut usage = Usage::default();
				usage.publisher.bytes = child;
				prefix.children.insert("cam".into(), usage);
			}
			prefix
		};
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), prefix(10, Some(4)))]));
		assert_eq!(merged.merged()[""], prefix(10, Some(4)));

		// A child leaving the map is not a reset.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), prefix(10, None))]));
		assert_eq!(merged.merged()[""], prefix(10, None));

		// Held again from zero: the old rollup is a baseline, the children are
		// only the live ones.
		let node = merged.nodes.get_mut(&key).expect("node");
		node.observe(BTreeMap::from([(String::new(), prefix(3, Some(1)))]));
		assert_eq!(merged.merged()[""], {
			let mut expected = prefix(13, Some(1));
			expected.own.publisher.bytes = 13;
			expected
		});

		// A departed node keeps its rollup and drops its children.
		merged.nodes.get_mut(&key).expect("node").depart();
		assert_eq!(merged.merged()[""], {
			let mut expected = prefix(13, None);
			expected.own.publisher.bytes = 13;
			expected
		});
	}

	/// An active read of an unlisted track, for observing snapshots by hand.
	fn unlisted_reader<F: serde::de::DeserializeOwned>() -> Reader<F> {
		let broadcast = broadcast::Producer::new(broadcast::Info::default());
		let _track = broadcast.create_track(TOTALS_TRACK, timed()).unwrap();
		let consumer = broadcast.consume().track(TOTALS_TRACK).unwrap();
		Reader::Active(Box::new(SnapshotReader {
			consumer: moq_json::snapshot::Consumer::new(consumer, Default::default()),
			listed: None,
		}))
	}

	fn totals_at(stamp: u64, bytes: u64) -> moq_json::Timed<TotalsFrame> {
		let mut totals = Totals::default();
		totals.publisher.bytes = bytes;
		moq_json::Timed::new(
			TotalsFrame::from([(String::new(), totals)]),
			Timestamp::from_millis(stamp).unwrap(),
		)
	}

	#[test]
	fn a_lagging_snapshot_on_an_unlisted_track_is_dropped() {
		// A re-resolve can land on a relay still behind the node's newest
		// snapshot; its older counters must not fold as a reset.
		let (mut merged, key) = hand_merged::<Totals>();
		let node = merged.nodes.get_mut(&key).unwrap();
		node.reader = unlisted_reader();
		let mut retired = TotalsFrame::new();
		assert!(node.observe_snapshot(totals_at(2, 120), &mut retired));
		node.reader = unlisted_reader();
		assert!(!node.observe_snapshot(totals_at(1, 100), &mut retired));
		assert!(
			node.observe_snapshot(totals_at(2, 120), &mut retired),
			"a replay is observed"
		);
		assert_eq!(merged.merged()[""].publisher.bytes, 120);
		assert!(retired.is_empty());
	}

	#[test]
	fn an_adopted_identity_drops_snapshots_older_than_the_node_watermark() {
		// A minted reconnect re-reaching an older snapshot of the same node must
		// not look like a restart and fold its newer readout into `retired`.
		let origin = produce_origin();
		let path = Path::from_static(".stats/node/a");
		let mut merged = Merged::<Keyed<Totals>>::new(origin.consume(), &Config::new(), "p".into());
		let first = moq_net::fuzz::minted_identity();
		merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), first.clone(), true);
		let mut retired = TotalsFrame::new();
		let node = merged.nodes.get_mut(&(path.clone(), first)).unwrap();
		node.reader = unlisted_reader();
		assert!(node.observe_snapshot(totals_at(5, 100), &mut retired));

		let second = moq_net::fuzz::minted_identity();
		merged.apply_announce(&moq_net::fuzz::announce(path.as_str(), 0), second.clone(), true);
		let node = merged
			.nodes
			.get_mut(&(path, second))
			.expect("the reconnect adopts the entry");
		assert!(node.adopted);
		node.reader = unlisted_reader();
		assert!(!node.observe_snapshot(totals_at(3, 60), &mut retired));
		assert!(node.adopted, "only an accepted snapshot settles the adoption");
		assert!(node.observe_snapshot(totals_at(6, 110), &mut retired));
		assert!(retired.is_empty(), "the same node did not restart");
		assert_eq!(merged.merged()[""].publisher.bytes, 110);
	}
}
