//! The aggregating half: fold every node's stats broadcast into one view.
//!
//! A single-broadcast [`Consumer`](crate::Consumer) reads one
//! `<prefix>/node/<node>` broadcast. This reader watches an origin's announce
//! stream for *every* node broadcast and folds their cumulative counters into
//! one merged frame per track, so a downstream sees a project's whole live
//! traffic as if it came from a single node.

use std::collections::BTreeSet;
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
	Announced, Bucket, BucketFrame, Epoch, Prefix, PrefixFrame, Result, TOTALS_TRACK, Totals, TotalsFrame, Usage,
	parse_bucket_track, parse_node_path, prefix_track,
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
/// to `.stats`); each [`Self::totals`] / [`Self::bucket`] / [`Self::prefix`]
/// call opens its own announce cursor and subscribes to that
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
/// The totals, bucket, and prefix counters never regress: a node's counter
/// going down is that node resetting (a prefix track held again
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
	#[kio::wrapper]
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
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &Waiter) -> Poll<Result<Option<BTreeMap<String, Bucket>>>> {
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
	#[kio::wrapper]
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
			|| self.tracks_peak < prev.tracks_peak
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
			publishers: Vec::new(),
			announced: Announced::default(),
		}
	}

	fn reopen(self, next: &Self) -> Self {
		Self {
			publisher: self.publisher.reopen(&next.publisher),
			subscriber: self.subscriber.reopen(&next.subscriber),
			publishers: Vec::new(),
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

	/// Whether removing this node from the live set can hide paths.
	fn has_paths(&self) -> bool {
		false
	}

	/// Release an unlisted track's paths without closing its counters before
	/// the last snapshot arrives.
	fn unlist(&mut self) -> bool {
		false
	}

	/// Add this contribution to `acc`.
	fn contribute(&self, acc: &mut Self::Merged);

	/// Add the portion that is still live. Sticky counters remain visible after
	/// departure, while live-only maps such as bucket paths do not.
	fn contribute_live(&self, acc: &mut Self::Merged, _live_paths: &BTreeSet<(String, String)>) {
		self.contribute(acc);
	}

	/// Forget the contribution, once it has folded into the retired total.
	fn clear(&mut self);

	/// Whether `frame` comes from a restarted producer rather than the one this
	/// contribution was read from.
	fn restarted(&self, frame: &Self::Frame) -> bool;

	/// Add keys still reported by this node, including a stale reader that remains announced.
	fn live_keys(&self, _keys: &mut BTreeSet<(String, String)>) {}

	/// Drop retired state that no longer has a live node reporting it.
	fn prune_retired<'a>(retired: &mut Self::Merged, live: impl Iterator<Item = &'a Self>)
	where
		Self: 'a,
	{
		let _ = (retired, live);
	}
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
	/// A withdrawn track no longer keeps retired paths live. Its own counters
	/// still contribute wherever another node reports the same path.
	withdrawn: bool,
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
		self.withdrawn = false;
		self.paths.update(paths, reset);
		self.labels.update(labels, reset);
	}

	fn depart(&mut self) -> bool {
		self.totals.leave() | self.paths.leave() | self.labels.leave()
	}

	fn has_paths(&self) -> bool {
		!self.withdrawn && self.paths.last.as_ref().is_some_and(|paths| !paths.is_empty())
	}

	fn unlist(&mut self) -> bool {
		let removed = self.has_paths();
		self.withdrawn = true;
		removed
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

	fn contribute_live(&self, acc: &mut Self::Merged, live_paths: &BTreeSet<(String, String)>) {
		self.totals.each(|tier, totals| {
			let bucket = acc.entry(tier.clone()).or_default();
			bucket.publisher.add(totals.publisher);
			bucket.subscriber.add(totals.subscriber);
			bucket.sessions.add(totals.sessions);
		});
		self.paths.each(|(tier, path), usage| {
			if (!self.withdrawn && !self.paths.stale) || live_paths.contains(&(tier.clone(), path.clone())) {
				let bucket = acc.entry(tier.clone()).or_default();
				bucket.paths.entry(path.clone()).or_default().add(usage);
			}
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

	fn live_keys(&self, keys: &mut BTreeSet<(String, String)>) {
		if !self.withdrawn
			&& let Some(paths) = &self.paths.last
		{
			keys.extend(paths.keys().cloned());
		}
	}

	fn prune_retired<'a>(retired: &mut Self::Merged, live: impl Iterator<Item = &'a Self>)
	where
		Self: 'a,
	{
		let mut paths = BTreeSet::new();
		for shape in live {
			shape.live_keys(&mut paths);
		}
		for (tier, bucket) in retired.iter_mut() {
			bucket
				.paths
				.retain(|path, _| paths.contains(&(tier.clone(), path.clone())));
		}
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
		// Membership alone hides the node's paths, so a takeover in the
		// same poll can keep them live until its first fresh frame.
		self.shape.depart() || (self.departed.is_some() && self.shape.has_paths())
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
		let removed = !failed && self.shape.unlist();
		self.shape.depart() || removed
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
		// A final in-flight frame still counts, but cannot revive an unlisted path.
		if let Reader::Active(reader) = &self.reader
			&& reader
				.listed
				.as_ref()
				.is_some_and(|track| matches!(track.retry, Retry::Withdrawn))
		{
			self.shape.unlist();
		}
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
		S::prune_retired(
			&mut self.retired,
			self.nodes
				.values()
				.filter(|node| node.departed.is_none())
				.map(|node| &node.shape),
		);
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
	/// changed as open pairs closed, gauges left, or paths disappeared.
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
		let mut live_paths = BTreeSet::new();
		for node in self.nodes.values().filter(|node| node.departed.is_none()) {
			node.shape.live_keys(&mut live_paths);
		}
		let mut acc = self.retired.clone();
		for node in self.nodes.values() {
			node.shape.contribute_live(&mut acc, &live_paths);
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
								changed |= node.shape.unlist();
								read.retry = Retry::Withdrawn;
							}
						}
						// Its next listing is new evidence, as after a withdrawal mid-read.
						Reader::Retrying { failed, .. } | Reader::Stalled { failed } if *failed == listed => {
							changed |= node.shape.unlist();
							node.reader.rearm()
						}
						_ => {}
					}
				}
				// A track withdrawn while this node was away has no removal
				// event in its new listing. Wait for a complete inventory.
				Poll::Ready(Ok(Some(broadcast::TracksEvent::Synced)))
					if listing.offered.is_none() && matches!(node.reader, Reader::Waiting) =>
				{
					changed |= node.shape.unlist();
				}
				// Other listing events, including datagram tracks.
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
mod tests;
