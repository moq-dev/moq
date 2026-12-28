//! Traffic counter collection for moq-net sessions.
//!
//! This module only *collects*: build a [`Registry`], hand each session a
//! tier-scoped [`Handle`] via [`Registry::tier`], and read the counters back
//! with [`Registry::snapshot`] (host-level rollup, e.g. a `/metrics` scrape) or
//! [`Registry::report`] (per-broadcast detail). Publishing the counters as MoQ
//! broadcasts lives in the `moq-stats` crate, which drains a [`Registry`] on an
//! interval and writes the JSON stats tracks.
//!
//! Traffic is bucketed by an arbitrary [`Tier`] label chosen by business logic
//! (billing class, region, ...) and, within a tier, by broadcast path and
//! [`Role`] (publisher = egress, subscriber = ingress). Connected sessions are
//! tracked separately per (tier, root, label), counting presence regardless of
//! whether any data flows. The label is a stats key the auth decider picks,
//! independent of what the session may access; the empty label holds sessions
//! without one. The root is the origin path the session is scoped to, so a
//! publisher can show each root only its own sessions; rows that differ only by
//! root share their label.
//!
//! # Where counting happens
//!
//! Counting lives in the model layer, not the wire loops. A session tags its
//! origin pair with a [`Session`] context (`crate::Client::with_stats` /
//! `crate::Server::with_stats`, which call `origin::{Consumer, Producer}`
//! `with_stats`); every derived handle (broadcast, announce, track, group, frame)
//! then attributes its reads (egress = publisher) and writes (ingress =
//! subscriber) through that context. So any protocol that drives the model gets
//! the full counter set for free, and an untagged handle pays nothing.
//!
//! Per-counter semantics:
//!
//! * `announces_started` / `announces_ended`: cumulative broadcast
//!   announce/unannounce events on this `(tier, role)`. Driven by the tagged
//!   announce stream on the egress side, and by `origin::Producer::route`
//!   transitions on the ingress side.
//! * `announced_bytes`: cumulative broadcast-name length summed over each
//!   model-visible announce and unannounce of this broadcast (the name, not the
//!   encoded message size, so hop/framing overhead isn't charged, and the count
//!   is the same across protocol versions). Kept separate from the `bytes`
//!   payload counter.
//! * `broadcasts_started` / `broadcasts_ended`: per-(broadcast, context) egress
//!   subscription sentinel. The first active subscription a context opens for a
//!   broadcast bumps `broadcasts_started`; the last it closes bumps
//!   `broadcasts_ended`. Summed across contexts, `broadcasts_started -
//!   broadcasts_ended` is the number of distinct sessions currently subscribed
//!   (viewers on the egress side).
//! * `subscriptions_started` / `subscriptions_ended`: cumulative track-level
//!   subscriptions opened/dropped (egress `track::Subscriber`, ingress
//!   `track::Producer`).
//! * `fetches`: cumulative group fetches *requested* by a calling context,
//!   counted once per coalesced fetch at request time, a lite-07 subscription
//!   naming every group it reads included. A fetch that resolves to `NotFound`
//!   still counts. Separate from `subscriptions_started` and the viewer
//!   refcount; fetched payload still flows into `bytes` / `frames` / `groups`.
//! * `bytes` / `frames` / `groups`: cumulative payload counters bumped as
//!   groups/frames are read (egress) or written (ingress) in the model. A group
//!   counts with its first counted frame, once per handoff to a reader or wire
//!   stream, so a group handed over and dropped before any frame counts nothing,
//!   nor does an empty group or one a metadata read carries only headers of.
//!   A session's egress `bytes` / `frames` / `groups` count only payload the peer
//!   acknowledged, or that a reliable link such as qmux's took (see
//!   [`SendStream::poll_acked`](crate::transport::poll::SendStream::poll_acked)),
//!   never what a reset or a lost session discarded: a frame's bytes once an
//!   offset past them is acknowledged, and the frame with its last byte. A
//!   transport that cannot see acknowledgments counts the bytes the stream
//!   took instead. An in-process reader counts on read,
//!   unless it takes a [`Bill`] to count only the frames and bytes it delivers
//!   onward; its groups still count on read.
//! * `datagrams`: cumulative datagrams of datagram tracks. A datagram belongs to
//!   no group, so it bumps `bytes` but not `groups` or `frames`. A session counts
//!   an egress datagram once the transport accepts it.
//! * `inflated`: cumulative bytes inflated from compressed groups for plain
//!   readers (in-process consumers, and egress that cannot carry compression).
//!   Every plain reader of a group shares one inflated copy, so each byte counts
//!   once, on the side of the reader whose read inflated it. Kept separate from
//!   `bytes`, which counts payload as stored or sent.
//! * `drift` / `timestamp_regressions` / `stalls` (ingress only): how a live timed
//!   track's publisher keeps time, sampled as the node receives its frames, so it
//!   needs nothing from the publisher. `drift` is a byte-weighted [`Histogram`] of how
//!   late each complete frame arrived against the track's best pace over the last
//!   [`DRIFT_WINDOW`]; `timestamp_regressions` counts frames below the newest
//!   timestamp of the group before theirs; `stalls` counts gaps longer than [`STALL`]
//!   between complete frames of one publisher's broadcast, on any of its tracks. History
//!   (a fill's groups, or a group older than one whose frames already arrived) and untimed
//!   tracks are left out.
//! * `requests` ([`Presence`]): cumulative request/response admissions under the
//!   label and tier at admission. [`Handle::request`] meters their traffic
//!   without starting or ending a connected session.
//! * `sent_bytes` / `received_bytes` ([`Presence`]): cumulative payload bytes
//!   this node sent to, or received from, the sessions and requests under a
//!   label. Each session counts its own bytes, so a write touches no shared
//!   row; a readout sums them. Sent bytes count as egress `bytes` do: once acknowledged.
//! * `transmitted_bytes` ([`Presence`]): cumulative payload bytes sent, each counted once it
//!   first went out on the wire rather than once acknowledged
//!   ([`SendStream::unsent`](crate::transport::poll::SendStream::unsent)). Payload on a stream reset
//!   before its acknowledgment still counts, payload still queued in the transport does not, and
//!   a retransmit counts nothing, so over a window the `wire_tx` delta minus its delta is
//!   transport overhead alone: framing, acknowledgments, control, and retransmits. Take deltas,
//!   since a presence track rebases `wire_*` to its hold but not this. It is `None` on a readout
//!   that sums a node too old to report it, since overhead from part of the sessions behind
//!   `wire_tx` would read as overhead; take overhead only from a readout where it is `Some`.
//!   Datagrams count in both as the transport takes them, and payload on a connection without
//!   byte counters or an HTTP request counts only in `sent_bytes`.
//! * `sessions_started` / `sessions_ended` ([`Presence`]): cumulative count of
//!   sessions connected/disconnected under a label on this tier.
//!   Driven by [`Handle::session`] (the [`Session`] context); a
//!   [`Session::retag`] ends the session on the old label and starts it on
//!   the new one.
//! * `wire_tx` / `wire_rx` ([`Presence`]): cumulative transport bytes, including
//!   overhead and retransmissions. The transport updates its
//!   [`crate::transport::Wire`] counters as it sends and receives, and
//!   [`Registry::report`] and [`Registry::snapshot`] read each registered [`Wire`]
//!   without polling the session. A retag flushes its old tier and label; dropping the guard flushes
//!   its final nonnegative delta. Unsupported transports contribute zero.
//! * `credit_stalls` / `credit_stalled_us` ([`Presence`]): cumulative episodes, and
//!   microseconds, that the label's connections spent with a write blocked on the
//!   peer's connection-level credit (`MAX_DATA`), read from the same
//!   [`crate::transport::Wire`] counters as `wire_tx`.
//! * `credit_held_readers_us` / `credit_held_evicted_us` ([`Presence`]): cumulative
//!   microseconds the label's connections had their whole receive window spent by the
//!   peer while eviction waited, on a reader behind or on an evicted reader yet to stop
//!   its stream, read from the same counters.
//! * `wire_lost` / `cwnd_blocked_us` / `pacing_blocked_us` ([`Presence`]): cumulative
//!   sent transport bytes declared lost, and microseconds the label's connections had
//!   data ready to send held back by a full congestion window or by the pacer, read
//!   from the same counters. Loss lands on the label and tier current when QUIC declares it,
//!   so after a retag it need not be part of that row's `wire_tx`; summed over a node and a
//!   window longer than a retag, lost bytes over `wire_tx` is the loss rate.
//! * `routes` ([`Presence`], [`Routes`]): what the label's sessions did on the route
//!   layer, over `moq-lite-07` or a `kixel-00-wip` link: route changes
//!   their peers caused and the broadcasts each rewrote into the origin, DEAD and DRAIN
//!   withdrawals sent and received, refusals by reason, and sessions closed for their
//!   route layer by kind.
//! * `announces_peak` / `subscriptions_peak` / `tracks_peak` ([`Presence`]): the most
//!   announcements, subscriptions, or listed tracks any one session under the label held
//!   at once, to compare against what bounds them. A peak never
//!   goes down; a rollup takes the largest rather than the sum.
//!
//! Beside the counters, [`Registry::report`] gives each side the moment it began
//! holding the broadcast announced ([`Announced`]): its held announce guards last
//! rose from none, so overlapping announcements keep one start.
//!
//! With [`Config::tracks`] on, each [`Session`] also keeps, for itself alone, the
//! tracks it serves its peer, stream and datagram alike, and each one's egress
//! ([`Session::tracks`], [`Session::track`]). These never enter a [`Registry`]//! records intervals for selected tiers through [`Registry::activity_windows`] even
//! records intervals for selected tiers through [`Registry::activity_windows`] even
//! when `moq-stats` owns the drain. All three are off by default, add no demand,
//! and publish no per-track rows in `moq-stats`.
//!
//! `Presence::subscribers` is a live gauge. Counters are cumulative. A counter going
//! backwards across reads means the underlying entry was garbage collected
//! (see [`Registry::report`]) and re-created. Downstream consumers should
//! treat decreases as a fresh segment, summing across resets when computing
//! lifetime totals.
//!
//! # Disabled stats
//!
//! [`Registry::disabled`] builds a no-op registry: all counter bumps are
//! silently dropped and nothing is ever tracked. [`Registry::default`] /
//! [`Handle::default`] return one, so call sites can hold a [`Handle`]
//! unconditionally instead of threading an `Option`.
//!
//! # Garbage collection
//!
//! [`Registry::report`] refills a caller-owned [`Report`] with the current
//! per-broadcast detail and prunes
//! entries no longer referenced by any guard, so a publisher draining the
//! registry on an interval forgets paths that ended. Call
//! [`Registry::report`] periodically if you enable a registry without
//! attaching a publisher, or use [`Registry::aggregate`] for node totals alone. [`Registry::snapshot`] never prunes.
//!
//! What peers name never grows it without bound either way: once
//! [`Config::max_entries_per_prefix`] paths are counted apart directly beneath a prefix, a
//! new one is counted on the prefix's own entry instead. Totals stay exact, as does
//! everything at and beneath a [`Registry::level`] held since before the path was counted.
//!
//! # Snapshot atomicity
//!
//! Each counter readout loads `*_ended` atomics (with `Acquire`)
//! before their `*_started` counterparts (with `Relaxed`). The matching
//! end bumps in the RAII guards' `Drop` impls use `Release`. With this
//! pairing the readout always satisfies `started >= ended` even on
//! weakly-ordered architectures (ARM, POWER): the `Acquire` load of
//! ended synchronizes-with the `Release` bump that produced the
//! observed value, making every write that happened-before that end
//! (including the matching start bump on whichever thread opened the
//! guard) visible to the reading thread. Started / payload counters can
//! then stay `Relaxed` because the visibility comes for free through
//! the ended pairing. The cost is a slight upward bias on the started
//! counts when a bump lands between the two loads, which never produces
//! a logically impossible (`ended > started`) readout for downstream.
//!
//! # Cycles
//!
//! A [`Registry`] omits paths matching [`Config::exclude`] from reports and
//! snapshots. [`Config::track_excluded_egress`] counts delivered frame payload
//! separately, visible only through the returned handle. The `moq-stats`
//! publisher excludes its own top-level subtree this way, breaking the feedback
//! loop where serving a stats broadcast would itself generate more stats
//! traffic. [`Config::exclude_nested`] does the same wherever the name occurs in a
//! path, as each level's own stats are published beneath it.

use std::{
	collections::{BTreeMap, HashMap, HashSet},
	fmt,
	sync::{
		Arc, Mutex, MutexGuard, PoisonError, Weak,
		atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence},
	},
};

use kio::Lock;
use serde::{Deserialize, Serialize};

use crate::{
	Path, Prefix, Prefixes, Timestamp,
	clock::Instant,
	util::{SendCell, shrink},
};

mod lag;
mod outcomes;
mod routes;
mod rows;
mod timeliness;
mod windows;
pub(crate) use lag::{Frontier, Produced};
pub use outcomes::{Endpoint, Failure, Failures, Outcome, Outcomes, RefusalKind, Refusals};
use outcomes::{FailureCounters, RefusalCounters};
use routes::RouteCounters;
pub use routes::{RouteClose, RouteCloses, RouteRefusal, RouteRefusals, Routes, Withdrawal, Withdrawals};
use timeliness::{Arrivals, HistogramCounters};
pub use timeliness::{DRIFT_WINDOW, Histogram, STALL};
pub(crate) use timeliness::{Ingest, Timing};
pub use windows::{ActivitySnapshot, ActivityWindow, ActivityWindows};

/// Cumulative atomic counters for a single `(tier, role)` on a broadcast.
///
/// Started counters bump when a model handle records activity; their `_ended`
/// counterparts bump from the [`Scope`] / [`Subscription`] / [`Announce`] RAII
/// guards on drop. `broadcasts_started` / `broadcasts_ended` are the
/// per-(broadcast, context) egress subscription sentinel (the first active
/// subscription a context opens for the broadcast bumps `broadcasts_started`,
/// the last to close bumps `broadcasts_ended`), so summed across contexts
/// `broadcasts_started - broadcasts_ended` is the count of distinct sessions
/// currently subscribed.
// Kept crate-private: the load/store orderings are load-bearing (see the
// module-level "Snapshot atomicity" note), so external code only ever sees
// the derived [`Traffic`] readout.
#[derive(Default, Debug)]
pub(crate) struct Counters {
	announces_started: AtomicU64,
	announces_ended: AtomicU64,
	// Cumulative broadcast-name length summed over each announce and unannounce
	// of this broadcast. Counts the name, not the encoded message size, so it
	// doesn't penalize the broadcast for hop/framing overhead. Kept separate
	// from `bytes`, which is media payload.
	announced_bytes: AtomicU64,
	subscriptions_started: AtomicU64,
	subscriptions_ended: AtomicU64,
	// Cumulative group fetches requested by a calling context. Counted
	// once per coalesced fetch, at request time rather than on resolution; does
	// not touch `subscriptions_started` or the viewer refcount.
	fetches: AtomicU64,
	broadcasts_started: AtomicU64,
	broadcasts_ended: AtomicU64,
	bytes: AtomicU64,
	frames: AtomicU64,
	groups: AtomicU64,
	// Datagrams of datagram tracks, disjoint from `groups`.
	datagrams: AtomicU64,
	// Bytes inflated from compressed groups for plain readers, once per group.
	inflated: AtomicU64,
	// Content the drift budget gave up on before delivery. Disjoint from the
	// top-level payload counters, which count only what was handed over.
	stale: ContentCounters,
	// Ingress only: live frames' bytes by how late they arrived against their track's clock.
	drift: HistogramCounters,
	lag: HistogramCounters,
	dropped: ContentCounters,
	timestamp_regressions: AtomicU64,
	stalls: AtomicU64,
	// The announce guards held now and when the count last rose from zero, under one
	// lock so a guard opening as the last one closes never splits them. Guards bump
	// `announces_started`/`announces_ended` while holding it, so a readout under it
	// sees counts and start agree. Only announce events and readouts take it, never
	// the payload path.
	held: Mutex<Held>,
}

/// The announce guards one side holds, and since when it has held any.
#[derive(Default, Debug)]
struct Held {
	count: u64,
	since: Option<kio::clock::Wall>,
	/// Active ingress publisher identities and their announce refcounts. The map is
	/// bounded by the number of live announces. The stats readout applies the
	/// per-path identity cap, so an identity that arrives after the cap still
	/// retains an accurate refcount while it is live.
	publishers: BTreeMap<String, u64>,
}

/// The most distinct active publisher identities reported for one path and tier.
const MAX_PUBLISHERS_PER_PATH: usize = 64;

impl Held {
	fn open_publisher(&mut self, publisher: Option<&str>) {
		let Some(publisher) = publisher else { return };
		if let Some(count) = self.publishers.get_mut(publisher) {
			*count += 1;
		} else {
			self.publishers.insert(publisher.to_owned(), 1);
		}
	}

	fn close_publisher(&mut self, publisher: Option<&str>) {
		let Some(publisher) = publisher else { return };
		let Some(count) = self.publishers.get_mut(publisher) else {
			return;
		};
		*count -= 1;
		if *count == 0 {
			self.publishers.remove(publisher);
		}
	}

	fn transfer_publisher(&mut self, old: Option<&str>, new: Option<&str>) {
		if old == new {
			return;
		}
		self.close_publisher(old);
		self.open_publisher(new);
	}

	fn publisher_ids(&self) -> Vec<String> {
		self.publishers.keys().take(MAX_PUBLISHERS_PER_PATH).cloned().collect()
	}
}

/// Atomic backing for one [`Content`] readout.
#[derive(Default, Debug)]
struct ContentCounters {
	bytes: AtomicU64,
	frames: AtomicU64,
	groups: AtomicU64,
}

impl ContentCounters {
	fn snapshot(&self) -> Content {
		Content {
			bytes: self.bytes.load(Ordering::Relaxed),
			frames: self.frames.load(Ordering::Relaxed),
			groups: self.groups.load(Ordering::Relaxed),
		}
	}

	fn add(&self, content: Content) {
		self.bytes.fetch_add(content.bytes, Ordering::Relaxed);
		self.frames.fetch_add(content.frames, Ordering::Relaxed);
		self.groups.fetch_add(content.groups, Ordering::Relaxed);
	}
}

impl Counters {
	/// Read all atomics into a [`Traffic`]. Ended counters are read with
	/// `Acquire` ordering before their started counterparts so the readout
	/// always satisfies `started >= ended`; see the module-level "Snapshot
	/// atomicity" note. Started / payload counters stay `Relaxed`: the
	/// Acquire on ended synchronizes-with the matching Release on the
	/// end bump, which transitively makes all earlier writes (including
	/// the prior start bump) visible to this thread.
	fn snapshot(&self) -> Traffic {
		let announces_ended = self.announces_ended.load(Ordering::Acquire);
		let subscriptions_ended = self.subscriptions_ended.load(Ordering::Acquire);
		let broadcasts_ended = self.broadcasts_ended.load(Ordering::Acquire);
		let announces_started = self.announces_started.load(Ordering::Relaxed);
		let announced_bytes = self.announced_bytes.load(Ordering::Relaxed);
		let subscriptions_started = self.subscriptions_started.load(Ordering::Relaxed);
		let fetches = self.fetches.load(Ordering::Relaxed);
		let broadcasts_started = self.broadcasts_started.load(Ordering::Relaxed);
		let bytes = self.bytes.load(Ordering::Relaxed);
		let frames = self.frames.load(Ordering::Relaxed);
		let groups = self.groups.load(Ordering::Relaxed);
		let datagrams = self.datagrams.load(Ordering::Relaxed);
		let inflated = self.inflated.load(Ordering::Relaxed);
		let stale = self.stale.snapshot();
		let drift = self.drift.snapshot();
		let timestamp_regressions = self.timestamp_regressions.load(Ordering::Relaxed);
		let stalls = self.stalls.load(Ordering::Relaxed);
		Traffic {
			announces_started,
			announces_ended,
			announced_bytes,
			broadcasts_started,
			broadcasts_ended,
			subscriptions_started,
			subscriptions_ended,
			fetches,
			bytes,
			frames,
			groups,
			datagrams,
			inflated,
			stale,
			drift,
			lag: self.lag.snapshot(),
			dropped: self.dropped.snapshot(),
			timestamp_regressions,
			stalls,
		}
	}

	/// The counters and, while this side holds an announcement, when it began to, read
	/// under the lock announce guards bump their counts in, so a start is reported
	/// exactly when `announces_started > announces_ended`.
	fn readout(&self) -> (Traffic, Option<kio::clock::Wall>, Vec<String>) {
		let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
		(self.snapshot(), held.since, held.publisher_ids())
	}
}

/// Payload-volume counters for content with the same delivery outcome.
///
/// This is the nested shape used by [`Traffic::stale`] and [`Traffic::dropped`]. The successfully
/// delivered equivalents remain as top-level [`Traffic`] fields for wire
/// compatibility with existing stats consumers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Content {
	/// Cumulative payload bytes.
	pub bytes: u64,
	/// Cumulative frames.
	pub frames: u64,
	/// Cumulative groups.
	pub groups: u64,
}

impl Content {
	fn is_empty(&self) -> bool {
		*self == Self::default()
	}

	/// Fold another readout into this one, counter by counter.
	pub(crate) fn add(&mut self, other: Self) {
		self.bytes = self.bytes.saturating_add(other.bytes);
		self.frames = self.frames.saturating_add(other.frames);
		self.groups = self.groups.saturating_add(other.groups);
	}
}

/// Per-(tier, label) session gauge. One of these is shared (via `Arc`) by every
/// [`Session`] guard for the same label on the same tier: `sessions_started`
/// bumps on connect, `sessions_ended` on disconnect.
#[derive(Default, Debug)]
struct SessionCounters {
	sessions_refused: RefusalCounters,
	sessions_failed: FailureCounters,
	requests: AtomicU64,
	// Requests have no activity window. Count them directly without contending
	// with the live session walk or waiting for a long HTTP response to end.
	request_payload: PayloadCounters,
	sessions_started: AtomicU64,
	sessions_ended: AtomicU64,
	announces_peak: AtomicU64,
	subscriptions_peak: AtomicU64,
	tracks_peak: AtomicU64,
	routes: RouteCounters,
	/// Payload bytes of the sessions recording here. One lock covers the folded totals
	/// and the live sessions, so a readout never goes down when a session leaves.
	bytes: Mutex<SessionBytes>,
	/// Totals of the [`Presence::wire_mut`] fields, in its order.
	wire: [AtomicU64; Presence::WIRE_FIELDS],
	/// Per class: bytes sent and received, then messages sent and received.
	control: [[AtomicU64; 4]; Message::ALL.len()],
}

impl SessionCounters {
	fn peak(&self, cap: Cap) -> &AtomicU64 {
		match cap {
			Cap::Announces => &self.announces_peak,
			Cap::Subscriptions => &self.subscriptions_peak,
			Cap::Tracks => &self.tracks_peak,
		}
	}

	/// Read the gauge, its connected sessions' [`Activity`] at `now`, and whether all its payload
	/// meters have ended. Ended is loaded with `Acquire` before started with `Relaxed`, the same
	/// pairing as [`Counters::snapshot`], so the readout never shows `ended > started`.
	fn snapshot(&self, now: Instant) -> (Presence, Activity, bool) {
		let sessions_failed = self.sessions_failed.snapshot();
		let sessions_ended = self.sessions_ended.load(Ordering::Acquire);
		let (payload, activity, subscribers, empty) = {
			let mut bytes = self.bytes();
			let (payload, activity, subscribers) = bytes.read(now);
			(payload, activity, subscribers, bytes.live.is_empty())
		};
		// Each session starts before joining the row. Include every start the walk saw.
		let sessions_started = self.sessions_started.load(Ordering::Relaxed);
		let payload = payload.add(self.request_payload.load());
		let routes = self.routes.snapshot();
		let mut presence = Presence {
			sessions_refused: self.sessions_refused.snapshot(),
			sessions_failed,
			requests: self.requests.load(Ordering::Relaxed),
			sessions_started,
			sessions_ended,
			subscribers: Some(subscribers),
			sent_bytes: payload.sent,
			received_bytes: payload.received,
			transmitted_bytes: Some(payload.transmitted),
			announces_peak: self.announces_peak.load(Ordering::Relaxed),
			subscriptions_peak: self.subscriptions_peak.load(Ordering::Relaxed),
			tracks_peak: self.tracks_peak.load(Ordering::Relaxed),
			routes,
			..Presence::default()
		};
		for (field, total) in presence.wire_mut().into_iter().zip(&self.wire) {
			*field = total.load(Ordering::Relaxed);
		}
		(presence, activity, empty)
	}

	fn control(&self, totals: &mut [Totals; Message::ALL.len()]) {
		for (total, [tx, rx, tx_messages, rx_messages]) in totals.iter_mut().zip(&self.control) {
			total.tx += tx.load(Ordering::Relaxed);
			total.rx += rx.load(Ordering::Relaxed);
			total.tx_messages += tx_messages.load(Ordering::Relaxed);
			total.rx_messages += rx_messages.load(Ordering::Relaxed);
		}
	}

	fn bytes(&self) -> MutexGuard<'_, SessionBytes> {
		self.bytes.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// The payload bytes of one `(tier, label)` row.
#[derive(Default, Debug)]
struct SessionBytes {
	/// Bytes recorded here by sessions that have since ended or retagged away.
	folded: Payload,
	/// The sessions recording here, keyed by identity so a retag leaves in constant time,
	/// each with its counters as of when it arrived.
	live: HashMap<usize, Arrival>,
}

/// A session's payload counters, or a sum of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Payload {
	/// Acknowledged payload sent, [`Presence::sent_bytes`].
	sent: u64,
	/// Payload received, [`Presence::received_bytes`].
	received: u64,
	/// Payload sent at least once, [`Presence::transmitted_bytes`].
	transmitted: u64,
}

impl Payload {
	fn add(self, other: Self) -> Self {
		Self {
			sent: self.sent + other.sent,
			received: self.received + other.received,
			transmitted: self.transmitted + other.transmitted,
		}
	}

	/// What was counted since `before`, which the counters never go below.
	fn since(self, before: Self) -> Self {
		Self {
			sent: self.sent - before.sent,
			received: self.received - before.received,
			transmitted: self.transmitted - before.transmitted,
		}
	}
}

/// A session recording on a row, and its byte counters when it arrived there.
#[derive(Debug)]
struct Arrival {
	traffic: Weak<PayloadCounters>,
	start: Payload,
	sample: Sample,
}

/// What readouts have seen of one session's payload, carried across a retag so a change of
/// row neither forgets recent activity nor misses a move made before it.
#[derive(Clone, Copy, Debug)]
struct Sample {
	/// The counters as of the last readout, to notice payload moving between readouts.
	seen: Payload,
	/// The first readout that saw the counters move since the one before it.
	moved: Option<Instant>,
}

impl SessionBytes {
	fn join(&mut self, traffic: &Arc<PayloadCounters>, start: Payload, sample: Sample) {
		self.live.insert(
			Arc::as_ptr(traffic) as usize,
			Arrival {
				traffic: Arc::downgrade(traffic),
				start,
				sample,
			},
		);
	}

	/// Stop counting `traffic` here, keeping what it recorded so far, and return the
	/// counters at that cut, where a concurrent write lands on one side of the single
	/// load, with the session's sample for its next row.
	fn leave(&mut self, traffic: &Arc<PayloadCounters>) -> (Payload, Sample) {
		let cut = traffic.load();
		let arrival = self
			.live
			.remove(&(Arc::as_ptr(traffic) as usize))
			.expect("a session is live on its current row");
		shrink(&mut self.live);
		self.folded = self.folded.add(cut.since(arrival.start));
		(cut, arrival.sample)
	}

	/// The row's payload totals and its connected sessions' [`Activity`] at `now`.
	///
	/// Every readout samples each session, so how precisely a move is dated depends on
	/// how often the registry is read, by anyone.
	fn read(&mut self, now: Instant) -> (Payload, Activity, u64) {
		let Self { folded, live } = self;
		let mut live_total = Payload::default();
		let mut activity = Activity::default();
		let mut subscribers = 0;
		for arrival in live.values_mut() {
			// The last meter removes this entry under this lock before dropping its counters.
			let traffic = arrival.traffic.upgrade().expect("registered payload");
			let current = traffic.load();
			let sample = &mut arrival.sample;
			// Activity follows delivered payload, not first transmissions.
			if (current.sent, current.received) != (sample.seen.sent, sample.seen.received) {
				sample.moved = Some(now);
			}
			sample.seen = current;
			if traffic.connected.load(Ordering::Relaxed) {
				subscribers += u64::from(traffic.subscriptions.load(Ordering::Relaxed) > 0);
				match sample.moved {
					Some(moved) if now.saturating_duration_since(moved) < Activity::WINDOW => activity.active += 1,
					_ => activity.idle += 1,
				}
			}
			live_total = live_total.add(current.since(arrival.start));
		}
		(folded.add(live_total), activity, subscribers)
	}
}

/// A cumulative traffic counter readout for one slice (a broadcast on a
/// `(tier, role)`, or any sum of such slices).
///
/// Every counter is cumulative, so a rate is `delta / delta_t` and a live
/// count is `started - ended`. This is also the wire shape of one entry on a
/// published stats track (the `moq-stats` crate serializes maps of these).
/// Unknown fields from a newer publisher are ignored and missing fields from
/// an older one default to zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Traffic {
	/// Cumulative broadcast announce events on this slice.
	pub announces_started: u64,
	/// Cumulative broadcast unannounce events on this slice.
	pub announces_ended: u64,
	/// Cumulative announce-control bytes: the broadcast name length summed
	/// over each announce and unannounce. Distinct from `bytes` (payload).
	pub announced_bytes: u64,
	/// Per-(broadcast, session) subscription sentinel opens: the first active
	/// subscription a session holds on a broadcast.
	pub broadcasts_started: u64,
	/// Sentinel closes: the session's last subscription to the broadcast ended.
	pub broadcasts_ended: u64,
	/// Cumulative track-level subscriptions opened.
	pub subscriptions_started: u64,
	/// Cumulative track-level subscriptions closed.
	pub subscriptions_ended: u64,
	/// Cumulative group fetches requested. Counted once per coalesced fetch
	/// when the fetch is issued, so one that resolves to `NotFound` still counts.
	/// Separate from `subscriptions_started` and the viewer refcount. Fetched payload still
	/// flows into `bytes`/`frames`/`groups`.
	pub fetches: u64,
	/// Cumulative payload bytes.
	pub bytes: u64,
	/// Cumulative frames delivered.
	pub frames: u64,
	/// Cumulative groups delivered.
	pub groups: u64,
	/// Cumulative datagrams of datagram tracks delivered. Disjoint from `groups` and
	/// `frames`; their payload counts in `bytes`.
	pub datagrams: u64,
	/// Cumulative bytes inflated from compressed groups for plain readers. Every plain
	/// reader shares one inflated copy per group, so each byte counts once. `bytes` still counts
	/// payload as stored or sent.
	pub inflated: u64,
	/// Content skipped because it fell behind a live join's
	/// [`Start::Live`](crate::track::Start::Live) `max`. Disjoint from the top-level payload
	/// counters: skipped content is never handed over. A steady rate here means
	/// subscribers are consistently behind the live edge.
	pub stale: Content,
	/// Egress on transports that observe peer acknowledgments. Each report or snapshot weighs the
	/// timed bytes produced for each viewer by the lag of its last acknowledged frame.
	#[serde(skip_serializing_if = "Histogram::is_empty")]
	pub lag: Histogram,
	/// Written payload still unacknowledged at stream end. A partial frame
	/// counts once, with only its undelivered bytes. Datagrams never contribute.
	#[serde(skip_serializing_if = "Content::is_empty")]
	pub dropped: Content,
	/// Ingress only: the bytes of each complete frame of a live timed track, by how late
	/// it arrived against the track's best pace over the last [`DRIFT_WINDOW`] (its
	/// arrival minus its timestamp, less the lowest such offset in the window). A
	/// publisher sending each frame as it is due stays in the lowest bucket; a large frame
	/// on a constant-rate link reads late by the time it takes to arrive.
	#[serde(skip_serializing_if = "Histogram::is_empty")]
	pub drift: Histogram,
	/// Ingress only: frames of a live timed track whose timestamp falls below the newest
	/// of the group before theirs, a timeline gone backwards. Within a group, the model
	/// already refuses a frame below its predecessor.
	#[serde(skip_serializing_if = "is_zero")]
	pub timestamp_regressions: u64,
	/// Ingress only: gaps longer than [`STALL`] between two complete frames of one
	/// publisher's broadcast, on any of its live timed tracks: a publisher that stopped
	/// sending. A gap spanning any of its tracks' upstream feeds stopping, as when a viewer
	/// pauses a track or a relay's viewers leave, is none. Only a frame of a track sending
	/// at least twice a second ends a gap, so a broadcast of sparse tracks alone, such as
	/// captions or telemetry, counts none.
	#[serde(skip_serializing_if = "is_zero")]
	pub stalls: u64,
}

impl Traffic {
	/// Fold another readout into this one, counter by counter.
	pub fn add(&mut self, other: Traffic) {
		self.announces_started = self.announces_started.saturating_add(other.announces_started);
		self.announces_ended = self.announces_ended.saturating_add(other.announces_ended);
		self.announced_bytes = self.announced_bytes.saturating_add(other.announced_bytes);
		self.broadcasts_started = self.broadcasts_started.saturating_add(other.broadcasts_started);
		self.broadcasts_ended = self.broadcasts_ended.saturating_add(other.broadcasts_ended);
		self.subscriptions_started = self.subscriptions_started.saturating_add(other.subscriptions_started);
		self.subscriptions_ended = self.subscriptions_ended.saturating_add(other.subscriptions_ended);
		self.fetches = self.fetches.saturating_add(other.fetches);
		self.bytes = self.bytes.saturating_add(other.bytes);
		self.frames = self.frames.saturating_add(other.frames);
		self.groups = self.groups.saturating_add(other.groups);
		self.datagrams = self.datagrams.saturating_add(other.datagrams);
		self.inflated = self.inflated.saturating_add(other.inflated);
		self.stale.add(other.stale);
		self.lag.add(&other.lag);
		self.dropped.add(other.dropped);
		self.drift.add(&other.drift);
		self.timestamp_regressions = self.timestamp_regressions.saturating_add(other.timestamp_regressions);
		self.stalls = self.stalls.saturating_add(other.stalls);
	}

	/// Distinct sessions currently subscribed (viewers on the egress side).
	pub fn active_broadcasts(&self) -> u64 {
		self.broadcasts_started.saturating_sub(self.broadcasts_ended)
	}

	/// Track subscriptions currently open.
	pub fn active_subscriptions(&self) -> u64 {
		self.subscriptions_started.saturating_sub(self.subscriptions_ended)
	}

	/// True once every started counter equals its ended counterpart: no guard is
	/// held, so no more traffic can flow until a new start.
	pub fn is_idle(&self) -> bool {
		self.announces_started == self.announces_ended
			&& self.subscriptions_started == self.subscriptions_ended
			&& self.broadcasts_started == self.broadcasts_ended
	}
}

/// Whether a counter is zero, which serializing skips.
fn is_zero(value: &u64) -> bool {
	*value == 0
}

/// Request admissions and connected-session presence for a label on a tier, or their sum.
/// The session counters are cumulative connects and disconnects, so
/// `sessions_started - sessions_ended` is the current live session count. The peaks
/// show how close one session came to the bounds on what it holds.
///
/// Like [`Traffic`], this is also the wire shape of one entry on a published
/// sessions, presence, or totals track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Presence {
	/// Cumulative sessions refused before admission, by reason.
	pub sessions_refused: Refusals,
	/// Cumulative admitted sessions ending abnormally, by kind.
	pub sessions_failed: Failures,
	/// Cumulative request/response exchanges admitted.
	pub requests: u64,
	/// Cumulative sessions connected.
	pub sessions_started: u64,
	/// Cumulative sessions disconnected.
	pub sessions_ended: u64,
	/// Connected sessions holding at least one accepted egress subscription.
	/// Absent when a contributing node predates the gauge.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub subscribers: Option<u64>,
	/// Cumulative payload bytes sent by sessions under this label, each once the peer
	/// acknowledged it.
	pub sent_bytes: u64,
	/// Cumulative payload bytes received by sessions under this label.
	pub received_bytes: u64,
	/// Cumulative payload bytes sent by sessions under this label, each once it first went out,
	/// whether or not it then arrived, on sessions a wire counter reports. `None` when a readout
	/// it sums lacks it, as from an older node; while `Some`, the `wire_tx` delta minus its delta
	/// over a window is transport overhead.
	// Absent from an older publisher's frame, which a field default keeps apart from zero.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub transmitted_bytes: Option<u64>,
	/// The most broadcasts (moq-transport: namespaces) any one session has held announced
	/// to us at once, with those we announce above the prefixes it asks for, as
	/// `session::Limits::announces` counts them.
	pub announces_peak: u64,
	/// The most subscriptions any one session has held on our broadcasts at once.
	pub subscriptions_peak: u64,
	/// The most tracks listed concurrently across all broadcasts from any one peer session.
	pub tracks_peak: u64,
	/// Cumulative transport bytes sent, including transport framing and retransmits.
	pub wire_tx: u64,
	/// Cumulative transport bytes received, including transport framing.
	pub wire_rx: u64,
	/// Cumulative sent transport bytes declared lost, counted where the loss is declared, so a
	/// retagged session's loss may land on a row whose `wire_tx` never held those bytes.
	// Zero on every transport but QUIC, so a zero stays off the wire like the credit counters.
	#[serde(skip_serializing_if = "is_zero")]
	pub wire_lost: u64,
	/// Cumulative times a connection's write blocked with all the peer's connection-level
	/// credit (`MAX_DATA`) spent.
	// The credit counters stay zero on most labels, so a zero stays off the wire; readers default it.
	#[serde(skip_serializing_if = "is_zero")]
	pub credit_stalls: u64,
	/// Cumulative microseconds connections spent blocked on the peer's connection-level credit.
	#[serde(skip_serializing_if = "is_zero")]
	pub credit_stalled_us: u64,
	/// Cumulative microseconds the peer had a connection's whole receive window spent while a
	/// reader had data it had not looked at yet: readers behind holding the window.
	#[serde(skip_serializing_if = "is_zero")]
	pub credit_held_readers_us: u64,
	/// Cumulative microseconds the peer had a connection's whole receive window spent while an
	/// evicted reader had not stopped its stream.
	#[serde(skip_serializing_if = "is_zero")]
	pub credit_held_evicted_us: u64,
	/// Cumulative microseconds connections had data ready to send held back by a full
	/// congestion window.
	#[serde(skip_serializing_if = "is_zero")]
	pub cwnd_blocked_us: u64,
	/// Cumulative microseconds connections had data ready to send held back by the pacer.
	#[serde(skip_serializing_if = "is_zero")]
	pub pacing_blocked_us: u64,
	/// What the label's sessions did on the route layer, over `moq-lite-07` or a `kixel-00-wip` link.
	// Most labels never route, so an all-zero readout stays off the wire; readers default it.
	#[serde(skip_serializing_if = "Routes::is_zero")]
	pub routes: Routes,
}

impl Default for Presence {
	/// A readout of nothing, which counts every field, `transmitted_bytes` included, at zero.
	fn default() -> Self {
		Self {
			sessions_refused: Default::default(),
			sessions_failed: Default::default(),
			requests: 0,
			sessions_started: 0,
			sessions_ended: 0,
			subscribers: Some(0),
			sent_bytes: 0,
			received_bytes: 0,
			transmitted_bytes: Some(0),
			announces_peak: 0,
			subscriptions_peak: 0,
			tracks_peak: 0,
			wire_tx: 0,
			wire_rx: 0,
			wire_lost: 0,
			credit_stalls: 0,
			credit_stalled_us: 0,
			credit_held_readers_us: 0,
			credit_held_evicted_us: 0,
			cwnd_blocked_us: 0,
			pacing_blocked_us: 0,
			routes: Default::default(),
		}
	}
}

impl Presence {
	/// How many fields [`Self::wire_mut`] returns.
	pub(crate) const WIRE_FIELDS: usize = 9;

	/// Count the transport counters (`wire_*`, `credit_*`, `*_blocked_us`) from `start`'s
	/// readings instead of from zero, leaving every other field as it is.
	pub fn rebase_wire(&mut self, mut start: Presence) {
		for (value, start) in self.wire_mut().into_iter().zip(start.wire_mut()) {
			*value = value.saturating_sub(*start);
		}
	}

	/// The fields summed from transports' [`crate::transport::Wire`] counters, in a fixed order.
	pub(crate) fn wire_mut(&mut self) -> [&mut u64; Self::WIRE_FIELDS] {
		[
			&mut self.wire_tx,
			&mut self.wire_rx,
			&mut self.wire_lost,
			&mut self.credit_stalls,
			&mut self.credit_stalled_us,
			&mut self.credit_held_readers_us,
			&mut self.credit_held_evicted_us,
			&mut self.cwnd_blocked_us,
			&mut self.pacing_blocked_us,
		]
	}

	/// Fold another readout into this one. The peaks are per session, so they take the larger,
	/// and optional readings are unknown once either side lacks them.
	pub fn add(&mut self, other: Presence) {
		self.sessions_refused.add(other.sessions_refused);
		self.sessions_failed.add(other.sessions_failed);
		self.requests = self.requests.saturating_add(other.requests);
		self.wire_tx = self.wire_tx.saturating_add(other.wire_tx);
		self.wire_rx = self.wire_rx.saturating_add(other.wire_rx);
		self.wire_lost = self.wire_lost.saturating_add(other.wire_lost);
		self.cwnd_blocked_us = self.cwnd_blocked_us.saturating_add(other.cwnd_blocked_us);
		self.pacing_blocked_us = self.pacing_blocked_us.saturating_add(other.pacing_blocked_us);
		self.credit_stalls = self.credit_stalls.saturating_add(other.credit_stalls);
		self.credit_stalled_us = self.credit_stalled_us.saturating_add(other.credit_stalled_us);
		self.credit_held_readers_us = self.credit_held_readers_us.saturating_add(other.credit_held_readers_us);
		self.credit_held_evicted_us = self.credit_held_evicted_us.saturating_add(other.credit_held_evicted_us);
		self.sessions_started = self.sessions_started.saturating_add(other.sessions_started);
		self.sessions_ended = self.sessions_ended.saturating_add(other.sessions_ended);
		self.sent_bytes = self.sent_bytes.saturating_add(other.sent_bytes);
		self.received_bytes = self.received_bytes.saturating_add(other.received_bytes);
		self.subscribers = self
			.subscribers
			.zip(other.subscribers)
			.map(|(a, b)| a.saturating_add(b));
		self.transmitted_bytes = self
			.transmitted_bytes
			.zip(other.transmitted_bytes)
			.map(|(a, b)| a.saturating_add(b));
		self.announces_peak = self.announces_peak.max(other.announces_peak);
		self.subscriptions_peak = self.subscriptions_peak.max(other.subscriptions_peak);
		self.tracks_peak = self.tracks_peak.max(other.tracks_peak);
		self.routes.add(other.routes);
	}

	/// Sessions currently connected.
	pub fn active(&self) -> u64 {
		self.sessions_started.saturating_sub(self.sessions_ended)
	}
}

/// Connected sessions right now, split by whether media payload moved through them
/// within the last 10 seconds, in either direction.
///
/// A gauge, not a counter. A session that only holds announces, or subscriptions
/// with nothing flowing, is idle: it costs keepalives and control traffic, not
/// media forwarding. Moves are dated at registry readouts, so a move is seen no
/// earlier than the readout after it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Activity {
	/// Connected sessions with no payload moved within the window.
	pub idle: u64,
	/// Connected sessions with payload moved within the window.
	pub active: u64,
}

impl Activity {
	/// How recently payload must have moved for a session to count as active.
	const WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

	fn add(&mut self, other: Self) {
		self.idle += other.idle;
		self.active += other.active;
	}
}

/// Traffic-class label that selects which counter set a session's bumps record
/// in, so a single [`Registry`] can split customer-facing, cluster-peer, regional,
/// etc. traffic. Each tracked broadcast keeps a per-tier counter set on both its
/// publisher and subscriber sides.
///
/// Published stats frames key each tier's counters by its label, so
/// `Tier::new("region/sjc")` records under `"region/sjc"`. The label is an
/// arbitrary path chosen by business logic; an empty label is the default tier.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Tier(Path);

impl Tier {
	/// A tier with the given label. An empty label is the default tier.
	pub fn new(label: impl Into<Path>) -> Self {
		Self(label.into())
	}

	/// The tier label, empty for the default tier.
	pub fn label(&self) -> &Path {
		&self.0
	}

	/// The tier label as used in metrics: empty (`""`) for the default tier,
	/// otherwise the label (e.g. `"region/sjc"`), as stats frames key it.
	pub fn as_str(&self) -> &str {
		self.0.as_str()
	}
}

impl fmt::Display for Tier {
	/// The label, empty for the default unprefixed tier.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt::Display::fmt(&self.0, f)
	}
}

/// Publisher (egress) vs subscriber (ingress) side of a broadcast, used as a
/// label on a [`Snapshot`] traffic row. The internal bump paths track the
/// side statically, so this only surfaces on the aggregate read side.
///
/// This is the direction traffic flowed, not the session role a client advertises
/// in its SETUP: one session records on both sides.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Role {
	/// Egress: bytes this node published to a peer.
	Publisher,
	/// Ingress: bytes this node consumed from a peer.
	Subscriber,
}

impl Role {
	fn idx(self) -> usize {
		match self {
			Role::Publisher => 0,
			Role::Subscriber => 1,
		}
	}

	/// Lowercase label for this role (`"publisher"` / `"subscriber"`).
	pub fn as_str(self) -> &'static str {
		match self {
			Role::Publisher => "publisher",
			Role::Subscriber => "subscriber",
		}
	}
}

/// Cumulative bytes and messages sent and received, returned per [`Message`] class by
/// [`Snapshot::control`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Totals {
	/// Bytes successfully encoded for sending, counted even if the stream later fails.
	pub tx: u64,
	/// Bytes of complete messages decoded and consumed.
	pub rx: u64,
	/// Messages successfully encoded for sending, counted like [`Self::tx`].
	pub tx_messages: u64,
	/// Complete messages decoded and consumed, counted like [`Self::rx`].
	pub rx_messages: u64,
}

/// The bounded class of a successfully encoded or decoded control message.
///
/// Counters include prefixes inside a complete codec value, but exclude separately
/// coded selectors and raw payload writes. A framed IETF body counts after its
/// framing decodes, before request validation. Shared reply IDs use [`Self::Other`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
	/// Session setup and information.
	Session,
	/// Namespace advertisements and listings.
	Announce,
	/// Track metadata and listings.
	TrackInfo,
	/// Live subscriptions and their updates.
	Subscribe,
	/// Finite fetch requests.
	Fetch,
	/// Bandwidth probes.
	Probe,
	/// Authorization messages.
	Auth,
	/// Session or request migration.
	Goaway,
	/// Other protocol control messages, including shared request responses.
	Other,
}

impl Message {
	const ALL: [Self; 9] = [
		Self::Session,
		Self::Announce,
		Self::TrackInfo,
		Self::Subscribe,
		Self::Fetch,
		Self::Probe,
		Self::Auth,
		Self::Goaway,
		Self::Other,
	];

	/// The stable label used by control metrics.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Session => "session",
			Self::Announce => "announce",
			Self::TrackInfo => "track_info",
			Self::Subscribe => "subscribe",
			Self::Fetch => "fetch",
			Self::Probe => "probe",
			Self::Auth => "auth",
			Self::Goaway => "goaway",
			Self::Other => "other",
		}
	}
}

/// A point-in-time, host-level rollup of a registry's counters, returned
/// by [`Registry::snapshot`].
///
/// Every counter is summed across all broadcasts the registry is tracking and
/// split by tier and role, plus per-tier connected-session presence. Full registries
/// include tiers that recorded traffic or sessions. Aggregate registries always
/// include the default tier, even when idle. Intended for a scrape / `/metrics`-style
/// endpoint where per-broadcast cardinality is unwanted; use
/// [`Registry::report`] for the per-broadcast breakdown. A disabled registry
/// yields no rows.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Snapshot {
	/// Traffic totals per tier, indexed by [`Role`] within each tier; read via
	/// [`Self::traffic`].
	traffic: HashMap<Tier, [Traffic; 2]>,
	/// Session presence per tier; read via [`Self::sessions`].
	sessions: HashMap<Tier, Presence>,
	/// Connected-session activity per tier; read via [`Self::activity`].
	activity: HashMap<Tier, Activity>,
	control: HashMap<Tier, [Totals; Message::ALL.len()]>,
}

impl Snapshot {
	/// The `(tier, class, totals)` control-message rows with any traffic, sorted by tier and class.
	/// Includes prefixes inside complete codec values, but excludes separately coded type selectors,
	/// media payload, and transport framing, acknowledgements, and retransmissions.
	pub fn control(&self) -> Vec<(Tier, Message, Totals)> {
		let mut rows = Vec::new();
		for (tier, totals) in &self.control {
			for class in Message::ALL {
				let totals = totals[class as usize];
				if totals != Totals::default() {
					rows.push((tier.clone(), class, totals));
				}
			}
		}
		rows.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()).then(a.1.as_str().cmp(b.1.as_str())));
		rows
	}

	/// The `(tier, role, totals)` traffic rows, one publisher and one subscriber
	/// row per tier present. Sorted by tier label then role for stable output.
	pub fn traffic(&self) -> Vec<(Tier, Role, Traffic)> {
		let mut rows = Vec::with_capacity(self.traffic.len() * 2);
		for (tier, roles) in &self.traffic {
			rows.push((tier.clone(), Role::Publisher, roles[Role::Publisher.idx()]));
			rows.push((tier.clone(), Role::Subscriber, roles[Role::Subscriber.idx()]));
		}
		rows.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()).then(a.1.idx().cmp(&b.1.idx())));
		rows
	}

	/// The `(tier, sessions)` presence rows, one per tier present, sorted by tier
	/// label.
	pub fn sessions(&self) -> Vec<(Tier, Presence)> {
		let mut rows: Vec<_> = self.sessions.iter().map(|(tier, s)| (tier.clone(), *s)).collect();
		rows.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
		rows
	}

	/// The `(tier, activity)` rows of connected sessions, one per tier with a session row,
	/// sorted by tier label.
	pub fn activity(&self) -> Vec<(Tier, Activity)> {
		let mut rows: Vec<_> = self.activity.iter().map(|(tier, a)| (tier.clone(), *a)).collect();
		rows.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
		rows
	}
}

/// The detail [`Registry::report`] fills. Entries are unordered. Reuse one across drains
/// to keep its capacity.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct Report {
	/// Per-`(broadcast, tier)` traffic, both roles per entry.
	pub traffic: Vec<TrafficEntry>,
	/// Per-`(tier, root, label)` connected-session presence.
	pub sessions: Vec<SessionEntry>,
	/// The path of every [`Level`] held, once each.
	pub levels: Vec<Path>,
}

/// One `(broadcast, tier)` row of a [`Report`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TrafficEntry {
	/// The broadcast path the counters are keyed by.
	pub path: Path,
	/// The tier the counters recorded under.
	pub tier: Tier,
	/// Egress counters (this node publishing to peers).
	pub publisher: Traffic,
	/// Ingress counters (this node consuming from peers).
	pub subscriber: Traffic,
	/// Distinct active opaque publisher identities on the ingress side, sorted and capped.
	pub publishers: Vec<String>,
	/// When each side began holding the broadcast announced, while it does.
	pub announced: Announced,
	/// This is the entry's final readout: no guard holds it, so the registry
	/// pruned it, and a later entry at the same key starts from zero.
	pub closed: bool,
}

/// When each side of a [`TrafficEntry`] began holding its broadcast announced: the
/// moment the side's held announcements last rose from none. `None` while the side
/// holds none, so a broadcast unannounced and announced again starts over, while
/// one whose announcements overlap (a publisher reconnecting before its old session
/// closes) keeps its start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Announced {
	/// Egress: since when this node has announced the broadcast to a peer.
	pub publisher: Option<kio::clock::Wall>,
	/// Ingress: since when a peer has announced the broadcast to this node.
	pub subscriber: Option<kio::clock::Wall>,
}

/// One `(tier, root, label)` row of a [`Report`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SessionEntry {
	/// The tier the sessions recorded under.
	pub tier: Tier,
	/// The root the sessions are scoped to, empty for sessions without one.
	pub root: Path,
	/// The label the sessions record under, empty for sessions without one.
	pub label: Path,
	/// Cumulative request admissions and connect/disconnect gauge.
	pub presence: Presence,
	/// This is the label's final readout: its last session or request ended, so the
	/// registry pruned it, and a later context under the label starts from zero.
	pub closed: bool,
}

/// One track a [`Session`] serves its peer, as [`Session::tracks`] reads it. A stream
/// track and a datagram track of the same name share one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackEntry {
	/// The absolute path of the track's broadcast.
	pub path: Path,
	/// The track's name within the broadcast.
	pub name: Arc<str>,
	/// What the session sent its peer on the track.
	pub egress: TrackTraffic,
}

/// One track's traffic in one direction, counted as the [`Traffic`] payload counters are:
/// bytes and frames once the transport delivered them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackTraffic {
	/// Open subscriptions to the track: stream subscriptions, and datagram readers that add
	/// demand. Metadata-only subscriptions and fetches count none. Zero while the session
	/// holds the track only to fetch from it or to finish a delivery.
	///
	/// A lite-05/06 subscription carries a name's datagrams beside its stream track, adding
	/// demand for a local datagram track but not for a relayed one, so the same subscription
	/// counts two at the publishing origin and one at a relay.
	pub subscriptions: u64,
	/// Cumulative payload bytes, of groups and datagrams alike.
	pub bytes: u64,
	/// Cumulative frames of groups.
	pub frames: u64,
	/// Cumulative groups.
	pub groups: u64,
	/// Cumulative datagrams, disjoint from `groups`.
	pub datagrams: u64,
}

/// Delivered frame payload for one excluded subtree and tier. Clones share the total and stop together.
#[derive(Clone, Debug)]
pub struct ExcludedEgress(Arc<Mutex<EgressState>>);

// Serialize the cutoff with delivery, including meters already held by open streams.
#[derive(Debug)]
enum EgressState {
	Counting(u64),
	Stopped(u64),
}

impl ExcludedEgress {
	/// Cumulative outgoing frame payload bytes, unaffected by report drains.
	pub fn bytes(&self) -> u64 {
		match *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
			EgressState::Counting(bytes) | EgressState::Stopped(bytes) => bytes,
		}
	}

	/// Permanently freeze [`Self::bytes`] for this registration across all registries and streams.
	///
	/// The subtree stays excluded from reports. Other registrations keep counting.
	/// Calling this again has no effect.
	pub fn stop(&self) {
		let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		if let EgressState::Counting(bytes) = *state {
			*state = EgressState::Stopped(bytes);
		}
	}

	fn deliver(&self, n: u64) {
		if let EgressState::Counting(bytes) = &mut *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
			*bytes = bytes.wrapping_add(n);
		}
	}
}

/// Settings for a [`Registry`]. Construct with [`Config::new`] and chain the
/// `with_*` setters, then hand it to [`Registry::new`].
///
/// Every field here is about *collection*; the publishing knobs (origin,
/// interval, node, ...) live on the `moq-stats` producer config.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Maximum distinct non-default tiers over a full registry's lifetime. Defaults to
	/// 64 for billing classes and regions. Zero keeps only the default tier. Aggregate
	/// and disabled registries retain no tier history and ignore this limit.
	pub max_tiers: usize,
	/// Prefixes whose broadcasts are omitted from ordinary traffic counters.
	/// A publisher excludes its own stats subtree (`.stats`) this way, breaking
	/// the stats-of-stats feedback loop. Empty by default.
	pub exclude: Prefixes,
	/// Prefixes matched from every segment of a path on, not its first alone: with `.stats`,
	/// neither `.stats/node` nor `room/.stats/node` is tracked. A relay that publishes each
	/// level's stats beneath it excludes them all this way. Empty (the default) excludes nothing.
	pub exclude_nested: Prefixes,
	/// Most paths counted apart directly beneath any one prefix by a full registry, with 33
	/// times as many beneath any one [level](Registry::level) in all. Past either, a new path is
	/// counted on the entry of the prefix that is full, or of the level. Defaults to 256. Zero
	/// counts by level alone.
	pub max_entries_per_prefix: usize,
	/// Whether each [`Session`] keeps the tracks it serves its peer apart, for
	/// [`Session::tracks`] and [`Session::track`]. Off (the default), sessions keep no
	/// per-track traffic counters.
	pub tracks: bool,
	windows: Option<Arc<windows::Selection>>,
	excluded_egress: Vec<(Prefix, Tier, ExcludedEgress)>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			max_tiers: 64,
			exclude: Prefixes::default(),
			exclude_nested: Prefixes::default(),
			max_entries_per_prefix: 256,
			tracks: false,
			windows: None,
			excluded_egress: Vec::new(),
		}
	}
}

impl Config {
	/// A config with default settings: nothing excluded, no per-track egress.
	pub fn new() -> Self {
		Self::default()
	}

	/// Add a prefix to exclude from tracking, with its subtree. May be chained to
	/// exclude several.
	pub fn with_exclude(mut self, prefix: Prefix) -> Self {
		self.exclude.insert(prefix);
		self
	}

	/// Exclude an absolute prefix from reports on every tier and count delivered
	/// outgoing frame payload on `tier` alone. Each matching registration counts
	/// independently. Registries built from clones of this config share the total.
	/// Call [`ExcludedEgress::stop`] to end collection. Dropping the handle leaves it running.
	///
	/// Uses the same delivery point as ordinary frame bytes, including partial
	/// delivery before a reset. In-process readers count on read or via [`Bill`].
	/// Datagrams, framing and session-wide wire bytes are outside this count.
	#[must_use]
	pub fn track_excluded_egress(&mut self, prefix: Prefix, tier: Tier) -> ExcludedEgress {
		let total = ExcludedEgress(Arc::new(Mutex::new(EgressState::Counting(0))));
		self.excluded_egress.push((prefix, tier, total.clone()));
		total
	}

	/// Add a prefix to exclude wherever it occurs in a path. May be chained to
	/// exclude several. See [`Self::exclude_nested`].
	pub fn with_exclude_nested(mut self, prefix: Prefix) -> Self {
		self.exclude_nested.insert(prefix);
		self
	}

	/// Set how many paths are counted apart beneath one prefix. See
	/// [`Self::max_entries_per_prefix`].
	pub fn with_max_entries_per_prefix(mut self, max: usize) -> Self {
		self.max_entries_per_prefix = max;
		self
	}

	/// Keep each session's egress tracks apart. See [`Self::tracks`].
	pub fn with_tracks(mut self, tracks: bool) -> Self {
		self.tracks = tracks;
		self
	}
}

/// Counter collection registry. Cheap to clone (`Arc` inside for the shared
/// state). One instance per relay; sessions get tier-scoped handles via
/// [`Registry::tier`]. The `moq-stats` crate drains it with
/// [`Registry::report`] to publish the counters as MoQ broadcasts.
#[derive(Clone)]
pub struct Registry {
	config: Config,
	storage: Storage,
}

type Sources = Lock<HashMap<usize, Weak<WireInner>>>;

#[derive(Clone)]
enum Storage {
	Disabled,
	Aggregate(Arc<Aggregate>),
	Full(Arc<Shared>),
}

#[derive(Default)]
struct Aggregate {
	traffic: Arc<TierCounters>,
	sessions: Arc<SessionCounters>,
	wire: Sources,
}

/// State shared by every clone of a [`Registry`].
#[derive(Default)]
struct Shared {
	/// Reserve names even after the last row retires, since its totals live on.
	tiers: Lock<HashSet<Tier>>,
	tier_limit_warned: AtomicBool,
	/// Completed entries folded by tier before pruning. Lock before either map
	/// so a snapshot sees each entry either here or live, never both or neither.
	retired: Lock<Snapshot>,
	outcomes: outcomes::Listeners,
	windows: Option<Arc<windows::Source>>,
	entries: Lock<HashMap<Path, Arc<BroadcastEntry>>>,
	/// Which entry counts each path. Lock after `entries`.
	rows: Lock<rows::Rows>,
	/// Connected-session gauges keyed by `(tier, (root, label))`. Independent of any
	/// broadcast; surfaced on the per-tier session tracks and in the totals and
	/// presence tracks. A tier's inner map is
	/// created the first time a session records under it.
	sessions: Lock<HashMap<Tier, HashMap<SessionKey, Arc<SessionCounters>>>>,
	wire: Sources,
}

/// The `(root, label)` a tier's session gauges are keyed by.
type SessionKey = (Path, Path);

/// Per-broadcast counters, lazily split by tier. A tier's [`TierCounters`] is
/// created the first time a guard records under that label, so the set of tiers
/// is fully dynamic. A [`Scope`] resolves the `Arc<TierCounters>` once per session
/// tier and hands it to the guards and meters it creates, so the per-byte path
/// never touches this map.
struct BroadcastEntry {
	tiers: Mutex<HashMap<Tier, Arc<TierCounters>>>,
}

impl BroadcastEntry {
	/// Get-or-create the counters for `tier` on this broadcast.
	fn tier(&self, tier: &Tier, path: &Path, windows: Option<&Arc<windows::Source>>) -> Arc<TierCounters> {
		self.tiers
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entry(tier.clone())
			.or_insert_with(|| {
				Arc::new(TierCounters {
					windows: windows.and_then(|source| source.recorder(path, tier)),
					..Default::default()
				})
			})
			.clone()
	}
}

/// Publisher and subscriber [`Counters`] for one `(broadcast, tier)`. The two
/// sides are named explicitly (rather than indexed by a `Role` enum) because
/// the bump-path call sites always know which side they're on at compile time.
#[derive(Default)]
struct TierCounters {
	frontiers: lag::Frontiers,
	publisher: Counters,
	subscriber: Counters,
	// Bound the session driver's Send proof through every payload meter.
	windows: Option<SendCell<windows::Recorder>>,
}

impl Registry {
	/// Build an enabled registry from `config`.
	pub fn new(config: Config) -> Self {
		let shared = Shared {
			windows: config.windows.as_ref().map(windows::Source::new),
			..Default::default()
		};
		Self::with_storage(config, Storage::Full(Arc::new(shared)))
	}

	fn with_storage(mut config: Config, storage: Storage) -> Self {
		// Apply registrations here so replacing the public prefix set can't undo them.
		for (prefix, ..) in &config.excluded_egress {
			config.exclude.insert(prefix.clone());
		}
		Self { config, storage }
	}

	/// Collect node totals under the default tier without retaining path, label or tier history.
	/// Only live sessions and their meters need storage. No publisher or periodic drain is required.
	pub fn aggregate(config: Config) -> Self {
		Self::with_storage(config, Storage::Aggregate(Arc::default()))
	}

	fn full(&self) -> Option<&Arc<Shared>> {
		match &self.storage {
			Storage::Full(shared) => Some(shared),
			_ => None,
		}
	}

	fn sources(&self) -> Option<&Sources> {
		match &self.storage {
			Storage::Disabled => None,
			Storage::Full(shared) => Some(&shared.wire),
			Storage::Aggregate(shared) => Some(&shared.wire),
		}
	}

	/// Build a no-op registry: every handle is empty and all bumps are dropped.
	pub fn disabled() -> Self {
		Self {
			config: Config::default(),
			storage: Storage::Disabled,
		}
	}

	/// Whether this registry collects counters.
	pub fn is_enabled(&self) -> bool {
		!matches!(self.storage, Storage::Disabled)
	}

	/// The shared state, panicking for a disabled registry. Tests build enabled
	/// registries so this is always present.
	#[cfg(test)]
	fn shared(&self) -> &Arc<Shared> {
		self.full().expect("full stats registry")
	}

	/// Returns a tier-scoped handle, counting under the default tier if the
	/// [limit](Config::max_tiers) is full and this tier is new. Use [`Self::try_tier`]
	/// to refuse admission instead.
	pub fn tier(&self, tier: Tier) -> Handle {
		let tier = self.tier_or_default(tier);
		Handle {
			stats: self.clone(),
			tier,
		}
	}

	/// Reserve a tier for this registry's lifetime. A full registry returns `None`
	/// for new names beyond [`Config::max_tiers`]. Existing tiers and the default
	/// tier always succeed, as do aggregate and disabled registries.
	pub fn try_tier(&self, tier: Tier) -> Option<Handle> {
		self.admit_tier(&tier).then(|| Handle {
			stats: self.clone(),
			tier,
		})
	}

	fn admit_tier(&self, tier: &Tier) -> bool {
		let Some(shared) = self.full() else { return true };
		if tier.label().is_empty() {
			return true;
		}
		let mut tiers = shared.tiers.lock();
		if tiers.len() < self.config.max_tiers {
			tiers.insert(tier.clone());
			return true;
		}
		if tiers.contains(tier) {
			return true;
		}
		drop(tiers);
		// A full registry never frees a slot. Warn once for that registry, even
		// if a decider keeps sending a different name on every request.
		if !shared.tier_limit_warned.swap(true, Ordering::Relaxed) {
			tracing::warn!(max_tiers = self.config.max_tiers, %tier, "stats tier limit reached, refusing new tiers");
		}
		false
	}

	fn tier_or_default(&self, tier: Tier) -> Tier {
		if self.admit_tier(&tier) { tier } else { Tier::default() }
	}

	/// Attribute refusals only to already admitted tiers. A refusal cannot reserve a slot.
	#[cfg(feature = "_relay")]
	pub fn refusal_tier(&self, tier: Tier) -> Handle {
		let known = self.full().is_some_and(|shared| shared.tiers.lock().contains(&tier));
		Handle {
			stats: self.clone(),
			tier: if known { tier } else { Tier::default() },
		}
	}

	/// Add `n` publisher-side payload bytes on `(path, tier)`. The `fuzz`
	/// module exposes this to the stats producer bench. A report drops the entry
	/// unless a guard still holds it.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn bump_publisher_bytes(&self, path: impl Into<Path>, tier: &Tier, n: u64) {
		let Some(entry) = self.entry(path, &self.tier_or_default(tier.clone())) else {
			return;
		};
		entry.publisher.bytes.fetch_add(n, Ordering::Relaxed);
	}

	/// Resolve the pre-label payload meter used as the stats write benchmark's baseline.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn publisher_meter(&self, path: impl Into<Path>, tier: &Tier) -> Meter {
		Meter {
			target: self.entry(path, &self.tier_or_default(tier.clone())).map(|counters| {
				Arc::new(Target::Report {
					counters,
					account: None,
				})
			}),
			..Meter::default()
		}
	}

	/// Report `path` apart while the returned handle lives: what is counted at and beneath it is
	/// never rolled up into an entry above it (see [`Config::max_entries_per_prefix`]), and a
	/// [`moq-stats`](https://docs.rs/moq-stats) producer publishes a view of it alone.
	///
	/// A path that [`Config::exclude_nested`] excludes stands for the one above the excluded
	/// name, which that name's stats are of.
	///
	/// A session holds one for the [root](SessionInfo::root) it is scoped to, and
	/// [`Session::level`] for whatever else its peer may read. Hold one for the empty path to
	/// publish a view of the whole node. Does nothing on a disabled or aggregate registry.
	pub fn level(&self, path: impl Into<Path>) -> Level {
		let path = path.into();
		let path = match self.excluded(&path) {
			Some(depth) => path.head(depth).expect("no deeper than the path"),
			None => path,
		};
		let shared = self.full().cloned();
		if let Some(shared) = &shared {
			shared.rows.lock().hold(&path);
		}
		Level { shared, path }
	}

	/// [`Self::level`] for a session, whose reach never publishes a view of the whole node.
	fn session_level(&self, path: &Path) -> Option<Level> {
		(!path.is_empty() && self.excluded(path) != Some(0)).then(|| self.level(path))
	}

	/// How many segments of `path` precede the first name [`Config::exclude_nested`] excludes.
	fn excluded(&self, path: &Path) -> Option<usize> {
		let nested = &self.config.exclude_nested;
		if nested.is_empty() {
			return None;
		}
		(0..)
			.map_while(|depth| path.skip(depth))
			.position(|rest| nested.matches(rest.as_str()))
	}

	/// The counters for `path`.
	fn entry(&self, path: impl Into<Path>, tier: &Tier) -> Option<Arc<TierCounters>> {
		// A disabled registry never allocates state.
		if !self.is_enabled() {
			return None;
		}
		let path: Path = path.into();
		// Skip excluded paths (our own stats broadcasts and any sibling category
		// under the same prefix) so serving a stats broadcast doesn't generate
		// more stats.
		if self.config.exclude.matches(path.as_str()) || self.excluded(&path).is_some() {
			return None;
		}
		let shared = match &self.storage {
			Storage::Disabled => return None,
			Storage::Aggregate(total) => return Some(total.traffic.clone()),
			Storage::Full(shared) => shared,
		};
		let mut entries = shared.entries.lock();
		let path = match entries.contains_key(&path) {
			true => path,
			false => shared.rows.lock().place(&path, self.config.max_entries_per_prefix),
		};
		let entry = entries
			.entry(path.clone())
			.or_insert_with(|| {
				shared.rows.lock().insert(&path);
				Arc::new(BroadcastEntry {
					tiers: Mutex::default(),
				})
			})
			.clone();
		drop(entries);
		Some(entry.tier(tier, &path, shared.windows.as_ref()))
	}

	/// Get-or-create the session gauge for `label` under `root` on `tier`. `None`
	/// for a disabled registry. Unlike [`Self::entry`], labels key sessions rather
	/// than broadcasts, so no cycle-breaking filter is needed.
	fn session_counters(&self, tier: &Tier, root: &Path, label: &Path) -> Option<Arc<SessionCounters>> {
		let shared = match &self.storage {
			Storage::Disabled => return None,
			Storage::Aggregate(total) => return Some(total.sessions.clone()),
			Storage::Full(shared) => shared,
		};
		let mut sessions = shared.sessions.lock();
		Some(
			sessions
				.entry(tier.clone())
				.or_default()
				.entry((root.clone(), label.clone()))
				.or_default()
				.clone(),
		)
	}

	/// Take a host-level [`Snapshot`]: every counter summed across all
	/// tracked broadcasts, split by tier and role, plus per-tier session
	/// presence. Briefly takes the entry then the session locks. Returns an
	/// all-zero snapshot for a disabled registry.
	///
	/// Unlike [`Registry::report`], this collapses per-broadcast detail into
	/// node lifetime totals (what a `/metrics`-style scrape wants) and never prunes.
	/// Retired entries remain in these totals after [`Self::report`] prunes them.
	pub fn snapshot(&self) -> Snapshot {
		self.snapshot_at(Instant::now())
	}

	fn snapshot_at(&self, now: Instant) -> Snapshot {
		self.collect_wire();
		let shared = match &self.storage {
			Storage::Disabled => return Snapshot::default(),
			Storage::Aggregate(total) => {
				let mut snap = Snapshot::default();
				let (presence, activity, _) = total.sessions.snapshot(now);
				snap.sessions.insert(Tier::default(), presence);
				snap.activity.insert(Tier::default(), activity);
				total.sessions.control(snap.control.entry(Tier::default()).or_default());
				total.traffic.frontiers.sample(now);
				let traffic = snap.traffic.entry(Tier::default()).or_default();
				traffic[Role::Publisher.idx()] = total.traffic.publisher.snapshot();
				traffic[Role::Subscriber.idx()] = total.traffic.subscriber.snapshot();
				return snap;
			}
			Storage::Full(shared) => shared,
		};
		let retired = shared.retired.lock();
		let mut snap = retired.clone();
		{
			let entries = shared.entries.lock();
			for entry in entries.values() {
				let tiers = entry.tiers.lock().unwrap_or_else(PoisonError::into_inner);
				for (tier, counters) in tiers.iter() {
					counters.frontiers.sample(now);
					let totals = snap.traffic.entry(tier.clone()).or_default();
					totals[Role::Publisher.idx()].add(counters.publisher.snapshot());
					totals[Role::Subscriber.idx()].add(counters.subscriber.snapshot());
				}
			}
		}
		{
			let sessions = shared.sessions.lock();
			for (tier, labels) in sessions.iter() {
				let totals = snap.sessions.entry(tier.clone()).or_default();
				let activity = snap.activity.entry(tier.clone()).or_default();
				for counters in labels.values() {
					let (presence, active, _) = counters.snapshot(now);
					totals.add(presence);
					activity.add(active);
					counters.control(snap.control.entry(tier.clone()).or_default());
				}
			}
		}
		// A tier whose sessions were all pruned still reports, as zero connected.
		for tier in snap.sessions.keys() {
			snap.activity.entry(tier.clone()).or_default();
		}
		snap
	}

	/// Refill `report` with the per-broadcast detail and prune dead entries.
	///
	/// Clears `report`, keeping its capacity so a caller draining on an
	/// interval reuses one report instead of allocating per drain, then fills
	/// every `(broadcast, tier)` traffic readout, every `(tier, root, label)`
	/// session gauge and every held level. Enabled track activity rows close with their broadcast.
	/// Entries no guard references anymore are dropped after
	/// their final readout, which is marked `closed`, so a publisher draining on
	/// an interval sees the closing readout exactly once. A pruned path that
	/// sees traffic again restarts from zero; see the module docs on counter
	/// resets. Leaves the report empty for disabled and aggregate registries.
	///
	/// `now` is the drain's time, usually [`Instant::now`], which dates each
	/// session's activity window, open track activity and viewer lag samples.
	pub fn report(&self, report: &mut Report, now: Instant) {
		report.traffic.clear();
		report.sessions.clear();
		report.levels.clear();
		let Some(shared) = self.full() else { return };
		self.collect_wire();
		let mut retired = shared.retired.lock();
		// Each readout decides its prune first. Counters only the map holds can't
		// be reached by any guard (a new one needs the map lock held here), so
		// their readout is final: it is marked closed, folded into the retired
		// totals, and dropped, with no bump able to land after it.
		shared.entries.lock().retain(|path, entry| {
			let free = Arc::strong_count(entry) == 1;
			let mut tiers = entry.tiers.lock().unwrap_or_else(PoisonError::into_inner);
			tiers.retain(|tier, counters| {
				counters.frontiers.sample(now);
				let closed = free && Arc::strong_count(counters) == 1;
				let (publisher, publisher_since, _) = counters.publisher.readout();
				let (subscriber, subscriber_since, publishers) = counters.subscriber.readout();
				report.traffic.push(TrafficEntry {
					path: path.clone(),
					tier: tier.clone(),
					publisher,
					subscriber,
					publishers,
					announced: Announced {
						publisher: publisher_since,
						subscriber: subscriber_since,
					},
					closed,
				});
				if closed {
					let totals = retired.traffic.entry(tier.clone()).or_default();
					totals[Role::Publisher.idx()].add(publisher);
					totals[Role::Subscriber.idx()].add(subscriber);
				}
				!closed
			});
			let closed = free && tiers.is_empty();
			if closed {
				shared.rows.lock().remove(path);
			}
			!closed
		});

		shared.sessions.lock().retain(|tier, labels| {
			labels.retain(|(root, label), counters| {
				// Nothing can join a row only the map holds (that needs the lock held here),
				// but a meter outliving its session still writes until its last clone drops.
				let unheld = Arc::strong_count(counters) == 1;
				if unheld {
					// Pair with the last writer's Arc release before retiring its relaxed
					// request counters. Requests never take the live-session lock.
					fence(Ordering::Acquire);
				}
				let (presence, _, empty) = counters.snapshot(now);
				let closed = unheld && empty;
				report.sessions.push(SessionEntry {
					tier: tier.clone(),
					root: root.clone(),
					label: label.clone(),
					presence,
					closed,
				});
				if closed {
					retired.sessions.entry(tier.clone()).or_default().add(presence);
					counters.control(retired.control.entry(tier.clone()).or_default());
				}
				!closed
			});
			!labels.is_empty()
		});
		report.levels.extend(shared.rows.lock().levels().cloned());
	}

	/// Sample each source once before taking the counter maps, independently of held tracks.
	fn collect_wire(&self) {
		let Some(sources) = self.sources() else { return };
		// A sourced sample makes a syscall, so sample outside the registration lock.
		let live: Vec<_> = sources.lock().values().filter_map(Weak::upgrade).collect();
		for source in live {
			source.sample(false);
		}
	}
}

/// Keeps one path reported apart, from [`Registry::level`] or [`Session::level`].
#[must_use = "dropping a level stops reporting it apart"]
pub struct Level {
	/// `None` for a registry that reports no paths.
	shared: Option<Arc<Shared>>,
	path: Path,
}

impl Level {
	/// The path reported apart.
	pub fn path(&self) -> &Path {
		&self.path
	}
}

impl fmt::Debug for Level {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("Level").field(&self.path).finish()
	}
}

impl Drop for Level {
	fn drop(&mut self) {
		if let Some(shared) = &self.shared {
			shared.rows.lock().release(&self.path);
		}
	}
}

impl Default for Registry {
	/// A disabled (no-op) registry; see [`Registry::disabled`].
	fn default() -> Self {
		Self::disabled()
	}
}

/// Tier-scoped wrapper around [`Registry`]. What `crate::Client::with_stats` and
/// `crate::Server::with_stats` accept. Cheap to clone.
#[derive(Clone)]
pub struct Handle {
	stats: Registry,
	tier: Tier,
}

/// A refused session, as [`Handle::refuse`] counts it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Refusal {
	/// The session's resolved stats label.
	pub label: Path,
	/// Dialed endpoint, when provided by the embedder.
	pub endpoint: Option<Endpoint>,
	/// Why it was refused.
	pub reason: RefusalKind,
}

impl Refusal {
	/// Attach the credential-free endpoint to publish in outcome records.
	pub fn with_endpoint(mut self, endpoint: Endpoint) -> Self {
		self.endpoint = Some(endpoint);
		self
	}

	/// A session under `label`, refused for `reason`.
	pub fn new(label: impl Into<Path>, reason: RefusalKind) -> Self {
		Self {
			label: label.into(),
			endpoint: None,
			reason,
		}
	}
}

/// A connected session or admitted request, as [`Handle::session`] and
/// [`Handle::request`] record it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SessionInfo {
	/// The session's resolved stats label.
	pub label: Path,
	/// Admission time on the monotonic clock, used for abnormal-end durations.
	pub started: Instant,
	/// Dialed endpoint, absent on a logical link spanning multiple dials.
	pub endpoint: Option<Endpoint>,
	/// The origin root the session is scoped to, empty (the default) for none.
	/// Fixed for the session's life: a [`Session::retag`] keeps it.
	pub root: Path,
	/// An opaque publisher identity attached to ingress announce stats.
	pub publisher: Option<String>,
}

impl SessionInfo {
	/// Attach the credential-free endpoint to publish in outcome records.
	pub fn with_endpoint(mut self, endpoint: Endpoint) -> Self {
		self.endpoint = Some(endpoint);
		self
	}

	/// A session under `label`, without a root.
	pub fn new(label: impl Into<Path>) -> Self {
		Self {
			label: label.into(),
			endpoint: None,
			started: Instant::now(),
			root: Path::empty(),
			publisher: None,
		}
	}

	/// Set the root the session is scoped to.
	pub fn with_root(mut self, root: impl Into<Path>) -> Self {
		self.root = root.into();
		self
	}

	/// Set the opaque publisher identity reported on live ingress stats paths.
	pub fn with_publisher(mut self, publisher: impl Into<Option<String>>) -> Self {
		self.publisher = publisher.into();
		self
	}
}

impl Handle {
	/// Count a session refused outside relay admission under its resolved label and tier.
	pub fn refuse(&self, refusal: Refusal) {
		if let Some(presence) = self.stats.session_counters(&self.tier, &Path::empty(), &refusal.label) {
			presence
				.sessions_refused
				.counter(refusal.reason)
				.fetch_add(1, Ordering::Relaxed);
			self.stats.emit(&refusal.label, |at| Outcome::Refused {
				at,
				reason: refusal.reason,
				endpoint: refusal.endpoint,
			});
		}
	}

	/// Record a connected session on this tier. Hold the returned guard for
	/// the session's lifetime; dropping it bumps `sessions_ended`. Counts
	/// presence regardless of any data flow, so a session that merely connects
	/// is still billable. Surfaced on the session track for this tier, keyed by
	/// its label, in its totals, and in that label's presence track.
	pub fn session(&self, session: SessionInfo) -> Session {
		self.context(session, Context::Session)
	}

	/// Count one admitted request under its label and root, and meter its traffic
	/// without session presence.
	///
	/// A request has no session end to classify, so it never records a failure.
	pub fn request(&self, request: SessionInfo) -> Session {
		self.context(request, Context::Request)
	}

	fn context(&self, info: SessionInfo, context: Context) -> Session {
		let SessionInfo {
			label,
			root,
			publisher,
			endpoint,
			started,
		} = info;
		let presence = self.stats.session_counters(&self.tier, &root, &label);
		if let Some(presence) = &presence {
			match context {
				Context::Session => {
					presence.sessions_started.fetch_add(1, Ordering::Relaxed);
				}
				Context::Request => {
					presence.requests.fetch_add(1, Ordering::Relaxed);
				}
			}
		}
		let payload = presence
			.as_ref()
			.filter(|_| matches!(context, Context::Session))
			.map(|row| {
				let payload = Arc::new(PayloadCounters {
					connected: AtomicBool::new(true),
					..Default::default()
				});
				row.bytes().join(
					&payload,
					Payload::default(),
					Sample {
						seen: Payload::default(),
						moved: None,
					},
				);
				payload
			});
		let traffic = Arc::new(SessionTraffic {
			current: Mutex::new(Current {
				failure: None,
				disconnected: false,
				tier: self.tier.clone(),
				label,
				publisher,
				presence,
			}),
			payload,
			wired: AtomicBool::new(false),
		});
		Session {
			inner: Some(Arc::new(SendCell::new(SessionInner {
				registry: self.stats.clone(),
				endpoint,
				started,
				_level: self.stats.session_level(&root),
				root,
				connected: matches!(context, Context::Session),
				account: Arc::new(Account {
					traffic: SendCell::new(traffic.clone()),
					track: None,
				}),
				traffic,
				generation: AtomicU64::new(0),
				viewers: Mutex::new(HashMap::new()),
				ingress_announces: Mutex::new(HashMap::new()),
				announce_ids: AtomicU64::new(0),
				tracks: self.stats.config.tracks.then(Arc::default),
				held: Mutex::new(Vec::new()),
				wire: Mutex::new(Vec::new()),
				#[cfg(feature = "_relay")]
				publications: Default::default(),
			}))),
			#[cfg(feature = "_relay")]
			observation: None,
			audience: None,
			connection_bytes: None,
			peer_acks: false,
		}
	}
}

impl Default for Handle {
	/// A no-op handle backed by a disabled [`Registry`].
	fn default() -> Self {
		Registry::disabled().tier(Tier::default())
	}
}

enum Context {
	Session,
	Request,
}

/// Registered wire counters; dropping this adds their final reading and unregisters them.
#[derive(Default)]
pub struct Wire {
	inner: Option<Arc<WireInner>>,
}

struct WireInner {
	session: Arc<SendCell<SessionInner>>,
	counters: crate::transport::Wire,
	last: Mutex<WireState>,
}

#[derive(Default)]
struct WireState {
	/// The [`WIRE`] counters as last read.
	read: [u64; Presence::WIRE_FIELDS],
	closed: bool,
}

/// How to read each counter a transport's [`crate::transport::Wire`] carries, in the order of the
/// [`Presence::wire_mut`] fields that sum them.
const WIRE: [fn(&crate::transport::Wire) -> u64; Presence::WIRE_FIELDS] = [
	|wire| wire.sent_bytes(),
	|wire| wire.received_bytes(),
	|wire| wire.lost_bytes(),
	|wire| wire.credit_stalls(),
	|wire| crate::transport::micros(wire.credit_stalled()),
	|wire| crate::transport::micros(wire.credit_held_readers()),
	|wire| crate::transport::micros(wire.credit_held_evicted()),
	|wire| crate::transport::micros(wire.cwnd_blocked()),
	|wire| crate::transport::micros(wire.pacing_blocked()),
];

impl WireInner {
	fn sample(&self, close: bool) -> bool {
		let current = self
			.session
			.traffic
			.current
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		self.sample_on(&current, close)
	}

	/// Current always precedes last: tier changes and a tick cannot attribute one reading twice.
	fn sample_on(&self, current: &Current, close: bool) -> bool {
		let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
		if last.closed {
			return false;
		};
		// Refresh under `last`, so the reading compared against it is this sampler's own.
		self.counters.refresh();
		let read = WIRE.map(|read| read(&self.counters));
		if let Some(presence) = &current.presence {
			for ((counter, now), then) in presence.wire.iter().zip(read).zip(last.read) {
				// Most counters hold still between ticks, and an atomic add costs even when zero.
				let delta = now.saturating_sub(then);
				if delta > 0 {
					counter.fetch_add(delta, Ordering::Relaxed);
				}
			}
		}
		*last = WireState { read, closed: close };
		!close
	}
}

impl Drop for Wire {
	fn drop(&mut self) {
		if let Some(inner) = &self.inner {
			inner.sample(true);
			if let Some(sources) = inner.session.registry.sources() {
				let mut wire = sources.lock();
				wire.remove(&(Arc::as_ptr(inner) as usize));
				shrink(&mut *wire);
			}
		}
	}
}

/// Which side of a [`TierCounters`] a bump lands on: publisher (egress) or
/// subscriber (ingress). `Default` is `Publisher`, chosen only so an empty
/// [`Meter`] / [`Scope`] has one. An empty meter has no target.
#[derive(Copy, Clone, Default)]
enum Side {
	#[default]
	Publisher,
	Subscriber,
}

impl Side {
	fn counters(self, tier: &TierCounters) -> &Counters {
		match self {
			Side::Publisher => &tier.publisher,
			Side::Subscriber => &tier.subscriber,
		}
	}
}

/// Traffic context for a connection or request, created by [`Handle::session`] or [`Handle::request`].
///
/// Cheap to clone (an `Arc` inside): one context is shared by both origin handles
/// of a session (its publish and subscribe halves) so presence and viewer counts
/// are never double-attributed. It carries three things:
///
/// * the tier and label, so any broadcast reached through a tagged origin handle
///   resolves the right per-`(path, tier)` counters and its bytes count toward the label,
/// * the presence gauge: `sessions_started` bumps when the context is created and
///   `sessions_ended` when the last clone drops; a request instead bumps `requests`
///   once at admission and never touches session presence,
/// * the egress viewer refcount map (first/last active subscription per broadcast),
///   driving `broadcasts_started` / `broadcasts_ended`.
///
/// [`Session::retag`] moves a live context to another tier and label: presence and traffic
/// recorded afterwards land there, while what was already counted stays put and an
/// open subscription or announce closes on the tier it opened on.
///
/// [`Session::default`] is the no-op context (disabled registry / untagged caller):
/// every bump reached through it is silently dropped, so a handle can hold one
/// unconditionally instead of threading an `Option`.
#[derive(Clone, Default)]
pub struct Session {
	// Per accepted connection, including one with no metering context.
	#[cfg(feature = "_relay")]
	pub(crate) observation: Option<Arc<Observation>>,
	/// `None` for the no-op context (disabled registry or a `default()` handle).
	///
	/// The context and its wire counters reference each other, so every future
	/// holding a context would repeat that recursive Send proof; [`SendCell`]
	/// checks it once here.
	inner: Option<Arc<SendCell<SessionInner>>>,
	/// The connection whose subscriptions the egress handles count for, which its bandwidth
	/// allocator tells apart from other readers (see [`crate::track::Audience`]). Rides along here because this context
	/// already reaches every handle a session reads through, counted or not.
	audience: Option<crate::track::Audience>,
	/// A client can reuse the same context for connections with different byte counters.
	/// Unbound scopes follow the counters registered directly through [`Session::wire`].
	connection_bytes: Option<bool>,
	peer_acks: bool,
}

/// A shared revision for the relay's passive inspection of an origin and its sessions.
#[cfg(feature = "_relay")]
#[derive(Clone)]
pub struct Changes(kio::Producer<u64>);

#[cfg(feature = "_relay")]
impl Changes {
	/// Start observing the current revision.
	pub fn subscribe(&self) -> kio::Consumer<u64> {
		self.0.consume()
	}

	/// Invalidate snapshots without queuing the changes themselves.
	pub fn notify(&self) {
		if let Ok(mut revision) = self.0.write() {
			*revision = revision.wrapping_add(1);
		}
	}

	pub(crate) fn new() -> Self {
		Self(kio::Producer::new(0))
	}

	pub(crate) fn close(&self) {
		let _ = self.0.close();
	}
}

#[cfg(feature = "_relay")]
type Stream = (Path, Option<crate::origin::Incarnation>);

// Separate from metered viewers: excluded and datagram subscriptions must not
// change the lifetime of a metered broadcast, including across tier changes.
#[cfg(feature = "_relay")]
pub(crate) struct Observation {
	pub(crate) id: std::sync::OnceLock<u64>,
	changes: Changes,
	streams: Mutex<HashMap<Stream, usize>>,
}

#[cfg(feature = "_relay")]
impl Observation {
	pub(crate) fn new(changes: Changes) -> Self {
		Self {
			id: Default::default(),
			changes,
			streams: Default::default(),
		}
	}

	pub(crate) fn streams(&self) -> Vec<Stream> {
		self.streams
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.keys()
			.cloned()
			.collect()
	}
}

#[cfg(feature = "_relay")]
struct Reader {
	observation: Arc<Observation>,
	stream: Stream,
}

#[cfg(feature = "_relay")]
impl Reader {
	fn open(&self) {
		let mut streams = self.observation.streams.lock().unwrap_or_else(PoisonError::into_inner);
		let count = streams.entry(self.stream.clone()).or_default();
		*count += 1;
		if *count == 1 {
			drop(streams);
			self.observation.changes.notify();
		}
	}

	fn close(&self) {
		let mut streams = self.observation.streams.lock().unwrap_or_else(PoisonError::into_inner);
		let count = streams.get_mut(&self.stream).expect("opened reader");
		*count -= 1;
		if *count == 0 {
			streams.remove(&self.stream);
			shrink(&mut *streams);
			drop(streams);
			self.observation.changes.notify();
		}
	}
}

/// Which peak a [`Session::hold`] raises.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Cap {
	Announces,
	Subscriptions,
	Tracks,
}

/// The shared traffic context; its last clone closes presence only for a session.
struct SessionInner {
	/// Requests meter traffic but never open or close connected-session presence.
	connected: bool,
	endpoint: Option<Endpoint>,
	started: Instant,
	registry: Registry,
	/// The origin root the session is scoped to; a retag keeps it.
	root: Path,
	/// Reports that root apart while the session lives.
	_level: Option<Level>,
	/// This session's payload bytes, shared with the meters it hands out.
	traffic: Arc<SessionTraffic>,
	/// What meters not narrowed to an egress track count toward.
	account: Arc<Account>,
	/// Bumped on every tier or label change, so a [`Scope`] notices without taking a lock.
	generation: AtomicU64,
	/// Egress viewer refcount, keyed by absolute broadcast path: the first active
	/// subscription this context opens for a broadcast bumps `broadcasts_started`, the last
	/// to close bumps `broadcasts_ended` on the same counters, even across a tier change.
	viewers: Mutex<HashMap<Path, Viewer>>,
	/// Active ingress announce guards and their current publisher identities.
	ingress_announces: Mutex<HashMap<u64, IngressAnnounce>>,
	announce_ids: AtomicU64,
	/// The egress tracks some handle of this context holds, or `None` unless
	/// [`Config::tracks`] asked to keep them apart.
	tracks: Option<Arc<Tracks>>,
	/// What this session holds against each cap right now, so a tier change can seed the
	/// new tier's peaks with slots it still holds.
	held: Mutex<Vec<(Cap, Weak<AtomicUsize>)>>,
	/// Weak, because a wire guard retains this context until its final reading.
	wire: Mutex<Vec<Weak<WireInner>>>,
	/// Counted whether or not the registry meters anything.
	#[cfg(feature = "_relay")]
	publications: Publications,
}

struct IngressAnnounce {
	counters: Arc<TierCounters>,
	publisher: Option<String>,
}

/// How many broadcasts and claims a session's peer holds announced to this node.
#[cfg(feature = "_relay")]
#[derive(Clone, Default)]
struct Publications(kio::Shared<std::cell::Cell<usize>>);

#[cfg(feature = "_relay")]
impl Publications {
	/// Count one more until the guard drops. Only the first and the last wake a waiter, so a
	/// peer announcing thousands wakes it once.
	fn open(&self) -> Publication {
		let mut held = self.0.lock();
		match held.get() {
			0 => *held.get_mut() = 1,
			count => held.set(count + 1),
		}
		drop(held);
		Publication(self.clone())
	}
}

/// One of a session's [`Publications`], until it drops.
#[cfg(feature = "_relay")]
struct Publication(Publications);

#[cfg(feature = "_relay")]
impl Drop for Publication {
	fn drop(&mut self) {
		let mut held = self.0.0.lock();
		match held.get() {
			1 => *held.get_mut() = 0,
			count => held.set(count - 1),
		}
	}
}

/// The tier and label a [`Session`] records under right now.
struct Current {
	failure: Option<Failure>,
	/// The session's end is counted, so nothing counts it or moves it again.
	disconnected: bool,
	tier: Tier,
	label: Path,
	publisher: Option<String>,
	/// The presence gauge for `(tier, label)`, or `None` for a disabled registry.
	presence: Option<Arc<SessionCounters>>,
}

/// Meters retain the current row across retags and after disconnect. The payload
/// allocation stays alive until its registration is removed, even during the last drop.
struct SessionTraffic {
	current: Mutex<Current>,
	// Requests need no activity sampling and write directly to their current row.
	payload: Option<Arc<PayloadCounters>>,
	wired: AtomicBool,
}

impl SessionTraffic {
	fn record(&self, bump: impl FnOnce(&PayloadCounters)) {
		if let Some(payload) = &self.payload {
			bump(payload);
		} else {
			// Only this request can retag its meters. Other requests and scrapes
			// share the atomics, never this lock.
			let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
			if let Some(row) = &current.presence {
				bump(&row.request_payload);
			}
		}
	}
}

impl Drop for SessionTraffic {
	fn drop(&mut self) {
		let current = self.current.get_mut().unwrap_or_else(PoisonError::into_inner);
		if let (Some(row), Some(payload)) = (&current.presence, &self.payload) {
			row.bytes().leave(payload);
		}
	}
}

#[derive(Default, Debug)]
struct PayloadCounters {
	sent: AtomicU64,
	received: AtomicU64,
	transmitted: AtomicU64,
	/// A connected session that has not ended: its [`Activity`] counts. Requests never set it.
	connected: AtomicBool,
	/// Accepted egress subscriptions move with this session across label and tier changes.
	subscriptions: AtomicUsize,
}

impl PayloadCounters {
	fn load(&self) -> Payload {
		Payload {
			sent: self.sent.load(Ordering::Relaxed),
			received: self.received.load(Ordering::Relaxed),
			transmitted: self.transmitted.load(Ordering::Relaxed),
		}
	}
}

/// One broadcast's viewer refcount within a [`Session`].
struct Viewer {
	subscriptions: u32,
	/// The counters `broadcasts_started` bumped on, where `broadcasts_ended` lands too.
	counters: Arc<TierCounters>,
}

/// A [`Session`]'s egress tracks, by broadcast path and track name.
type Tracks = Mutex<hashbrown::HashMap<TrackKey, Weak<Account>>>;

/// A [`Tracks`] key.
#[derive(Clone, PartialEq, Eq, Hash)]
struct TrackKey {
	path: Path,
	name: Arc<str>,
}

/// A borrowed [`TrackKey`], so a lookup allocates nothing. Hashes as the key does: its fields
/// in the same order, `&str` as `Arc<str>`.
#[derive(Hash)]
struct TrackRef<'a> {
	path: &'a Path,
	name: &'a str,
}

impl hashbrown::Equivalent<TrackKey> for TrackRef<'_> {
	fn equivalent(&self, key: &TrackKey) -> bool {
		*self.path == key.path && *self.name == *key.name
	}
}

/// What a [`Meter`] counts its session's payload toward: the session's totals and, once
/// [`Scope::track`] narrowed it, one egress track's. One pointer, so a group's meter stays small.
struct Account {
	// A meter reaches the whole current session row. Prove it Send here once
	// so downstream futures carrying meters stay within rustc's recursion limit.
	traffic: SendCell<Arc<SessionTraffic>>,
	track: Option<Carried>,
}

/// One egress track of a [`Session`], shared by every handle the session holds on it.
struct Carried {
	/// The map listing this track, which it leaves on drop. The map holds this track's
	/// [`Account`] again; [`SendCell`] proves that cycle once rather than in every future
	/// holding a meter.
	tracks: SendCell<Weak<Tracks>>,
	key: TrackKey,
	subscriptions: AtomicU64,
	bytes: AtomicU64,
	frames: AtomicU64,
	groups: AtomicU64,
	datagrams: AtomicU64,
}

impl Carried {
	/// Its entry, or `None` while it has no open subscription and has sent no payload, such
	/// as for a track a peer only asked about.
	fn entry(&self) -> Option<TrackEntry> {
		let egress = TrackTraffic {
			subscriptions: self.subscriptions.load(Ordering::Relaxed),
			bytes: self.bytes.load(Ordering::Relaxed),
			frames: self.frames.load(Ordering::Relaxed),
			groups: self.groups.load(Ordering::Relaxed),
			datagrams: self.datagrams.load(Ordering::Relaxed),
		};
		(egress != TrackTraffic::default()).then(|| TrackEntry {
			path: self.key.path.clone(),
			name: self.key.name.clone(),
			egress,
		})
	}
}

impl Drop for Carried {
	fn drop(&mut self) {
		let Some(tracks) = self.tracks.upgrade() else { return };
		let mut tracks = tracks.lock().unwrap_or_else(PoisonError::into_inner);
		// A lookup after the last handle dropped may have listed a successor already.
		if tracks.get(&self.key).is_some_and(|account| account.strong_count() == 0) {
			tracks.remove(&self.key);
		}
	}
}

impl Session {
	/// Hold a [`Registry::level`] for `path`, an absolute prefix this session's peer may read
	/// besides its root. `None` where there is nothing to hold: for the whole node, which one
	/// session's reach never publishes, and for an untracked session.
	pub fn level(&self, path: impl Into<Path>) -> Option<Level> {
		let inner = self.inner.as_ref()?;
		inner.registry.session_level(&path.into())
	}

	pub(crate) fn with_peer_acks(mut self, peer_acks: bool) -> Self {
		self.peer_acks = peer_acks;
		self
	}

	pub(crate) fn with_wire(mut self, wire: Option<crate::transport::Wire>) -> Self {
		self.connection_bytes = Some(wire.is_some_and(|wire| wire.counts_bytes()));
		self
	}

	/// This context with the subscriptions read through it counted in `audience`.
	pub(crate) fn with_audience(mut self, audience: Option<crate::track::Audience>) -> Self {
		self.audience = audience;
		self
	}

	pub(crate) fn control(&self, class: Message, bytes: usize, received: bool) {
		let Some(inner) = &self.inner else { return };
		let current = inner.traffic.current.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(counters) = &current.presence {
			let counters = &counters.control[class as usize];
			counters[usize::from(received)].fetch_add(bytes as u64, Ordering::Relaxed);
			counters[2 + usize::from(received)].fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Count a connection's wire counters under this context's label, following its retags.
	pub fn wire(&self, counters: crate::transport::Wire) -> Wire {
		let Some(inner) = &self.inner else {
			return Wire::default();
		};
		let Some(sources) = inner.registry.sources() else {
			return Wire::default();
		};
		inner.traffic.wired.store(counters.counts_bytes(), Ordering::Relaxed);
		let source = Arc::new(WireInner {
			session: inner.clone(),
			counters,
			last: Mutex::new(WireState::default()),
		});
		// Aggregate retags never change rows, so only full registries need a second index.
		if inner.registry.full().is_some() {
			let mut wire = inner.wire.lock().unwrap_or_else(PoisonError::into_inner);
			wire.retain(|source| source.strong_count() > 0);
			wire.push(Arc::downgrade(&source));
		}
		sources
			.lock()
			.insert(Arc::as_ptr(&source) as usize, Arc::downgrade(&source));
		Wire { inner: Some(source) }
	}

	/// The track `name` of the broadcast at the absolute `path`, if this context serves it
	/// its peer: some handle of the context holds it, and it has an open subscription or has
	/// sent payload.
	/// Always `None` for an untracked path, a disabled registry, or one not configured to
	/// keep tracks apart ([`Config::tracks`]).
	pub fn track(&self, path: &Path, name: &str) -> Option<TrackEntry> {
		let tracks = self.inner.as_ref()?.tracks.as_ref()?;
		// Upgraded under the lock but read and dropped outside it, since the last drop takes it.
		let account = {
			let tracks = tracks.lock().unwrap_or_else(PoisonError::into_inner);
			tracks.get(&TrackRef { path, name }).and_then(Weak::upgrade)
		}?;
		account.track.as_ref()?.entry()
	}

	/// The tracks this context serves its peer, in no order: each one some handle of the
	/// context still holds that has an open subscription or has sent payload.
	///
	/// A track's entry goes once the context holds no handle on it; a later subscription
	/// to the track starts its counters from zero. Always empty unless [`Config::tracks`]
	/// asked to keep tracks apart.
	pub fn tracks(&self) -> Vec<TrackEntry> {
		let Some(tracks) = self.inner.as_ref().and_then(|inner| inner.tracks.as_ref()) else {
			return Vec::new();
		};
		let accounts: Vec<Arc<Account>> = {
			let tracks = tracks.lock().unwrap_or_else(PoisonError::into_inner);
			tracks.values().filter_map(Weak::upgrade).collect()
		};
		accounts
			.iter()
			.filter_map(|account| account.track.as_ref()?.entry())
			.collect()
	}

	/// The transport the embedder named in [`SessionInfo::with_endpoint`], for logs.
	pub(crate) fn transport(&self) -> Option<&str> {
		let endpoint = self.inner.as_ref()?.endpoint.as_ref()?;
		Some(&endpoint.transport)
	}

	/// Record how a transport session under this connected context ended, shared across
	/// clones. A reconnect's later end replaces an earlier one, so the context fails only
	/// if its last session did.
	///
	/// Only a context from [`Handle::session`] has an end to classify: on one from
	/// [`Handle::request`] this records nothing.
	pub(crate) fn end(&self, err: &crate::Error) {
		let Some(inner) = &self.inner else { return };
		if !inner.connected {
			return;
		}
		inner
			.traffic
			.current
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.failure = Failure::of(err);
	}

	/// Count the session's end now rather than once its last clone drops, which a broadcast
	/// it published can delay past its close. For a context that never reconnects.
	#[cfg(feature = "_relay")]
	pub fn disconnect(&self) {
		if let Some(inner) = &self.inner {
			inner.disconnect();
		}
	}

	/// Whether the peer holds any broadcast or claim announced to this node, once that differs
	/// from `seen`. Counts what this context's origin handles accepted, in a disabled registry
	/// too; never ready on the no-op context, which counts nothing.
	#[cfg(feature = "_relay")]
	pub fn poll_publishing(&self, waiter: &kio::Waiter, seen: bool) -> std::task::Poll<bool> {
		use std::task::Poll;
		let Some(inner) = &self.inner else {
			return Poll::Pending;
		};
		let changed = inner
			.publications
			.0
			.poll(waiter, |held| match (held.get() > 0) == seen {
				true => Poll::Pending,
				false => Poll::Ready(()),
			});
		changed.map(|_| !seen)
	}

	/// Record later traffic and session presence under `(tier, label)`; a request stays counted where admitted.
	/// A new tier beyond [`Config::max_tiers`] records under the default tier.
	pub fn retag(&self, tier: Tier, label: impl Into<Path>) {
		let Some(inner) = &self.inner else { return };
		self.retag_admitted(inner.registry.tier_or_default(tier), label.into(), None, false);
	}

	/// Retag a session and update its opaque publisher identity in place.
	pub fn retag_with_publisher(&self, tier: Tier, label: impl Into<Path>, publisher: impl Into<Option<String>>) {
		let Some(inner) = &self.inner else { return };
		self.retag_admitted(
			inner.registry.tier_or_default(tier),
			label.into(),
			publisher.into(),
			true,
		);
	}

	/// Retag a revalidated session only if its new tier can be admitted.
	#[cfg(feature = "_relay")]
	pub fn try_retag(&self, tier: Tier, label: impl Into<Path>) -> bool {
		if let Some(inner) = &self.inner
			&& !inner.registry.admit_tier(&tier)
		{
			return false;
		}
		self.retag_admitted(tier, label.into(), None, false);
		true
	}

	/// Retag a revalidated session and update its opaque publisher identity in place.
	#[cfg(feature = "_relay")]
	pub fn try_retag_with_publisher(&self, tier: Tier, label: impl Into<Path>, publisher: Option<String>) -> bool {
		if let Some(inner) = &self.inner
			&& !inner.registry.admit_tier(&tier)
		{
			return false;
		}
		self.retag_admitted(tier, label.into(), publisher, true);
		true
	}

	fn retag_admitted(&self, tier: Tier, label: Path, publisher: Option<String>, update_publisher: bool) {
		let Some(inner) = &self.inner else { return };
		let mut current = inner.traffic.current.lock().unwrap_or_else(PoisonError::into_inner);
		let next_publisher = if update_publisher {
			publisher
		} else {
			current.publisher.clone()
		};
		let publisher_changed = current.publisher != next_publisher;
		if current.disconnected || (current.tier == tier && current.label == label && !publisher_changed) {
			return;
		}
		let presence = inner.registry.session_counters(&tier, &inner.root, &label);
		if let (Some(old), Some(new)) = (&current.presence, &presence)
			&& Arc::ptr_eq(old, new)
		{
			// Aggregate registries share one presence row, but excluded egress
			// still selects a tier. Refresh scopes without reopening the session.
			if current.tier != tier && !inner.registry.config.excluded_egress.is_empty() {
				current.tier = tier;
				inner.generation.fetch_add(1, Ordering::Release);
			}
			if publisher_changed {
				self.transfer_publisher(&current.publisher, &next_publisher);
				current.publisher = next_publisher;
				inner.generation.fetch_add(1, Ordering::Release);
			}
			return;
		}
		inner
			.wire
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.retain(|source| {
				let Some(source) = source.upgrade() else { return false };
				source.sample_on(&current, false)
			});
		if inner.connected
			&& let Some(presence) = &presence
		{
			presence.sessions_started.fetch_add(1, Ordering::Relaxed);
		}
		if let (Some(old), Some(new), Some(payload)) = (&current.presence, &presence, &inner.traffic.payload) {
			let (cut, sample) = old.bytes().leave(payload);
			new.bytes().join(payload, cut, sample);
		}
		if let Some(presence) = &presence {
			// Slots still held count on the new tier, but not the old tier's history.
			let mut held = inner.held.lock().unwrap_or_else(PoisonError::into_inner);
			held.retain(|(cap, live)| {
				let Some(live) = live.upgrade() else { return false };
				presence
					.peak(*cap)
					.fetch_max(live.load(Ordering::Acquire) as u64, Ordering::Relaxed);
				true
			});
		}
		if let Some(old) = std::mem::replace(&mut current.presence, presence.clone())
			&& inner.connected
		{
			// Release pairs with the readout's Acquire load of `sessions_ended`.
			old.sessions_ended.fetch_add(1, Ordering::Release);
		}
		current.tier = tier;
		current.label = label;
		if publisher_changed {
			self.transfer_publisher(&current.publisher, &next_publisher);
			current.publisher = next_publisher;
		}
		inner.generation.fetch_add(1, Ordering::Release);
	}

	/// Count `live` as what this session holds against `cap`, so a tier change carries it.
	pub(crate) fn track_held(&self, cap: Cap, live: &Arc<AtomicUsize>) {
		let Some(inner) = &self.inner else { return };
		let mut held = inner.held.lock().unwrap_or_else(PoisonError::into_inner);
		// A context reused across reconnects registers again each time: drop the gone ones.
		held.retain(|(_, live)| live.strong_count() > 0);
		held.push((cap, Arc::downgrade(live)));
	}

	/// Record that this session holds `held` of what `cap` limits, raising that peak on its
	/// tier and label.
	pub(crate) fn hold(&self, cap: Cap, held: u64) {
		let Some(inner) = &self.inner else { return };
		let current = inner.traffic.current.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(presence) = &current.presence else { return };
		presence.peak(cap).fetch_max(held, Ordering::Relaxed);
	}

	/// Count a route or claim the peer forwarded that this node refused.
	pub(crate) fn refuse_route(&self, kind: RouteRefusal) {
		self.refuse_routes(kind, 1);
	}

	/// Count `count` routes or claims the peer forwarded that this node refused.
	pub(crate) fn refuse_routes(&self, kind: RouteRefusal, count: u64) {
		if count > 0 {
			self.routes(|routes| routes.refused.add(kind, count));
		}
	}

	/// Count a change to a relay's route that the peer caused, and the broadcasts it rewrote.
	pub(crate) fn route_changed(&self, rewritten: u64) {
		self.routes(|routes| routes.changed(rewritten));
	}

	/// Count a withdrawal sent to the peer, or `received` from it.
	pub(crate) fn withdrawal(&self, kind: Withdrawal, received: bool) {
		self.routes(|routes| match received {
			true => routes.received.add(kind, 1),
			false => routes.sent.add(kind, 1),
		});
	}

	/// Count the session closing for its route layer.
	pub(crate) fn route_closed(&self, kind: RouteClose) {
		self.routes(|routes| routes.closed.add(kind, 1));
	}

	fn routes(&self, bump: impl FnOnce(&RouteCounters)) {
		let Some(inner) = &self.inner else { return };
		let current = inner.traffic.current.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(presence) = &current.presence else { return };
		bump(&presence.routes);
	}

	/// Egress (publisher / reads) scope for a broadcast path. The path is the
	/// absolute broadcast name.
	pub(crate) fn egress(&self, path: impl Into<Path>) -> Scope {
		self.scope(path, Side::Publisher)
	}

	/// Ingress (subscriber / writes) scope for a broadcast path.
	pub(crate) fn ingress(&self, path: impl Into<Path>) -> Scope {
		self.scope(path, Side::Subscriber)
	}

	fn scope(&self, path: impl Into<Path>, side: Side) -> Scope {
		let Some(inner) = &self.inner else {
			// Audience and passive activity are independent of metering.
			return Scope {
				#[cfg(feature = "_relay")]
				path: path.into(),
				#[cfg(feature = "_relay")]
				side,
				session: self.clone(),
				..Scope::default()
			};
		};
		let path = path.into();
		let resolved = inner.resolve(&path, side, &inner.account);
		Scope {
			session: self.clone(),
			tagged: Some(Box::new(Tagged {
				resolved: Mutex::new(resolved),
				arrivals: matches!(side, Side::Subscriber).then(Arrivals::default),
				track: None,
				activity_name: None,
			})),
			side,
			path,
			#[cfg(feature = "_relay")]
			incarnation: None,
			billed: false,
		}
	}

	/// Register one active egress subscription to `path` recording on `counters`.
	/// The first bumps `broadcasts_started` there.
	fn viewer_open(&self, path: &Path, counters: &Arc<TierCounters>) {
		let Some(inner) = &self.inner else { return };
		let mut viewers = inner.viewers.lock().unwrap_or_else(PoisonError::into_inner);
		let viewer = viewers.entry(path.clone()).or_insert_with(|| {
			counters.publisher.broadcasts_started.fetch_add(1, Ordering::Relaxed);
			Viewer {
				subscriptions: 0,
				counters: counters.clone(),
			}
		});
		viewer.subscriptions += 1;
		if let Some(payload) = &inner.traffic.payload {
			payload.subscriptions.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Release one active egress subscription to `path`. The last bumps
	/// `broadcasts_ended` on the counters the first opened on.
	fn viewer_close(&self, path: &Path) {
		let Some(inner) = &self.inner else { return };
		let mut viewers = inner.viewers.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(viewer) = viewers.get_mut(path) else { return };
		viewer.subscriptions -= 1;
		if let Some(payload) = &inner.traffic.payload {
			payload.subscriptions.fetch_sub(1, Ordering::Relaxed);
		}
		if viewer.subscriptions == 0
			&& let Some(viewer) = viewers.remove(path)
		{
			shrink(&mut *viewers);
			// Release pairs with the readout's Acquire load of `broadcasts_ended`.
			viewer
				.counters
				.publisher
				.broadcasts_ended
				.fetch_add(1, Ordering::Release);
		}
	}

	fn transfer_publisher(&self, old: &Option<String>, new: &Option<String>) {
		if old == new {
			return;
		}
		let Some(inner) = &self.inner else { return };
		let mut announces = inner.ingress_announces.lock().unwrap_or_else(PoisonError::into_inner);
		for announce in announces.values_mut() {
			let mut held = announce
				.counters
				.subscriber
				.held
				.lock()
				.unwrap_or_else(PoisonError::into_inner);
			held.transfer_publisher(announce.publisher.as_deref(), new.as_deref());
			announce.publisher = new.clone();
		}
	}

	fn ingress_open(&self, counters: Arc<TierCounters>) -> Option<IngressHandle> {
		let inner = self.inner.as_ref()?;
		let current = inner.traffic.current.lock().unwrap_or_else(PoisonError::into_inner);
		let publisher = current.publisher.clone();
		let id = inner.announce_ids.fetch_add(1, Ordering::Relaxed);
		let mut announces = inner.ingress_announces.lock().unwrap_or_else(PoisonError::into_inner);
		let mut held = counters.subscriber.held.lock().unwrap_or_else(PoisonError::into_inner);
		held.open_publisher(publisher.as_deref());
		drop(held);
		announces.insert(id, IngressAnnounce { counters, publisher });
		drop(current);
		Some(IngressHandle {
			session: self.clone(),
			id,
		})
	}

	fn ingress_close(&self, id: u64) {
		let Some(inner) = &self.inner else { return };
		let mut announces = inner.ingress_announces.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(announce) = announces.remove(&id) else {
			return;
		};
		let mut held = announce
			.counters
			.subscriber
			.held
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		held.close_publisher(announce.publisher.as_deref());
	}
}

struct IngressHandle {
	session: Session,
	id: u64,
}

impl Drop for IngressHandle {
	fn drop(&mut self) {
		self.session.ingress_close(self.id);
	}
}

impl SessionInner {
	/// The counters `path` records on under the current tier, tagged with the
	/// generation they were resolved at.
	fn resolve(&self, path: &Path, side: Side, account: &Arc<Account>) -> Resolved {
		let (generation, tier) = {
			let current = self.traffic.current.lock().unwrap_or_else(PoisonError::into_inner);
			(self.generation.load(Ordering::Relaxed), current.tier.clone())
		};
		let target = if let Some(counters) = self.registry.entry(path, &tier) {
			Some(Arc::new(Target::Report {
				counters,
				account: Some(account.clone()),
			}))
		} else if matches!(side, Side::Publisher) {
			let totals: Vec<_> = self
				.registry
				.config
				.excluded_egress
				.iter()
				.filter(|(prefix, selected, _)| *selected == tier && prefix.matches(path.as_str()))
				.map(|(_, _, total)| total.clone())
				.collect();
			(!totals.is_empty()).then(|| Arc::new(Target::Excluded(totals)))
		} else {
			None
		};
		Resolved { generation, target }
	}

	/// The counters for the track `name` of the broadcast at `path`, shared with every other
	/// handle this context holds on it, listed in `tracks`.
	fn carry(&self, tracks: &Arc<Tracks>, path: &Path, name: &str) -> Arc<Account> {
		let mut map = tracks.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(account) = map.get(&TrackRef { path, name }).and_then(Weak::upgrade) {
			return account;
		}
		let key = TrackKey {
			path: path.clone(),
			name: name.into(),
		};
		let account = Arc::new(Account {
			traffic: SendCell::new(self.traffic.clone()),
			track: Some(Carried {
				tracks: SendCell::new(Arc::downgrade(tracks)),
				key: key.clone(),
				subscriptions: AtomicU64::new(0),
				bytes: AtomicU64::new(0),
				frames: AtomicU64::new(0),
				groups: AtomicU64::new(0),
				datagrams: AtomicU64::new(0),
			}),
		});
		// Replaces a predecessor whose last handle is dropping, which then leaves this be.
		map.insert(key, Arc::downgrade(&account));
		account
	}
}

impl Drop for SessionInner {
	fn drop(&mut self) {
		self.disconnect();
	}
}

impl SessionInner {
	/// Count the session's end, once.
	fn disconnect(&self) {
		// Meters may outlive the session; the ended session is neither idle nor active.
		if let Some(payload) = &self.traffic.payload {
			payload.connected.store(false, Ordering::Relaxed);
		}
		let mut current = self.traffic.current.lock().unwrap_or_else(PoisonError::into_inner);
		if std::mem::replace(&mut current.disconnected, true) {
			return;
		}
		if self.connected
			&& let Some(presence) = &current.presence
		{
			// Release pairs with the readout's Acquire load of `sessions_ended`
			// (see the module-level "Snapshot atomicity" note).
			presence.sessions_ended.fetch_add(1, Ordering::Release);
			if let Some(kind) = current.failure {
				// Read failures before ended; this release also publishes its matching end.
				presence.sessions_failed.counter(kind).fetch_add(1, Ordering::Release);
				self.registry.emit(&current.label, |at| Outcome::Failed {
					at,
					reason: kind,
					endpoint: self.endpoint.clone(),
					duration_ms: self.started.elapsed().as_millis() as u64,
				});
			}
		}
	}
}

// ---------------------------------------------------------------------------
// Model-layer carriers
//
// These are what a tagged `origin::{Consumer, Producer}` threads down through the
// derived handles (broadcast -> track -> group -> frame). A tagged origin creates a
// [`Scope`] per broadcast, which resolves the per-`(path, tier)` counters again
// only after [`Session::retag`]; child handles carry a cheap [`Meter`] for the
// payload bumps, fixed to the tier the group started under.
// ---------------------------------------------------------------------------

/// An excluded meter can reach only the selected totals, never a session or track.
enum Target {
	Report {
		counters: Arc<TierCounters>,
		account: Option<Arc<Account>>,
	},
	Excluded(Vec<ExcludedEgress>),
}

impl Target {
	fn counters(&self) -> Option<&Arc<TierCounters>> {
		match self {
			Self::Report { counters, .. } => Some(counters),
			_ => None,
		}
	}

	fn account(&self) -> Option<&Arc<Account>> {
		match self {
			Self::Report { account, .. } => account.as_ref(),
			_ => None,
		}
	}
}

/// Payload bump handle carried by the group and frame model handles.
#[derive(Default)]
pub(crate) struct Meter {
	frontier: Option<(Arc<Frontier>, u64)>,
	target: Option<Arc<Target>>,
	connection_bytes: Option<bool>,
	side: Side,
	/// Set once a wire writer took over the payload counts, see [`Self::delegate`].
	delegated: bool,
	/// Set while the group this meter was handed over with has not counted yet; its first
	/// counted frame clears it. Only the handle given the group holds it: a clone never counts
	/// the group, so it counts once per handoff.
	group: bool,
}

impl Clone for Meter {
	fn clone(&self) -> Self {
		Self {
			target: self.target.clone(),
			frontier: self.frontier.clone(),
			connection_bytes: self.connection_bytes,
			side: self.side,
			delegated: self.delegated,
			group: false,
		}
	}
}

impl Meter {
	pub(crate) fn for_group(mut self, subscription: Option<&Subscription>, group: u64) -> Self {
		self.frontier = subscription
			.and_then(|sub| sub.frontier.clone())
			.map(|frontier| (frontier, group));
		self
	}

	fn counters(&self) -> Option<&Counters> {
		self.target.as_deref()?.counters().map(|c| self.side.counters(c))
	}

	/// A frame of group `group` opened at `timestamp` on a live track's `timing`: count it
	/// in `timestamp_regressions` if it falls below the newest timestamp of the group
	/// before it. Called before the group checks the frame, so a frame it refuses for
	/// going backwards still counts. A `timing` is only ever an ingress scope's, so this
	/// meter is the ingress one.
	pub(crate) fn opened(&self, timing: &Timing, group: u64, timestamp: Timestamp) {
		if timestamp.scale().is_none() {
			return;
		}
		let Some(counters) = self.counters() else {
			return;
		};
		let Some(timeliness) = timing.lock() else {
			return;
		};
		if timeliness.regressed(group, timestamp.value()) {
			counters.timestamp_regressions.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// The group accepted the frame [opened](Self::opened) at `timestamp`: it raises the
	/// newest timestamp the group after it is compared with.
	pub(crate) fn accepted(&self, timing: &Timing, group: u64, timestamp: Timestamp) {
		if timestamp.scale().is_none() || self.counters().is_none() {
			return;
		}
		if let Some(mut timeliness) = timing.lock() {
			timeliness.accepted(group, timestamp.value());
		}
	}

	/// A frame of group `group`, of `bytes` at `timestamp`, completed at `now` on a live
	/// track's `timing`: record its drift, and a stall if the broadcast's previous frame on
	/// any track completed more than [`STALL`] before. History records neither.
	pub(crate) fn completed(&self, timing: &Timing, group: u64, timestamp: Timestamp, bytes: u64, now: Instant) {
		if timestamp.scale().is_none() {
			return;
		}
		let Ok(media) = timestamp.as_micros() else {
			return;
		};
		let Some(counters) = self.counters() else {
			return;
		};
		let Some((drift, stalled)) = timing.completed(group, media, now) else {
			return;
		};
		counters.drift.record(drift, bytes);
		if stalled {
			counters.stalls.fetch_add(1, Ordering::Relaxed);
		}
	}

	fn track(&self) -> Option<&Carried> {
		self.target.as_deref()?.account()?.track.as_ref()
	}

	/// Hand the payload counts to the caller: this meter stops counting `frames`, `bytes` and
	/// its group, and the returned one counts them for a wire writer as the transport delivers
	/// them, the group with its first delivered frame ([`Delivery`]). The rest (`inflated`,
	/// `stale`) stays here.
	pub(crate) fn delegate(&mut self) -> Meter {
		self.delegated = true;
		self.group = false;
		Meter {
			delegated: false,
			..self.clone()
		}
	}

	/// This meter for a group handed over to a reader or written by a producer: the group
	/// counts with the first frame it counts.
	pub(crate) fn with_group(mut self) -> Self {
		self.group = true;
		self
	}

	/// Bump `groups` once, for a group whose first frame a wire stream delivered.
	fn group(&self) {
		if let Some(counters) = self.counters() {
			counters.groups.fetch_add(1, Ordering::Relaxed);
		}
		if let Some(track) = self.track() {
			track.groups.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Bump `frames` by `n`, and `groups` by one if these are the first of its group. A reader
	/// that counts its frames through a [`Bill`] still counts the group here, on its first read
	/// frame, since a [`Bill`] sees no group boundary.
	pub(crate) fn frames(&mut self, n: u64) {
		if n == 0 {
			return;
		}
		let group = std::mem::take(&mut self.group);
		let Some(counters) = self.counters() else {
			return;
		};
		if !self.delegated {
			counters.frames.fetch_add(n, Ordering::Relaxed);
		}
		if group {
			counters.groups.fetch_add(1, Ordering::Relaxed);
		}
		if let Some(track) = self.track() {
			if !self.delegated {
				track.frames.fetch_add(n, Ordering::Relaxed);
			}
			if group {
				track.groups.fetch_add(1, Ordering::Relaxed);
			}
		}
	}

	/// Record one datagram of `n` payload bytes, which belongs to no group.
	pub(crate) fn datagram(&self, n: u64) {
		if self.delegated {
			return;
		}
		if let Some(counters) = self.counters() {
			counters.datagrams.fetch_add(1, Ordering::Relaxed);
			counters.bytes.fetch_add(n, Ordering::Relaxed);
		}
		if let Some(track) = self.track() {
			track.datagrams.fetch_add(1, Ordering::Relaxed);
			track.bytes.fetch_add(n, Ordering::Relaxed);
		}
		self.session_bytes(n);
		self.transmitted(n);
	}

	/// Whether this meter records ordinary broadcast counters, including stale content.
	pub(crate) fn is_tracked(&self) -> bool {
		self.counters().is_some()
	}

	/// Whether a writer should follow delivery offsets for this meter.
	pub(crate) fn bills_payload(&self) -> bool {
		self.target.is_some()
	}

	/// Bump `inflated` by `n`, bytes a plain read inflated from a compressed group.
	pub(crate) fn inflated(&self, n: u64) {
		if let Some(counters) = self.counters() {
			counters.inflated.fetch_add(n, Ordering::Relaxed);
		}
	}

	/// Record content skipped before delivery by the drift budget.
	pub(crate) fn stale(&self, content: Content) {
		if let Some(counters) = self.counters() {
			counters.stale.add(content);
		}
	}

	/// Bump `bytes` by `n`, transmitted at once when this side publishes.
	pub(crate) fn bytes(&self, n: u64) {
		self.delivered(n);
		self.transmitted(n);
	}

	/// Bump `bytes` by `n` without counting them transmitted, for a [`Delivery`] that does so
	/// apart.
	fn delivered(&self, n: u64) {
		if n == 0 || self.delegated {
			return;
		}
		if let Some(Target::Excluded(totals)) = self.target.as_deref() {
			for total in totals {
				total.deliver(n);
			}
			return;
		}
		if let Some(counters) = self.counters() {
			counters.bytes.fetch_add(n, Ordering::Relaxed);
		}
		if let Some(track) = self.track() {
			track.bytes.fetch_add(n, Ordering::Relaxed);
		}
		self.session_bytes(n);
	}

	/// Count `n` payload bytes the session sent or received.
	fn session_bytes(&self, n: u64) {
		if let Some(account) = self.target.as_deref().and_then(Target::account) {
			account.traffic.record(|payload| {
				match self.side {
					Side::Publisher => &payload.sent,
					Side::Subscriber => &payload.received,
				}
				.fetch_add(n, Ordering::Relaxed);
			});
		}
	}

	/// Count `n` payload bytes this publishing session put on the wire for the first time.
	fn transmitted(&self, n: u64) {
		if n == 0 || self.delegated || !matches!(self.side, Side::Publisher) {
			return;
		}
		if let Some(account) = self.target.as_deref().and_then(Target::account)
			&& self
				.connection_bytes
				.unwrap_or_else(|| account.traffic.wired.load(Ordering::Relaxed))
		{
			account.traffic.record(|payload| {
				payload.transmitted.fetch_add(n, Ordering::Relaxed);
			});
		}
	}
}

/// The payload a wire stream carries, billed to a delegated [`Meter`] as the transport delivers
/// it, so egress never counts bytes a reset or a lost session discarded.
///
/// Offsets are the stream's. A frame's bytes count as they are delivered, the frame once its
/// last byte is, and a group with its first frame on the stream, so a group reset before its
/// first frame arrived counts nothing. Separately, the session's `transmitted_bytes` counts each
/// byte once it first went out, delivered or not.
pub(crate) struct Delivery {
	meter: Meter,
	/// The frames not yet wholly delivered, oldest first.
	runs: std::collections::VecDeque<Run>,
	/// The last write boundary, which can split a frame or its header.
	written: u64,
	/// Frames beyond the final transmitted prefix, pruned by a reset.
	discarded: Content,
	/// Whether the next frame is the first of a group.
	opens: bool,
	/// The stream offset billed through.
	through: u64,
	/// The stream offset counted as transmitted through, never behind `through`.
	sent: u64,
}

impl Delivery {
	pub(crate) fn written(&mut self, written: u64) {
		self.written = written;
	}

	pub(crate) fn new(meter: Meter) -> Self {
		Self {
			meter,
			runs: Default::default(),
			opens: true,
			discarded: Content::default(),
			written: 0,
			through: 0,
			sent: 0,
		}
	}

	/// The next frame starts another group on the stream.
	pub(crate) fn group(&mut self) {
		self.opens = true;
	}

	/// A frame whose payload is the stream's `start..start + size`, after every earlier one.
	///
	/// `queued` is whether the frame before it has yet to go out, so one packet may carry both and
	/// one acknowledgment cover them. Only then do they share a [`Run`].
	pub(crate) fn frame(&mut self, start: u64, size: u64, timestamp: Option<Timestamp>, queued: bool) {
		let end = start + size;
		let opens = std::mem::take(&mut self.opens);
		if queued
			&& let Some(run) = self.runs.back_mut()
			// An object that carries no frame has no timestamp, and never counts as dropped.
			&& run.timestamp.is_some() == timestamp.is_some()
			&& let Ok(end) = u8::try_from(end - run.first.start)
		{
			// The end fits, so the start before it does too.
			let start = (start - run.first.start) as u8;
			run.rest.push(Tiny { start, end, opens });
			if timestamp > run.timestamp {
				run.timestamp = timestamp;
			}
			return;
		}
		self.runs.push_back(Run {
			first: PendingFrame { start, end, opens },
			rest: Vec::new(),
			timestamp,
		});
	}

	/// Whether a frame ending at stream offset `end` could join the newest [`Run`].
	pub(crate) fn fits(&self, end: u64) -> bool {
		self.runs.back().is_some_and(|run| end - run.first.start <= Run::SPAN)
	}

	/// Whether the newest frame that ended by stream offset `through` shares its [`Run`] with one
	/// that ended by `after`, so an acknowledgment of `through` answers for both.
	pub(crate) fn shared(&self, after: u64, through: u64) -> bool {
		self.runs
			.iter()
			.rev()
			.find(|run| run.first.end <= through)
			.is_some_and(|run| run.first.end <= after)
	}

	/// The frames not yet wholly delivered, oldest first, with any delivered ones in the first run.
	fn frames(&self) -> impl DoubleEndedIterator<Item = PendingFrame> {
		self.runs.iter().flat_map(Run::frames)
	}

	/// Whether a frame's payload the stream took before offset `written` waits on delivery.
	pub(crate) fn waiting(&self, written: u64) -> bool {
		!self.runs.is_empty() && self.through < written
	}

	/// The stream offset billed through.
	pub(crate) fn through(&self) -> u64 {
		self.through
	}

	/// Whether a frame waiting on delivery ends after stream offset `after`, at or before `through`.
	pub(crate) fn ends_between(&self, after: u64, through: u64) -> bool {
		self.frames()
			.rev()
			.find(|frame| frame.end <= through)
			.is_some_and(|frame| frame.end > after)
	}

	/// Bill the payload before stream offset `through`, which never goes back. Delivered bytes
	/// went out, so they count as transmitted too.
	pub(crate) fn deliver(&mut self, through: u64) {
		if through <= self.through {
			return;
		}
		self.transmit(through);
		let (mut bytes, mut frames) = (0, 0);
		let mut newest: Option<Timestamp> = None;
		while let Some(run) = self.runs.front() {
			for frame in run.frames() {
				bytes += frame.payload(self.through, through);
				// An earlier delivery into this run counted the frames before it.
				if frame.end > self.through && frame.end <= through {
					frames += 1;
					if frame.opens {
						self.meter.group();
					}
				}
			}
			if run.end() > through {
				break;
			}
			if run.timestamp > newest {
				newest = run.timestamp;
			}
			self.runs.pop_front();
		}
		release(&mut self.runs);
		if let (Some((frontier, group)), Some(time)) = (&self.meter.frontier, newest) {
			frontier.ack(*group, time);
		}
		self.through = through;
		self.meter.frames(frames);
		self.meter.delivered(bytes);
	}

	/// Keep only the runs covering transmitted data. A partially sent frame keeps its original
	/// end so its last transmitted byte cannot complete it.
	pub(crate) fn after_reset(&mut self, sent: u64, acked: u64) {
		self.transmit(sent);
		self.deliver(acked.min(sent));
		while let Some(run) = self
			.runs
			.pop_back_if(|run| run.first.start >= sent && run.first.end > sent)
		{
			run.discard(self.through, self.written, &mut self.discarded);
		}
		release(&mut self.runs);
	}

	/// The records held for frames not yet delivered, and the room for them.
	#[cfg(test)]
	pub(crate) fn records(&self) -> (usize, usize) {
		(self.runs.len(), self.runs.capacity())
	}

	/// Whether stream offset `written` falls strictly within a waiting frame's payload.
	pub(crate) fn within(&self, written: u64) -> bool {
		self.frames()
			.rev()
			.find(|frame| frame.start < written)
			.is_some_and(|frame| frame.end > written)
	}

	/// Whether a frame's payload the stream took before offset `written` has yet to count as
	/// transmitted.
	pub(crate) fn untransmitted(&self, written: u64) -> bool {
		self.sent < written && self.runs.back().is_some_and(|run| run.end() > self.sent)
	}

	/// Count the session's payload before stream offset `through` as transmitted, which never
	/// goes back.
	pub(crate) fn transmit(&mut self, through: u64) {
		if through <= self.sent {
			return;
		}
		// Runs wholly transmitted stay queued for their acknowledgment; skip them.
		let first = self.runs.partition_point(|run| run.end() <= self.sent);
		let bytes: u64 = self
			.runs
			.range(first..)
			.flat_map(Run::frames)
			.take_while(|frame| frame.start < through)
			.map(|frame| frame.payload(self.sent, through))
			.sum();
		self.sent = through;
		self.meter.transmitted(bytes);
	}
}

/// Return the room a drained burst left behind, or each stream would keep its largest. Shrinking
/// to twice what remains keeps the copying linear in what was queued.
pub(crate) fn release<T>(queue: &mut std::collections::VecDeque<T>) {
	// As much as a queue first allocates, so a stream with little in flight never reallocates.
	const SPARE: usize = 4;
	if queue.capacity() > SPARE.max(queue.len() * 4) {
		queue.shrink_to(SPARE.max(queue.len() * 2));
	}
}

/// Consecutive frames few enough stream bytes apart that one packet may carry them all, so many
/// tiny frames cost memory for the bytes in flight rather than for each frame.
struct Run {
	first: PendingFrame,
	/// The frames after the first, each ending within [`Self::SPAN`] of the first's start.
	rest: Vec<Tiny>,
	/// The newest timestamp among the frames.
	timestamp: Option<Timestamp>,
}

/// A frame's payload as offsets from the start of its [`Run`].
struct Tiny {
	start: u8,
	end: u8,
	opens: bool,
}

impl Run {
	/// The most stream bytes several frames share a run over, and so the most a delivered frame
	/// can wait on the packet after its own. That is about a tenth of the 1200 bytes every QUIC
	/// path carries (RFC 9000 section 14), and leaves all but tiny frames a run of their own.
	const SPAN: u64 = 128;

	fn end(&self) -> u64 {
		self.rest
			.last()
			.map_or(self.first.end, |frame| self.first.start + u64::from(frame.end))
	}

	fn frames(&self) -> impl DoubleEndedIterator<Item = PendingFrame> {
		let start = self.first.start;
		std::iter::once(self.first).chain(self.rest.iter().map(move |frame| PendingFrame {
			start: start + u64::from(frame.start),
			end: start + u64::from(frame.end),
			opens: frame.opens,
		}))
	}

	/// Count what `written` bytes of the stream took of the frames not delivered by `acked`.
	fn discard(&self, acked: u64, written: u64, dropped: &mut Content) {
		// A status-only object carries no frame.
		if self.timestamp.is_none() {
			return;
		}
		for frame in self.frames() {
			// A partially delivered frame still counts once. Only its missing
			// suffix contributes bytes.
			if frame.end > acked && (frame.start < written || frame.end <= written) {
				dropped.bytes += frame.payload(acked, written);
				dropped.frames += 1;
			}
		}
	}
}

#[derive(Clone, Copy)]
struct PendingFrame {
	start: u64,
	end: u64,
	/// Whether it is the first of its group on the stream.
	opens: bool,
}

impl PendingFrame {
	/// Payload overlapping a stream interval, excluding the frame header.
	fn payload(&self, from: u64, through: u64) -> u64 {
		self.end.min(through).saturating_sub(self.start.max(from))
	}
}

impl Drop for Delivery {
	fn drop(&mut self) {
		// Only live subscriptions have a frontier, and each of their streams
		// carries one group. A reset observer can still finish some frames.
		if self.meter.frontier.is_some()
			&& let Some(counters) = self.meter.counters()
		{
			for run in &self.runs {
				run.discard(self.through, self.written, &mut self.discarded);
			}
			if self.discarded.frames > 0 {
				self.discarded.groups = 1;
				counters.dropped.add(self.discarded);
			}
		}
	}
}

/// The payload of a track a reader counts as it delivers it onward, rather than as it reads it.
///
/// For an in-process reader that drops some of what it reads, such as a gateway's jitter
/// buffer: what it reads and drops counts nothing. Taken from
/// [`track::Subscriber::bill`](crate::track::Subscriber::bill). Cheap to clone; the default
/// counts nothing.
#[derive(Clone, Default)]
pub struct Bill(Option<Arc<Scope>>);

impl std::fmt::Debug for Bill {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Bill")
			.field("path", &self.0.as_ref().map(|scope| &scope.path))
			.finish()
	}
}

impl Bill {
	/// Count one frame of `bytes` payload as delivered.
	pub fn deliver(&self, bytes: u64) {
		if let Some(scope) = &self.0 {
			let mut meter = scope.meter();
			meter.frames(1);
			meter.bytes(bytes);
		}
	}
}

/// A per-`(broadcast, side)` scope, carried by the broadcast and track model
/// handles. Created by a tagged origin at the broadcast handoff; hands out
/// [`Meter`]s for the payload path and RAII guards for the subscription / announce
/// lifecycle, each recording under the session's tier at the time. Cheap to clone;
/// empty (no-op) when the broadcast is untracked.
#[derive(Default)]
pub(crate) struct Scope {
	/// The owning context: its tier, and the egress viewer refcount map.
	session: Session,
	/// Per clone, so tracks sharing a broadcast never contend on the per-group path;
	/// boxed to keep every track handle small. `None` for the no-op context.
	tagged: Option<Box<Tagged>>,
	side: Side,
	/// Absolute broadcast path, used to key the viewer refcount and as the
	/// `announced_bytes` length.
	path: Path,
	/// Resolved before either track or datagram readers open. A replacement
	/// gets a new scope and cannot relabel readers on the old one.
	#[cfg(feature = "_relay")]
	incarnation: Option<Arc<crate::origin::Incarnation>>,
	/// Whether a [`Bill`] counts the payload instead, so the meters handed out count none.
	billed: bool,
}

/// A tagged [`Scope`]'s state.
struct Tagged {
	/// The counters for `(path, tier)`, re-resolved when the session changes tier.
	resolved: Mutex<Resolved>,
	/// On an ingress scope, when the broadcast last completed a live frame, shared by
	/// every clone so all its tracks count one publisher's stalls.
	arrivals: Option<Arrivals>,
	/// The track this scope carries across tier changes, if tracked separately.
	track: Option<Arc<Account>>,
	activity_name: Option<Arc<str>>,
}

/// A [`Scope`]'s counters and the session tier generation they belong to.
#[derive(Clone)]
struct Resolved {
	generation: u64,
	target: Option<Arc<Target>>,
}

impl Clone for Scope {
	fn clone(&self) -> Self {
		Self {
			session: self.session.clone(),
			tagged: self.tagged.as_ref().map(|tagged| {
				Box::new(Tagged {
					resolved: Mutex::new(tagged.resolved.lock().unwrap_or_else(PoisonError::into_inner).clone()),
					arrivals: tagged.arrivals.clone(),
					track: tagged.track.clone(),
					activity_name: tagged.activity_name.clone(),
				})
			}),
			side: self.side,
			path: self.path.clone(),
			#[cfg(feature = "_relay")]
			incarnation: self.incarnation.clone(),
			billed: self.billed,
		}
	}
}

impl Scope {
	/// Metadata readers count as viewers but never send frame payloads to acknowledge.
	pub(crate) fn metadata(&self) -> Self {
		let mut scope = self.clone();
		scope.session.peer_acks = false;
		scope
	}

	/// Whether this scope was tagged, a cheap pre-check that never resolves: an untagged
	/// scope's [`Meter`] counts nothing, but a tagged one's may count nothing either, when
	/// the registry is disabled or excludes its path, so [`Meter::is_tracked`] decides.
	pub(crate) fn is_tagged(&self) -> bool {
		self.session.inner.is_some() && self.tagged.is_some()
	}

	/// A fresh timeline for one of this broadcast's ingress tracks, held until the track
	/// stops ingesting; empty unless the scope is a tagged ingress one.
	pub(crate) fn ingest(&self) -> Ingest {
		self.tagged
			.as_ref()
			.and_then(|tagged| tagged.arrivals.clone())
			.map(|arrivals| Ingest::new(Timing::new(arrivals)))
			.unwrap_or_default()
	}

	/// The connection the subscriptions made through this scope count for, if a session's.
	pub(crate) fn audience(&self) -> Option<crate::track::Audience> {
		self.session.audience
	}

	/// The counters for the session's current tier. Skips the registry unless the
	/// tier changed since the last call, so the per-group path stays cheap.
	fn counters(&self) -> Option<Arc<TierCounters>> {
		self.resolved()?.target.as_deref()?.counters().cloned()
	}

	/// The scope's [`Resolved`], re-resolved first if the session changed tier since.
	#[inline]
	fn resolved(&self) -> Option<MutexGuard<'_, Resolved>> {
		let inner = self.session.inner.as_ref()?;
		let generation = inner.generation.load(Ordering::Acquire);
		let mut resolved = self
			.tagged
			.as_ref()?
			.resolved
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		if resolved.generation != generation {
			*resolved = inner.resolve(&self.path, self.side, self.carried().unwrap_or(&inner.account));
		}
		Some(resolved)
	}

	/// Narrow an egress scope for per-session traffic or registry activity.
	pub(crate) fn track(&self, name: &str) -> Scope {
		let mut scope = self.clone();
		let (Some(inner), Some(tagged), Side::Publisher) = (&scope.session.inner, &mut scope.tagged, scope.side) else {
			return scope;
		};
		let resolved = tagged.resolved.get_mut().unwrap_or_else(PoisonError::into_inner);
		let Some(Target::Report { counters, .. }) = resolved.target.as_deref() else {
			return scope;
		};
		tagged.activity_name = inner
			.registry
			.full()
			.is_some_and(|shared| shared.windows.is_some())
			.then(|| name.into());
		if let Some(tracks) = &inner.tracks {
			let account = inner.carry(tracks, &self.path, name);
			resolved.target = Some(Arc::new(Target::Report {
				counters: counters.clone(),
				account: Some(account.clone()),
			}));
			tagged.track = Some(account);
		}
		scope
	}

	/// The egress track [`Self::track`] narrowed this scope to.
	fn carried(&self) -> Option<&Arc<Account>> {
		self.tagged.as_ref()?.track.as_ref()
	}

	fn activity_name(&self) -> Option<&Arc<str>> {
		self.tagged.as_ref()?.activity_name.as_ref()
	}

	/// Count a demand-adding reader in per-session traffic, even while awaiting a publisher.
	pub(crate) fn read_datagrams(&self) -> Reading {
		Reading::open(self.carried())
	}

	#[cfg(feature = "_relay")]
	pub(crate) fn bind(&mut self, incarnation: &crate::origin::Incarnation) {
		if self.session.observation.is_some() {
			self.incarnation = Some(Arc::new(incarnation.clone()));
		}
	}

	#[cfg(feature = "_relay")]
	fn reader(&self) -> Option<Reader> {
		if !matches!(self.side, Side::Publisher) {
			return None;
		}
		Some(Reader {
			observation: self.session.observation.clone()?,
			stream: (self.path.clone(), self.incarnation.as_deref().cloned()),
		})
	}

	/// A datagram reader can join before the publisher accepts the track.
	pub(crate) fn datagram_activity(&self) -> Option<DatagramActivity> {
		if !matches!(self.side, Side::Publisher) {
			return None;
		}
		let counters = self.counters();
		let subscriber = counters
			.as_ref()
			.and_then(|_| self.session.inner.as_ref()?.traffic.payload.clone());
		let metered = self
			.activity_name()
			.zip(counters)
			.map(|(name, counters)| (TrackReader::new(name), counters));
		#[cfg(feature = "_relay")]
		let observed = self.reader();
		if metered.is_none() && subscriber.is_none() {
			#[cfg(feature = "_relay")]
			observed.as_ref()?;
			#[cfg(not(feature = "_relay"))]
			return None;
		}
		Some(DatagramActivity {
			subscriber,
			metered,
			#[cfg(feature = "_relay")]
			observed,
		})
	}

	/// A payload [`Meter`] for a group/frame derived from this scope.
	#[inline]
	pub(crate) fn meter(&self) -> Meter {
		Meter {
			frontier: None,
			target: self.resolved().and_then(|resolved| resolved.target.clone()),
			connection_bytes: self.session.connection_bytes,
			side: self.side,
			delegated: self.billed,
			group: false,
		}
	}

	/// Hand the payload counts of the meters this scope hands out from now on to the returned
	/// [`Bill`].
	pub(crate) fn bill(&mut self) -> Bill {
		let bill = Bill(self.is_tagged().then(|| {
			Arc::new(Self {
				billed: false,
				..self.clone()
			})
		}));
		self.billed = true;
		bill
	}

	/// Open a track-subscription guard: bumps `subscriptions_started` now and
	/// `subscriptions_ended` on drop. On the egress (publisher) side it also drives
	/// the context's viewer refcount (`broadcasts_started` / `broadcasts_ended`).
	pub(crate) fn subscribe(&self) -> Subscription {
		let counters = self.counters();
		let mut viewer = None;
		if let Some(counters) = &counters {
			self.side
				.counters(counters)
				.subscriptions_started
				.fetch_add(1, Ordering::Relaxed);
			// Viewer refcount is egress-only: `broadcasts_started` counts distinct sessions
			// watching a broadcast.
			if matches!(self.side, Side::Publisher) {
				self.session.viewer_open(&self.path, counters);
				viewer = Some((self.session.clone(), self.path.clone()));
			}
		}
		let activity = self.activity_name().and_then(|name| {
			let mut reader = TrackReader::new(name);
			reader.open(counters.as_ref()?).then_some(reader)
		});
		let frontier = counters
			.as_ref()
			.filter(|_| viewer.is_some() && self.session.peer_acks)
			.map(Frontier::open);
		Subscription {
			frontier,
			counters,
			viewer,
			activity,
			#[cfg(feature = "_relay")]
			observed: self.reader().inspect(Reader::open),
			_track: Reading::open(self.carried()),
		}
	}

	/// Bump the `fetches` counter once (a coalesced group fetch served).
	pub(crate) fn fetch(&self) {
		if let Some(counters) = self.counters() {
			self.side.counters(&counters).fetches.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Open an announce guard: bumps `announces_started` and adds the path length to
	/// `announced_bytes` now; on drop bumps `announces_ended` and adds the path
	/// length again. Used for egress announce-stream events and ingress
	/// route-transition (un)announces.
	pub(crate) fn announce(&self) -> Announce {
		let detailed = self
			.session
			.inner
			.as_ref()
			.is_some_and(|inner| inner.registry.full().is_some());
		let len = self.path.as_str().len() as u64;
		let counters = self.counters();
		let ingress = (matches!(self.side, Side::Subscriber) && detailed)
			.then(|| {
				counters
					.as_ref()
					.and_then(|counters| self.session.ingress_open(counters.clone()))
			})
			.flatten();
		if let Some(counters) = &counters {
			let counters = self.side.counters(counters);
			let mut held = detailed.then(|| counters.held.lock().unwrap_or_else(PoisonError::into_inner));
			counters.announces_started.fetch_add(1, Ordering::Relaxed);
			counters.announced_bytes.fetch_add(len, Ordering::Relaxed);
			if let Some(held) = &mut held {
				if held.count == 0 {
					// Wall time, not an instant mapped onto it: readers compare starts across
					// nodes, and a mapping drifts by any suspend or clock step since it was fixed.
					held.since = Some(kio::clock::wall());
				}
				held.count += 1;
			}
		}
		Announce {
			#[cfg(feature = "_relay")]
			_publication: match (self.side, &self.session.inner) {
				(Side::Subscriber, Some(inner)) => Some(inner.publications.open()),
				_ => None,
			},
			detailed,
			counters,
			side: self.side,
			len,
			ingress,
		}
	}
}

// A track subscription's selected activity window, if enabled.
struct TrackReader {
	name: Arc<str>,
	window: Option<windows::Admission>,
}
impl TrackReader {
	fn new(name: &Arc<str>) -> Self {
		Self {
			name: name.clone(),
			window: None,
		}
	}
	fn open(&mut self, counters: &TierCounters) -> bool {
		self.window = counters.windows.as_ref().map(|windows| windows.open(&self.name));
		self.window.is_some()
	}
	fn close(self, counters: &TierCounters) {
		if let Some(admission) = self.window {
			counters
				.windows
				.as_ref()
				.expect("selected tier")
				.close(&self.name, admission);
		}
	}
}

/// RAII guard for a track subscription (either side). See [`Scope::subscribe`].
/// [`Subscription::default`] is an empty no-op guard.
#[derive(Default)]
#[must_use = "drop the guard to record the subscription as closed"]
pub(crate) struct Subscription {
	#[cfg(feature = "_relay")]
	observed: Option<Reader>,
	pub(crate) frontier: Option<Arc<Frontier>>,
	counters: Option<Arc<TierCounters>>,
	/// `Some((session, path))` on the egress side, to release the viewer refcount. With
	/// `counters`, it also tells the side: only an egress subscription opens a viewer.
	viewer: Option<(Session, Path)>,
	/// Activity recorded at subscription time, independent of later retags.
	activity: Option<TrackReader>,
	/// Counts this among its egress track's open subscriptions.
	_track: Reading,
}

impl Drop for Subscription {
	fn drop(&mut self) {
		#[cfg(feature = "_relay")]
		if let Some(reader) = &self.observed {
			reader.close();
		}
		if let Some(frontier) = &self.frontier {
			frontier.close();
		}
		let side = match &self.viewer {
			Some((session, path)) => {
				session.viewer_close(path);
				Side::Publisher
			}
			None => Side::Subscriber,
		};
		if let Some(counters) = &self.counters {
			if let Some(reader) = self.activity.take() {
				reader.close(counters);
			}
			// Release pairs with the readout's Acquire load of `subscriptions_ended`.
			side.counters(counters)
				.subscriptions_ended
				.fetch_add(1, Ordering::Release);
		}
	}
}

/// Holds the tier until the reader leaves, even if its session changes tier.
pub(crate) struct DatagramActivity {
	subscriber: Option<Arc<PayloadCounters>>,
	metered: Option<(TrackReader, Arc<TierCounters>)>,
	#[cfg(feature = "_relay")]
	observed: Option<Reader>,
}

impl DatagramActivity {
	pub(crate) fn open(&mut self) -> bool {
		if let Some(payload) = &self.subscriber {
			payload.subscriptions.fetch_add(1, Ordering::Relaxed);
		}
		let metered = self
			.metered
			.as_mut()
			.is_some_and(|(reader, counters)| reader.open(counters));
		#[cfg(feature = "_relay")]
		if let Some(reader) = &self.observed {
			reader.open();
			return true;
		}
		metered || self.subscriber.is_some()
	}

	pub(crate) fn close(self) {
		if let Some(payload) = self.subscriber {
			payload.subscriptions.fetch_sub(1, Ordering::Relaxed);
		}
		if let Some((reader, counters)) = self.metered {
			reader.close(&counters);
		}
		#[cfg(feature = "_relay")]
		if let Some(reader) = self.observed {
			reader.close();
		}
	}
}

/// A guard counting one open subscription of an egress track, from [`Scope::subscribe`] or
/// [`Scope::read_datagrams`].
#[derive(Default)]
#[must_use = "drop the guard to record the subscription as closed"]
pub(crate) struct Reading(Option<Arc<Account>>);

impl Reading {
	/// Count one more open subscription of the track `account` carries, if it carries one.
	fn open(account: Option<&Arc<Account>>) -> Self {
		let account = account.filter(|account| account.track.is_some()).cloned();
		if let Some(track) = account.as_ref().and_then(|account| account.track.as_ref()) {
			track.subscriptions.fetch_add(1, Ordering::Relaxed);
		}
		Self(account)
	}
}

impl Drop for Reading {
	fn drop(&mut self) {
		if let Some(track) = self.0.as_ref().and_then(|account| account.track.as_ref()) {
			track.subscriptions.fetch_sub(1, Ordering::Relaxed);
		}
	}
}

/// RAII guard for one announce lifetime. See [`Scope::announce`].
#[must_use = "drop the guard to record the unannounce"]
pub(crate) struct Announce {
	/// Counts an ingress announce among its session's.
	#[cfg(feature = "_relay")]
	_publication: Option<Publication>,
	detailed: bool,
	counters: Option<Arc<TierCounters>>,
	side: Side,
	len: u64,
	ingress: Option<IngressHandle>,
}

impl Drop for Announce {
	fn drop(&mut self) {
		self.ingress.take();
		if let Some(counters) = &self.counters {
			let counters = self.side.counters(counters);
			counters.announced_bytes.fetch_add(self.len, Ordering::Relaxed);
			let mut held = self
				.detailed
				.then(|| counters.held.lock().unwrap_or_else(PoisonError::into_inner));
			if let Some(held) = &mut held {
				held.count -= 1;
				if held.count == 0 {
					held.since = None;
				}
			}
			// Release pairs with the readout's Acquire load of `announces_ended`.
			counters.announces_ended.fetch_add(1, Ordering::Release);
		}
	}
}

impl kixel_net::route::Stats for Session {
	fn announce(&self, path: &Path) -> Option<Box<dyn Send + Sync>> {
		let guard = self.egress(path.clone()).announce();
		// One that counts nowhere has no end to wait for.
		guard
			.counters
			.is_some()
			.then(|| Box::new(guard) as Box<dyn Send + Sync>)
	}

	fn withdrawal_dead(&self, received: bool) {
		self.withdrawal(Withdrawal::Dead, received);
	}

	fn route_closed(&self, reason: kixel_net::route::Close) {
		Session::route_closed(self, crate::route::close(reason));
	}

	fn refuse_path(&self, count: u64) {
		self.refuse_routes(RouteRefusal::Path, count);
	}

	fn refuse_looped(&self, count: u64) {
		self.refuse_routes(RouteRefusal::Looped, count);
	}

	fn refuse_scoped(&self, count: u64) {
		self.refuse_routes(RouteRefusal::Scope, count);
	}

	fn route_changed(&self, rewritten: u64) {
		Session::route_changed(self, rewritten);
	}
}

#[cfg(test)]
mod tests;
