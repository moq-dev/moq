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
//!   between complete frames of one publisher's broadcast, on any of its tracks. Groups a
//!   fill answers and untimed tracks are left out.
//! * `requests` ([`Presence`]): cumulative request/response admissions under the
//!   label and tier at admission. [`Handle::request`] meters their traffic
//!   without starting or ending a connected session.
//! * `sent_bytes` / `received_bytes` ([`Presence`]): cumulative payload bytes
//!   this node sent to, or received from, the sessions and requests under a
//!   label. Each session counts its own bytes, so a write touches no shared
//!   row; a readout sums them.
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
//! * `routes` ([`Presence`], [`Routes`]): what the label's lite-07 sessions did on
//!   the route layer: route changes their peers caused and the broadcasts each
//!   rewrote into the origin, DEAD and DRAIN withdrawals sent and received, refusals
//!   by reason, and sessions closed for their route layer by kind.
//! * `announces_peak` / `subscriptions_peak` ([`Presence`]): the most
//!   announcements, or subscriptions, any one session under the label held
//!   at once, to compare against what bounds them. A peak never
//!   goes down; a rollup takes the largest rather than the sum.
//!
//! Beside the counters, [`Registry::report`] gives each side the moment it began
//! holding the broadcast announced ([`Announced`]): its held announce guards last
//! rose from none, so overlapping announcements keep one start.
//!
//! Counters are strictly monotonic (only `fetch_add`); a counter going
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
//! registry on an interval keeps it bounded. A registry that is never
//! drained accumulates one entry per broadcast path ever seen; call
//! [`Registry::report`] periodically if you enable a registry without
//! attaching a publisher. [`Registry::snapshot`] never prunes.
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
//! A [`Registry`] built with excluded prefixes ([`Config::exclude`]) returns
//! empty handles (whose bumps no-op) for any path they match. The `moq-stats`
//! publisher excludes its own top-level subtree this way, breaking the feedback
//! loop where serving a stats broadcast would itself generate more stats
//! traffic. [`Config::exclude_rooted`] does the same for a subtree under each
//! session's own root, where a relay presents that root's stats.

use std::{
	collections::HashMap,
	fmt,
	sync::{
		Arc, Mutex, MutexGuard, PoisonError, Weak,
		atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence},
	},
};

use kio::Lock;
use serde::{Deserialize, Serialize};

use crate::{Path, Prefix, Prefixes, Timestamp, clock::Instant, util::SendCell};

mod outcomes;
mod routes;
mod timeliness;
pub use outcomes::{Failure, Failures, RefusalKind, Refusals};
use outcomes::{FailureCounters, RefusalCounters};
use routes::RouteCounters;
pub use routes::{RouteClose, RouteCloses, RouteRefusal, RouteRefusals, Routes, Withdrawal, Withdrawals};
use timeliness::{Arrivals, HistogramCounters};
pub use timeliness::{DRIFT_WINDOW, Histogram, STALL};
pub(crate) use timeliness::{Ingesting, Timing};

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
			timestamp_regressions,
			stalls,
		}
	}

	/// The counters and, while this side holds an announcement, when it began to, read
	/// under the lock announce guards bump their counts in, so a start is reported
	/// exactly when `announces_started > announces_ended`.
	fn readout(&self) -> (Traffic, Option<kio::clock::Wall>) {
		let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
		(self.snapshot(), held.since)
	}
}

/// Payload-volume counters for content with the same delivery outcome.
///
/// This is the nested shape used by [`Traffic::stale`]. The successfully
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
	sessions_started: AtomicU64,
	sessions_ended: AtomicU64,
	announces_peak: AtomicU64,
	subscriptions_peak: AtomicU64,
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
		}
	}

	/// Read the gauge, its connected sessions' [`Activity`] at `now`, and whether all its payload
	/// meters have ended. Ended is loaded with `Acquire` before started with `Relaxed`, the same
	/// pairing as [`Counters::snapshot`], so the readout never shows `ended > started`.
	fn snapshot(&self, now: Instant) -> (Presence, Activity, bool) {
		let sessions_failed = self.sessions_failed.snapshot();
		let sessions_ended = self.sessions_ended.load(Ordering::Acquire);
		let sessions_started = self.sessions_started.load(Ordering::Relaxed);
		let (sent_bytes, received_bytes, activity, empty) = {
			let mut bytes = self.bytes();
			let (sent, received, activity) = bytes.read(now);
			(sent, received, activity, bytes.live.is_empty())
		};
		let routes = self.routes.snapshot();
		let mut presence = Presence {
			sessions_refused: self.sessions_refused.snapshot(),
			sessions_failed,
			requests: self.requests.load(Ordering::Relaxed),
			sessions_started,
			sessions_ended,
			sent_bytes,
			received_bytes,
			announces_peak: self.announces_peak.load(Ordering::Relaxed),
			subscriptions_peak: self.subscriptions_peak.load(Ordering::Relaxed),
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
	sent: u64,
	received: u64,
	/// The sessions recording here, keyed by identity so a retag leaves in constant time,
	/// each with its counters as of when it arrived.
	live: HashMap<usize, Arrival>,
}

/// A session recording on a row, and its byte counters when it arrived there.
#[derive(Debug)]
struct Arrival {
	traffic: Arc<SessionTraffic>,
	sent: u64,
	received: u64,
	sample: Sample,
}

/// What readouts have seen of one session's payload, carried across a retag so a change of
/// row neither forgets recent activity nor misses a move made before it.
#[derive(Clone, Copy, Debug)]
struct Sample {
	/// The counters as of the last readout, to notice payload moving between readouts.
	seen: (u64, u64),
	/// The first readout that saw the counters move since the one before it.
	moved: Option<Instant>,
}

impl SessionBytes {
	/// The key a session's arrival lives under. The arrival holds the `Arc`, so no other
	/// session can reuse the address while it is here.
	fn key(traffic: &Arc<SessionTraffic>) -> usize {
		Arc::as_ptr(traffic) as usize
	}

	/// Count `traffic` here from `(sent, received)` on, continuing `sample`.
	fn join(&mut self, traffic: Arc<SessionTraffic>, (sent, received): (u64, u64), sample: Sample) {
		self.live.insert(
			Self::key(&traffic),
			Arrival {
				traffic,
				sent,
				received,
				sample,
			},
		);
	}

	/// Stop counting `traffic` here, keeping what it recorded so far, and return the
	/// counters at that cut, where a concurrent write lands on one side of the single
	/// load, with the session's sample for its next row.
	fn leave(&mut self, traffic: &Arc<SessionTraffic>) -> ((u64, u64), Sample) {
		let (sent, received) = traffic.load();
		let arrival = self
			.live
			.remove(&Self::key(traffic))
			.expect("a session is live on its current row");
		self.sent += sent - arrival.sent;
		self.received += received - arrival.received;
		((sent, received), arrival.sample)
	}

	/// The row's `(sent, received)` totals and its connected sessions' [`Activity`] at `now`.
	/// Folds in each session that no handle can write through anymore, since its count is final.
	///
	/// Every readout samples each session, so how precisely a move is dated depends on
	/// how often the registry is read, by anyone.
	fn read(&mut self, now: Instant) -> (u64, u64, Activity) {
		let Self { sent, received, live } = self;
		let (mut live_sent, mut live_received) = (0, 0);
		let mut activity = Activity::default();
		live.retain(|_, arrival| {
			// No Weak<SessionTraffic> exists, so a unique arrival cannot gain another writer.
			let ended = Arc::strong_count(&arrival.traffic) == 1;
			if ended {
				// Pair with the last writer's Arc drop before loading its final relaxed counters.
				fence(Ordering::Acquire);
			}
			let (now_sent, now_received) = arrival.traffic.load();
			let sample = &mut arrival.sample;
			if (now_sent, now_received) != sample.seen {
				sample.seen = (now_sent, now_received);
				sample.moved = Some(now);
			}
			if arrival.traffic.connected.load(Ordering::Relaxed) {
				match sample.moved {
					Some(moved) if now.saturating_duration_since(moved) < Activity::WINDOW => activity.active += 1,
					_ => activity.idle += 1,
				}
			}
			let (delta_sent, delta_received) = (now_sent - arrival.sent, now_received - arrival.received);
			if ended {
				*sent += delta_sent;
				*received += delta_received;
			} else {
				live_sent += delta_sent;
				live_received += delta_received;
			}
			!ended
		});
		(*sent + live_sent, *received + live_received, activity)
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
	/// Ingress only: the bytes of each complete frame of a live timed track, by how late
	/// it arrived against the track's best pace over the last [`DRIFT_WINDOW`] (its
	/// arrival minus its timestamp, less the lowest such offset in the window). A
	/// publisher sending each frame as it is due stays in the lowest bucket; a large frame
	/// on a constant-rate link reads late by the time it takes to arrive.
	#[serde(skip_serializing_if = "Histogram::is_empty")]
	pub drift: Histogram,
	/// Ingress only: frames of a live timed track whose timestamp falls below the newest
	/// of the group before theirs, a timeline gone backwards. Reordering within a group,
	/// as B-frames do, is not counted.
	#[serde(skip_serializing_if = "is_zero")]
	pub timestamp_regressions: u64,
	/// Ingress only: gaps longer than [`STALL`] between two complete frames of one
	/// publisher's broadcast, on any of its live timed tracks: a publisher that stopped
	/// sending. Only while one of its tracks ingests throughout: a gap while none does, as
	/// on a relay between viewers, is none. A sparse track is covered by the others it
	/// ingests beside; one ingesting alone, a lone viewer's captions say, counts each gap.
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
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
	/// Cumulative payload bytes sent by sessions under this label.
	pub sent_bytes: u64,
	/// Cumulative payload bytes received by sessions under this label.
	pub received_bytes: u64,
	/// The most broadcasts (moq-transport: namespaces) any one session has held announced
	/// to us at once.
	pub announces_peak: u64,
	/// The most subscriptions any one session has held on our broadcasts at once.
	pub subscriptions_peak: u64,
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
	/// What the label's lite-07 sessions did on the route layer.
	// Most labels never route, so an all-zero readout stays off the wire; readers default it.
	#[serde(skip_serializing_if = "Routes::is_zero")]
	pub routes: Routes,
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

	/// Fold another readout into this one. The peaks are per session, so they take the larger.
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
		self.announces_peak = self.announces_peak.max(other.announces_peak);
		self.subscriptions_peak = self.subscriptions_peak.max(other.subscriptions_peak);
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
/// split by tier and role, plus per-tier connected-session presence. One entry
/// per tier that recorded any traffic or session, keyed by the tier's label (so
/// an idle tier is simply absent). Intended for a scrape / `/metrics`-style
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

/// The per-broadcast detail [`Registry::report`] fills: one traffic entry per
/// `(broadcast, tier)` and one session entry per `(tier, root, label)`. Entries are
/// unordered. Reuse one across drains to keep its capacity.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct Report {
	/// Per-`(broadcast, tier)` traffic, both roles per entry.
	pub traffic: Vec<TrafficEntry>,
	/// Per-`(tier, root, label)` connected-session presence.
	pub sessions: Vec<SessionEntry>,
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

/// Settings for a [`Registry`]. Construct with [`Config::new`] and chain the
/// `with_*` setters, then hand it to [`Registry::new`].
///
/// Every field here is about *collection*; the publishing knobs (origin,
/// interval, node, ...) live on the `moq-stats` producer config.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// Prefixes whose broadcasts are not tracked: a path at or beneath one gets an
	/// empty handle whose bumps no-op. A publisher excludes its own stats subtree
	/// (`.stats`) this way, breaking the stats-of-stats feedback loop. Empty
	/// (the default) tracks everything.
	pub exclude: Prefixes,
	/// Prefixes matched against a path relative to the counting session's root:
	/// a path at or beneath one under that root is not tracked for that session. A
	/// relay that presents each root's stats under the root excludes that subtree
	/// this way. Empty (the default) excludes nothing.
	pub exclude_rooted: Prefixes,
}

impl Config {
	/// A config with default settings: nothing excluded.
	pub fn new() -> Self {
		Self::default()
	}

	/// Add a prefix to exclude from tracking, with its subtree. May be chained to
	/// exclude several.
	pub fn with_exclude(mut self, prefix: Prefix) -> Self {
		self.exclude.insert(prefix);
		self
	}

	/// Add a prefix to exclude under each session's root. May be chained to
	/// exclude several. See [`Self::exclude_rooted`].
	pub fn with_exclude_rooted(mut self, prefix: Prefix) -> Self {
		self.exclude_rooted.insert(prefix);
		self
	}
}

/// Counter collection registry. Cheap to clone (`Arc` inside for the shared
/// state). One instance per relay; sessions get tier-scoped handles via
/// [`Registry::tier`]. The `moq-stats` crate drains it with
/// [`Registry::report`] to publish the counters as MoQ broadcasts.
#[derive(Clone)]
pub struct Registry {
	/// Paths at or beneath these get empty handles (bumps no-op); see
	/// [`Config::exclude`].
	exclude: Prefixes,
	/// The same, relative to the counting session's root; see [`Config::exclude_rooted`].
	exclude_rooted: Prefixes,
	/// `None` for a disabled registry: bumps are dropped and nothing is tracked.
	shared: Option<Arc<Shared>>,
}

/// State shared by every clone of a [`Registry`].
struct Shared {
	/// Completed entries folded by tier before pruning. Lock before either map
	/// so a snapshot sees each entry either here or live, never both or neither.
	retired: Lock<Snapshot>,
	entries: Lock<HashMap<Path, Arc<BroadcastEntry>>>,
	/// Connected-session gauges keyed by `(tier, (root, label))`. Independent of any
	/// broadcast; surfaced on the per-tier session tracks and in the totals and
	/// presence tracks. A tier's inner map is
	/// created the first time a session records under it.
	sessions: Lock<HashMap<Tier, HashMap<SessionKey, Arc<SessionCounters>>>>,
	wire: Lock<Vec<Weak<WireInner>>>,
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
	fn new() -> Self {
		Self {
			tiers: Mutex::new(HashMap::new()),
		}
	}

	/// Get-or-create the counters for `tier` on this broadcast.
	fn tier(&self, tier: &Tier) -> Arc<TierCounters> {
		self.tiers
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entry(tier.clone())
			.or_default()
			.clone()
	}
}

/// Publisher and subscriber [`Counters`] for one `(broadcast, tier)`. The two
/// sides are named explicitly (rather than indexed by a `Role` enum) because
/// the bump-path call sites always know which side they're on at compile time.
#[derive(Default)]
struct TierCounters {
	publisher: Counters,
	subscriber: Counters,
}

impl Registry {
	/// Build an enabled registry from `config`.
	pub fn new(config: Config) -> Self {
		let Config {
			exclude,
			exclude_rooted,
		} = config;
		Self {
			exclude,
			exclude_rooted,
			shared: Some(Arc::new(Shared {
				retired: Lock::default(),
				entries: Lock::default(),
				sessions: Default::default(),
				wire: Lock::default(),
			})),
		}
	}

	/// Build a no-op registry: every handle is empty and all bumps are dropped.
	pub fn disabled() -> Self {
		Self {
			exclude: Prefixes::new(),
			exclude_rooted: Prefixes::new(),
			shared: None,
		}
	}

	/// Whether this registry collects counters.
	pub fn is_enabled(&self) -> bool {
		self.shared.is_some()
	}

	/// The shared state, panicking for a disabled registry. Tests build enabled
	/// registries so this is always present.
	#[cfg(test)]
	fn shared(&self) -> &Arc<Shared> {
		self.shared.as_ref().expect("enabled stats registry")
	}

	/// Returns a tier-scoped handle. Bumps through this handle land in the
	/// tier's counters.
	pub fn tier(&self, tier: Tier) -> Handle {
		Handle {
			stats: self.clone(),
			tier,
		}
	}

	/// Add `n` publisher-side payload bytes on `(path, tier)`. The `fuzz`
	/// module exposes this to the stats producer bench. A report drops the entry
	/// unless a guard still holds it.
	#[cfg(any(test, feature = "fuzz"))]
	#[cfg(feature = "async")]
	pub(crate) fn bump_publisher_bytes(&self, path: impl Into<Path>, tier: &Tier, n: u64) {
		let Some(entry) = self.entry(path, &Path::empty()) else {
			return;
		};
		entry.tier(tier).publisher.bytes.fetch_add(n, Ordering::Relaxed);
	}

	/// Resolve the pre-label payload meter used as the stats write benchmark's baseline.
	#[cfg(any(test, feature = "fuzz"))]
	#[cfg(feature = "async")]
	pub(crate) fn publisher_meter(&self, path: impl Into<Path>, tier: &Tier) -> Meter {
		Meter {
			counters: self.entry(path, &Path::empty()).map(|entry| entry.tier(tier)),
			traffic: None,
			side: Side::Publisher,
			delegated: false,
			group: false,
		}
	}

	/// The counters for `path`, as a session scoped to `root` counts it.
	fn entry(&self, path: impl Into<Path>, root: &Path) -> Option<Arc<BroadcastEntry>> {
		// A disabled registry never allocates state.
		let shared = self.shared.as_ref()?;
		let path: Path = path.into();
		// Skip excluded paths (our own stats broadcasts and any sibling category
		// under the same prefix) so serving a stats broadcast doesn't generate
		// more stats.
		if self.exclude.matches(path.as_str()) {
			return None;
		}
		if !self.exclude_rooted.is_empty()
			&& let Some(relative) = path.strip_prefix(root)
			&& self.exclude_rooted.matches(relative.as_str())
		{
			return None;
		}
		let mut entries = shared.entries.lock();
		Some(
			entries
				.entry(path)
				.or_insert_with(|| Arc::new(BroadcastEntry::new()))
				.clone(),
		)
	}

	/// Get-or-create the session gauge for `label` under `root` on `tier`. `None`
	/// for a disabled registry. Unlike [`Self::entry`], labels key sessions rather
	/// than broadcasts, so no cycle-breaking filter is needed.
	fn session_counters(&self, tier: &Tier, root: &Path, label: &Path) -> Option<Arc<SessionCounters>> {
		let shared = self.shared.as_ref()?;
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
		let Some(shared) = self.shared.as_ref() else {
			return Snapshot::default();
		};
		let retired = shared.retired.lock();
		let mut snap = retired.clone();
		{
			let entries = shared.entries.lock();
			for entry in entries.values() {
				let tiers = entry.tiers.lock().unwrap_or_else(PoisonError::into_inner);
				for (tier, counters) in tiers.iter() {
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
	/// every `(broadcast, tier)` traffic readout and every `(tier, root, label)`
	/// session gauge. Entries no guard references anymore are dropped after
	/// their final readout, which is marked `closed`, so a publisher draining on
	/// an interval sees the closing readout exactly once. A pruned path that
	/// sees traffic again restarts from zero; see the module docs on counter
	/// resets. Leaves the report empty for a disabled registry.
	///
	/// `now` is the drain's time, usually [`Instant::now`], which dates each
	/// session's activity window.
	pub fn report(&self, report: &mut Report, now: Instant) {
		self.collect_wire();
		report.traffic.clear();
		report.sessions.clear();
		let Some(shared) = self.shared.as_ref() else {
			return;
		};
		let mut retired = shared.retired.lock();
		// Each readout decides its prune first. Counters only the map holds can't
		// be reached by any guard (a new one needs the map lock held here), so
		// their readout is final: it is marked closed, folded into the retired
		// totals, and dropped, with no bump able to land after it.
		shared.entries.lock().retain(|path, entry| {
			let free = Arc::strong_count(entry) == 1;
			let mut tiers = entry.tiers.lock().unwrap_or_else(PoisonError::into_inner);
			tiers.retain(|tier, counters| {
				let closed = free && Arc::strong_count(counters) == 1;
				let (publisher, publisher_since) = counters.publisher.readout();
				let (subscriber, subscriber_since) = counters.subscriber.readout();
				report.traffic.push(TrafficEntry {
					path: path.clone(),
					tier: tier.clone(),
					publisher,
					subscriber,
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
			!free || !tiers.is_empty()
		});

		shared.sessions.lock().retain(|tier, labels| {
			labels.retain(|(root, label), counters| {
				// Nothing can join a row only the map holds (that needs the lock held here),
				// but a meter outliving its session still writes until its last clone drops.
				let unheld = Arc::strong_count(counters) == 1;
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
	}

	/// Sample each source once before taking the counter maps, independently of held tracks.
	fn collect_wire(&self) {
		let Some(shared) = &self.shared else { return };
		// A sourced sample makes a syscall, so sample outside the lock each new connection takes.
		// A closed source samples nothing; its entry goes once its guard drops.
		let live: Vec<_> = {
			let mut wire = shared.wire.lock();
			wire.retain(|source| source.strong_count() > 0);
			wire.iter().filter_map(Weak::upgrade).collect()
		};
		for source in live {
			source.sample(false);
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
	/// Why it was refused.
	pub reason: RefusalKind,
}

impl Refusal {
	/// A session under `label`, refused for `reason`.
	pub fn new(label: impl Into<Path>, reason: RefusalKind) -> Self {
		Self {
			label: label.into(),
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
	/// The origin root the session is scoped to, empty (the default) for none.
	/// Fixed for the session's life: a [`Session::retag`] keeps it.
	pub root: Path,
}

impl SessionInfo {
	/// A session under `label`, without a root.
	pub fn new(label: impl Into<Path>) -> Self {
		Self {
			label: label.into(),
			root: Path::empty(),
		}
	}

	/// Set the root the session is scoped to.
	pub fn with_root(mut self, root: impl Into<Path>) -> Self {
		self.root = root.into();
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
		let SessionInfo { label, root } = info;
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
		let traffic = Arc::new(SessionTraffic {
			connected: AtomicBool::new(matches!(context, Context::Session)),
			..Default::default()
		});
		if let Some(presence) = &presence {
			let sample = Sample {
				seen: (0, 0),
				moved: None,
			};
			presence.bytes().join(traffic.clone(), (0, 0), sample);
		}
		Session {
			inner: Some(SendCell::new(Arc::new(SessionInner {
				registry: self.stats.clone(),
				root,
				connected: matches!(context, Context::Session),
				current: Mutex::new(Current {
					failure: None,
					tier: self.tier.clone(),
					label,
					presence,
				}),
				traffic,
				generation: AtomicU64::new(0),
				viewers: Mutex::new(HashMap::new()),
				held: Mutex::new(Vec::new()),
				wire: Mutex::new(Vec::new()),
			}))),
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
	session: SendCell<Arc<SessionInner>>,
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
		let current = self.session.current.lock().unwrap_or_else(PoisonError::into_inner);
		self.sample_on(&current, close)
	}

	/// Current always precedes last: tier changes and a tick cannot attribute one reading twice.
	fn sample_on(&self, current: &Current, close: bool) -> bool {
		let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
		if last.closed {
			return false;
		};
		// Refresh under `last`: a source's setters are plain stores, so two samplers refreshing
		// unlocked could leave an older reading over a newer one and count the gap twice.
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
		}
	}
}

/// Which side of a [`TierCounters`] a bump lands on: publisher (egress) or
/// subscriber (ingress). `Default` is `Publisher`, chosen only so an empty
/// [`Meter`] / [`Scope`] has one; it never records because its counters are `None`.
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
	/// `None` for the no-op context (disabled registry or a `default()` handle).
	///
	/// The context and its wire counters reference each other, so every future
	/// holding a context would repeat that recursive Send proof; [`SendCell`]
	/// checks it once here.
	inner: Option<SendCell<Arc<SessionInner>>>,
}

/// Which peak a [`Session::hold`] raises.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Cap {
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	Announces,
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	Subscriptions,
}

/// The shared traffic context; its last clone closes presence only for a session.
struct SessionInner {
	/// Requests meter traffic but never open or close connected-session presence.
	connected: bool,
	registry: Registry,
	/// The origin root the session is scoped to; a retag keeps it.
	root: Path,
	/// The current tier, label, and presence gauge, swapped together by [`Session::retag`].
	current: Mutex<Current>,
	/// This session's payload bytes, shared with the meters it hands out.
	traffic: Arc<SessionTraffic>,
	/// Bumped on every tier or label change, so a [`Scope`] notices without taking a lock.
	generation: AtomicU64,
	/// Egress viewer refcount, keyed by absolute broadcast path: the first active
	/// subscription this context opens for a broadcast bumps `broadcasts_started`, the last
	/// to close bumps `broadcasts_ended` on the same counters, even across a tier change.
	viewers: Mutex<HashMap<Path, Viewer>>,
	/// What this session holds against each cap right now, so a tier change can seed the
	/// new tier's peaks with slots it still holds.
	held: Mutex<Vec<(Cap, Weak<AtomicUsize>)>>,
	/// Weak, because a wire guard retains this context until its final reading.
	wire: Mutex<Vec<Weak<WireInner>>>,
}

/// The tier and label a [`Session`] records under right now.
struct Current {
	failure: Option<Failure>,
	tier: Tier,
	label: Path,
	/// The presence gauge for `(tier, label)`, or `None` for a disabled registry.
	presence: Option<Arc<SessionCounters>>,
}

/// One session's payload bytes. Its meters write here, never to a shared row, so a
/// meter handed out before a retag still counts toward the session's current label.
#[derive(Default, Debug)]
struct SessionTraffic {
	sent: AtomicU64,
	received: AtomicU64,
	/// A connected session that has not ended: its [`Activity`] counts. Requests never set it.
	connected: AtomicBool,
}

impl SessionTraffic {
	fn load(&self) -> (u64, u64) {
		(self.sent.load(Ordering::Relaxed), self.received.load(Ordering::Relaxed))
	}
}

/// One broadcast's viewer refcount within a [`Session`].
struct Viewer {
	subscriptions: u32,
	/// The counters `broadcasts_started` bumped on, where `broadcasts_ended` lands too.
	counters: Arc<TierCounters>,
}

impl Session {
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn control(&self, class: Message, bytes: usize, received: bool) {
		let Some(inner) = &self.inner else { return };
		let current = inner.current.lock().unwrap_or_else(PoisonError::into_inner);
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
		let Some(shared) = &inner.registry.shared else {
			return Wire::default();
		};
		let source = Arc::new(WireInner {
			session: inner.clone(),
			counters,
			last: Mutex::new(WireState::default()),
		});
		{
			let mut wire = inner.wire.lock().unwrap_or_else(PoisonError::into_inner);
			wire.retain(|source| source.strong_count() > 0);
			wire.push(Arc::downgrade(&source));
		}
		shared.wire.lock().push(Arc::downgrade(&source));
		Wire { inner: Some(source) }
	}

	/// Record how a transport session under this connected context ended, shared across
	/// clones. A reconnect's later end replaces an earlier one, so the context fails only
	/// if its last session did.
	///
	/// Only a context from [`Handle::session`] has an end to classify: on one from
	/// [`Handle::request`] this records nothing.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn end(&self, err: &crate::Error) {
		let Some(inner) = &self.inner else { return };
		if !inner.connected {
			return;
		}
		inner.current.lock().unwrap_or_else(PoisonError::into_inner).failure = Failure::of(err);
	}

	/// Record later traffic and session presence under `(tier, label)`; a request stays counted where admitted.
	pub fn retag(&self, tier: Tier, label: impl Into<Path>) {
		let Some(inner) = &self.inner else { return };
		let label = label.into();
		let mut current = inner.current.lock().unwrap_or_else(PoisonError::into_inner);
		if current.tier == tier && current.label == label {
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
		let presence = inner.registry.session_counters(&tier, &inner.root, &label);
		// Bytes before the cut stay on the old row; later ones, through any meter, go to the new.
		let (cut, sample) = match &current.presence {
			Some(old) => old.bytes().leave(&inner.traffic),
			None => {
				let cut = inner.traffic.load();
				(cut, Sample { seen: cut, moved: None })
			}
		};
		if let Some(presence) = &presence {
			presence.bytes().join(inner.traffic.clone(), cut, sample);
		}
		if inner.connected
			&& let Some(presence) = &presence
		{
			presence.sessions_started.fetch_add(1, Ordering::Relaxed);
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
		inner.generation.fetch_add(1, Ordering::Release);
	}

	/// Count `live` as what this session holds against `cap`, so a tier change carries it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn track_held(&self, cap: Cap, live: &Arc<AtomicUsize>) {
		let Some(inner) = &self.inner else { return };
		let mut held = inner.held.lock().unwrap_or_else(PoisonError::into_inner);
		// A context reused across reconnects registers again each time: drop the gone ones.
		held.retain(|(_, live)| live.strong_count() > 0);
		held.push((cap, Arc::downgrade(live)));
	}

	/// Record that this session holds `held` of what `cap` limits, raising that peak on its
	/// tier and label.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn hold(&self, cap: Cap, held: u64) {
		let Some(inner) = &self.inner else { return };
		let current = inner.current.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(presence) = &current.presence else { return };
		presence.peak(cap).fetch_max(held, Ordering::Relaxed);
	}

	/// Count a route or claim the peer forwarded that this node refused.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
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
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn withdrawal(&self, kind: Withdrawal, received: bool) {
		self.routes(|routes| match received {
			true => routes.received.add(kind, 1),
			false => routes.sent.add(kind, 1),
		});
	}

	/// Count the session closing for its route layer.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn route_closed(&self, kind: RouteClose) {
		self.routes(|routes| routes.closed.add(kind, 1));
	}

	fn routes(&self, bump: impl FnOnce(&RouteCounters)) {
		let Some(inner) = &self.inner else { return };
		let current = inner.current.lock().unwrap_or_else(PoisonError::into_inner);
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
			return Scope::default();
		};
		let path = path.into();
		let resolved = inner.resolve(&path);
		Scope {
			session: self.clone(),
			tagged: Some(Box::new(Tagged {
				resolved: Mutex::new(resolved),
				arrivals: matches!(side, Side::Subscriber).then(Arrivals::default),
			})),
			side,
			path,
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
	}

	/// Release one active egress subscription to `path`. The last bumps
	/// `broadcasts_ended` on the counters the first opened on.
	fn viewer_close(&self, path: &Path) {
		let Some(inner) = &self.inner else { return };
		let mut viewers = inner.viewers.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(viewer) = viewers.get_mut(path) else { return };
		viewer.subscriptions -= 1;
		if viewer.subscriptions == 0
			&& let Some(viewer) = viewers.remove(path)
		{
			// Release pairs with the readout's Acquire load of `broadcasts_ended`.
			viewer
				.counters
				.publisher
				.broadcasts_ended
				.fetch_add(1, Ordering::Release);
		}
	}
}

impl SessionInner {
	/// The counters `path` records on under the current tier, tagged with the
	/// generation they were resolved at.
	fn resolve(&self, path: &Path) -> Resolved {
		let (generation, tier) = {
			let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
			(self.generation.load(Ordering::Relaxed), current.tier.clone())
		};
		Resolved {
			generation,
			counters: self.registry.entry(path, &self.root).map(|entry| entry.tier(&tier)),
		}
	}
}

impl Drop for SessionInner {
	fn drop(&mut self) {
		// Meters may outlive the session; the ended session is neither idle nor active.
		self.traffic.connected.store(false, Ordering::Relaxed);
		let current = self.current.get_mut().expect("stats session poisoned");
		if self.connected
			&& let Some(presence) = &current.presence
		{
			// Release pairs with the readout's Acquire load of `sessions_ended`
			// (see the module-level "Snapshot atomicity" note).
			presence.sessions_ended.fetch_add(1, Ordering::Release);
			if let Some(kind) = current.failure {
				// Read failures before ended; this release also publishes its matching end.
				presence.sessions_failed.counter(kind).fetch_add(1, Ordering::Release);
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
// payload bumps, fixed to the tier the group started under. All of them are no-ops when empty (a
// disabled registry, an excluded path, or an untagged caller), so an untagged
// handle pays nothing.
// ---------------------------------------------------------------------------

/// Payload bump handle carried by the group and frame model handles. Cheap to
/// clone (an `Option<Arc>` plus a `Side`); empty when the broadcast is untracked.
#[derive(Default)]
pub(crate) struct Meter {
	counters: Option<Arc<TierCounters>>,
	traffic: Option<Arc<SessionTraffic>>,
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
			counters: self.counters.clone(),
			traffic: self.traffic.clone(),
			side: self.side,
			delegated: self.delegated,
			group: false,
		}
	}
}

impl Meter {
	fn counters(&self) -> Option<&Counters> {
		self.counters.as_ref().map(|c| self.side.counters(c))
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
		let (Some(counters), Some(timeliness)) = (self.counters(), timing.lock()) else {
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

	/// A frame of `bytes` at `timestamp` completed at `now` on a live track's `timing`:
	/// record its drift, and a stall if the broadcast's previous frame on any track
	/// completed more than [`STALL`] before.
	pub(crate) fn completed(&self, timing: &Timing, timestamp: Timestamp, bytes: u64, now: Instant) {
		if timestamp.scale().is_none() {
			return;
		}
		let Ok(media) = timestamp.as_micros() else {
			return;
		};
		let (Some(counters), Some(mut timeliness)) = (self.counters(), timing.lock()) else {
			return;
		};
		let drift = timeliness.completed(media, now);
		drop(timeliness);
		counters.drift.record(drift, bytes);
		if timing.broadcast().is_some_and(|broadcast| broadcast.arrived(now)) {
			counters.stalls.fetch_add(1, Ordering::Relaxed);
		}
	}

	/// Hand the payload counts to the caller: this meter stops counting `frames`, `bytes` and
	/// its group, and the returned one counts them for a wire writer as the transport delivers
	/// them, the group with its first delivered frame ([`Delivery`]). The rest (`inflated`,
	/// `stale`) stays here.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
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
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn group(&self) {
		if let Some(counters) = self.counters() {
			counters.groups.fetch_add(1, Ordering::Relaxed);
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
		self.session_bytes(n);
	}

	/// Whether this meter attributes anything, i.e. the broadcast is tracked and the
	/// handle was tagged. A caller holding a count that has to land exactly once can
	/// keep it rather than drop it into an untagged meter.
	pub(crate) fn is_tracked(&self) -> bool {
		self.counters.is_some()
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

	/// Bump `bytes` by `n`.
	pub(crate) fn bytes(&self, n: u64) {
		if n == 0 || self.delegated {
			return;
		}
		if let Some(counters) = self.counters() {
			counters.bytes.fetch_add(n, Ordering::Relaxed);
		}
		self.session_bytes(n);
	}

	fn session_bytes(&self, n: u64) {
		if let Some(traffic) = &self.traffic {
			match self.side {
				Side::Publisher => &traffic.sent,
				Side::Subscriber => &traffic.received,
			}
			.fetch_add(n, Ordering::Relaxed);
		}
	}
}

/// The payload a wire stream carries, billed to a delegated [`Meter`] as the transport delivers
/// it, so egress never counts bytes a reset or a lost session discarded.
///
/// Offsets are the stream's. A frame's bytes count as they are delivered, the frame once its
/// last byte is, and a group with its first frame on the stream, so a group reset before its
/// first frame arrived counts nothing.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) struct Delivery {
	meter: Meter,
	/// Each frame not yet wholly delivered, oldest first: where its payload starts and ends,
	/// and whether it is the first of its group on this stream.
	frames: std::collections::VecDeque<(u64, u64, bool)>,
	/// Whether the next frame is the first of a group.
	opens: bool,
	/// The stream offset billed through.
	through: u64,
}

#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
impl Delivery {
	pub(crate) fn new(meter: Meter) -> Self {
		Self {
			meter,
			frames: Default::default(),
			opens: true,
			through: 0,
		}
	}

	/// The next frame starts another group on the stream.
	pub(crate) fn group(&mut self) {
		self.opens = true;
	}

	/// A frame whose payload is the stream's `start..start + size`, after every earlier one.
	pub(crate) fn frame(&mut self, start: u64, size: u64) {
		self.frames
			.push_back((start, start + size, std::mem::take(&mut self.opens)));
	}

	/// Whether a frame's payload the stream took before offset `written` waits on delivery.
	pub(crate) fn waiting(&self, written: u64) -> bool {
		!self.frames.is_empty() && self.through < written
	}

	/// The stream offset billed through.
	pub(crate) fn through(&self) -> u64 {
		self.through
	}

	/// Whether a frame waiting on delivery ends after stream offset `after`, at or before `through`.
	pub(crate) fn ends_between(&self, after: u64, through: u64) -> bool {
		self.frames
			.iter()
			.rev()
			.find(|&&(_, end, _)| end <= through)
			.is_some_and(|&(_, end, _)| end > after)
	}

	/// Bill the payload before stream offset `through`, which never goes back.
	pub(crate) fn deliver(&mut self, through: u64) {
		if through <= self.through {
			return;
		}
		let (mut bytes, mut frames) = (0, 0);
		while let Some(&(start, end, opens)) = self.frames.front() {
			bytes += end.min(through).saturating_sub(start.max(self.through));
			if end > through {
				break;
			}
			frames += 1;
			if opens {
				self.meter.group();
			}
			self.frames.pop_front();
		}
		self.through = through;
		self.meter.frames(frames);
		self.meter.bytes(bytes);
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
}

/// A [`Scope`]'s counters and the session tier generation they belong to.
#[derive(Clone)]
struct Resolved {
	generation: u64,
	/// `None` when untracked.
	counters: Option<Arc<TierCounters>>,
}

impl Clone for Scope {
	fn clone(&self) -> Self {
		Self {
			session: self.session.clone(),
			tagged: self.tagged.as_ref().map(|tagged| {
				Box::new(Tagged {
					resolved: Mutex::new(tagged.resolved.lock().unwrap_or_else(PoisonError::into_inner).clone()),
					arrivals: tagged.arrivals.clone(),
				})
			}),
			side: self.side,
			path: self.path.clone(),
			billed: self.billed,
		}
	}
}

impl Scope {
	/// Whether this scope was tagged, a cheap pre-check that never resolves: an untagged
	/// scope's [`Meter`] counts nothing, but a tagged one's may count nothing either, when
	/// the registry is disabled or excludes its path, so [`Meter::is_tracked`] decides.
	pub(crate) fn is_tagged(&self) -> bool {
		self.session.inner.is_some() && self.tagged.is_some()
	}

	/// A fresh timeline for one of this broadcast's ingress tracks, empty unless the scope
	/// is a tagged ingress one.
	pub(crate) fn timing(&self) -> Timing {
		self.tagged
			.as_ref()
			.and_then(|tagged| tagged.arrivals.clone())
			.map(Timing::new)
			.unwrap_or_default()
	}

	/// The counters for the session's current tier. Skips the registry unless the
	/// tier changed since the last call, so the per-group path stays cheap.
	fn counters(&self) -> Option<Arc<TierCounters>> {
		let inner = self.session.inner.as_ref()?;
		let generation = inner.generation.load(Ordering::Acquire);
		let mut resolved = self
			.tagged
			.as_ref()?
			.resolved
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		if resolved.generation != generation {
			*resolved = inner.resolve(&self.path);
		}
		resolved.counters.clone()
	}

	/// A payload [`Meter`] for a group/frame derived from this scope.
	pub(crate) fn meter(&self) -> Meter {
		let counters = self.counters();
		// An excluded path counts nowhere, including its session's label.
		let traffic = counters
			.as_ref()
			.and(self.session.inner.as_ref())
			.map(|inner| inner.traffic.clone());
		Meter {
			counters,
			traffic,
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
		Subscription {
			counters,
			side: self.side,
			viewer,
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
		let len = self.path.as_str().len() as u64;
		let counters = self.counters();
		if let Some(counters) = &counters {
			let counters = self.side.counters(counters);
			let mut held = counters.held.lock().unwrap_or_else(PoisonError::into_inner);
			counters.announces_started.fetch_add(1, Ordering::Relaxed);
			counters.announced_bytes.fetch_add(len, Ordering::Relaxed);
			if held.count == 0 {
				// Wall time, not an instant mapped onto it: readers compare starts across
				// nodes, and a mapping drifts by any suspend or clock step since it was fixed.
				held.since = Some(kio::clock::wall());
			}
			held.count += 1;
		}
		Announce {
			counters,
			side: self.side,
			len,
		}
	}
}

/// RAII guard for a track subscription (either side). See [`Scope::subscribe`].
/// [`Subscription::default`] is an empty no-op guard.
#[derive(Default)]
#[must_use = "drop the guard to record the subscription as closed"]
pub(crate) struct Subscription {
	counters: Option<Arc<TierCounters>>,
	side: Side,
	/// `Some((session, path))` on the egress side, to release the viewer refcount.
	viewer: Option<(Session, Path)>,
}

impl Drop for Subscription {
	fn drop(&mut self) {
		if let Some((session, path)) = &self.viewer {
			session.viewer_close(path);
		}
		if let Some(counters) = &self.counters {
			// Release pairs with the readout's Acquire load of `subscriptions_ended`.
			self.side
				.counters(counters)
				.subscriptions_ended
				.fetch_add(1, Ordering::Release);
		}
	}
}

/// RAII guard for one announce lifetime. See [`Scope::announce`].
#[must_use = "drop the guard to record the unannounce"]
pub(crate) struct Announce {
	counters: Option<Arc<TierCounters>>,
	side: Side,
	len: u64,
}

impl Drop for Announce {
	fn drop(&mut self) {
		if let Some(counters) = &self.counters {
			let counters = self.side.counters(counters);
			counters.announced_bytes.fetch_add(self.len, Ordering::Relaxed);
			let mut held = counters.held.lock().unwrap_or_else(PoisonError::into_inner);
			held.count -= 1;
			if held.count == 0 {
				held.since = None;
			}
			// Release pairs with the readout's Acquire load of `announces_ended`.
			counters.announces_ended.fetch_add(1, Ordering::Release);
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, atomic::Ordering::Relaxed};

	use super::*;

	fn counters(sent: u64, received: u64) -> crate::transport::Wire {
		let wire = crate::transport::Wire::new();
		wire.set_sent_bytes(sent);
		wire.set_received_bytes(received);
		wire
	}

	#[test]
	fn wire_deltas_follow_label_and_tier_changes() {
		let registry = test_stats();
		let old = Tier::new(crate::Path::from_static("old"));
		let new = Tier::new(crate::Path::from_static("new"));
		let session = registry
			.tier(old.clone())
			.session(SessionInfo::new(crate::Path::from_static("room")));
		let bytes = counters(10, 20);
		let _wire = session.wire(bytes.clone());
		let report = drain(&registry);
		assert_eq!(report.sessions.len(), 1);
		assert_eq!(report.sessions[0].label.as_str(), "room");
		assert_eq!(report.sessions[0].tier, old);
		assert_eq!(
			(report.sessions[0].presence.wire_tx, report.sessions[0].presence.wire_rx),
			(10, 20)
		);
		bytes.set_sent_bytes(15);
		bytes.set_received_bytes(27);
		let ms = std::time::Duration::from_millis;
		bytes.set_credit_stalls(2, ms(3));
		bytes.set_credit_held(ms(4), ms(1));
		bytes.set_lost_bytes(3);
		bytes.set_congestion_blocked(ms(6), ms(2));
		session.retag(new.clone(), crate::Path::from_static("hall"));
		bytes.set_sent_bytes(25);
		bytes.set_received_bytes(50);
		bytes.set_credit_stalls(5, ms(10));
		bytes.set_credit_held(ms(9), ms(3));
		bytes.set_lost_bytes(4);
		bytes.set_congestion_blocked(ms(11), ms(7));
		let report = drain(&registry);
		for (tier, label, expected, stalls, held, congestion) in [
			(old, "room", (15, 27), (2, 3_000), (4_000, 1_000), (3, 6_000, 2_000)),
			(new, "hall", (10, 23), (3, 7_000), (5_000, 2_000), (1, 5_000, 5_000)),
		] {
			let row = report
				.sessions
				.iter()
				.find(|row| row.tier == tier && row.label.as_str() == label)
				.unwrap();
			assert_eq!((row.presence.wire_tx, row.presence.wire_rx), expected);
			assert_eq!((row.presence.credit_stalls, row.presence.credit_stalled_us), stalls);
			let presence = &row.presence;
			assert_eq!((presence.credit_held_readers_us, presence.credit_held_evicted_us), held);
			let blocked = (presence.wire_lost, presence.cwnd_blocked_us, presence.pacing_blocked_us);
			assert_eq!(blocked, congestion);
		}
	}

	#[test]
	fn a_wire_counter_reset_never_lowers_presence() {
		let registry = test_stats();
		let session = registry
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("room")));
		let bytes = crate::transport::Wire::new();
		let _wire = session.wire(bytes.clone());
		for (reading, expected) in [((20, 30), (20, 30)), ((3, 4), (20, 30)), ((8, 10), (25, 36))] {
			bytes.set_sent_bytes(reading.0);
			bytes.set_received_bytes(reading.1);
			let report = drain(&registry);
			assert_eq!(
				(report.sessions[0].presence.wire_tx, report.sessions[0].presence.wire_rx),
				expected
			);
		}
	}

	#[test]
	fn disabled_wire_collection_reports_nothing() {
		let registry = Registry::disabled();
		let session = registry
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let wire = session.wire(counters(5, 7));
		assert!(drain(&registry).sessions.is_empty());
		drop(wire);
		assert!(drain(&registry).sessions.is_empty());
	}

	#[test]
	fn wire_guards_hold_the_session_until_the_final_reading() {
		let registry = test_stats();
		let session = registry
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("room")));
		let wire = session.wire(counters(19, 23));
		drop(session);
		assert_eq!(drain(&registry).sessions[0].presence.active(), 1);
		drop(wire);
		let report = drain(&registry);
		assert!(report.sessions[0].closed);
		assert_eq!(report.sessions[0].presence.active(), 0);
		assert_eq!(
			(report.sessions[0].presence.wire_tx, report.sessions[0].presence.wire_rx),
			(19, 23)
		);
	}

	/// A source's counts, which nothing pushes, are pulled by each report, by a retag so the
	/// old row keeps what came before it, and by the guard's drop for the final reading.
	#[test]
	fn a_wire_source_is_read_on_each_report_retag_and_close() {
		struct Kernel(Arc<std::sync::atomic::AtomicU64>);
		impl crate::transport::WireSource for Kernel {
			fn refresh(&self, wire: &crate::transport::Wire) {
				let sent = self.0.load(Relaxed);
				wire.set_sent_bytes(sent);
				wire.set_received_bytes(2 * sent);
			}
		}

		let registry = test_stats();
		let session = registry
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("old")));
		let kernel = Arc::new(std::sync::atomic::AtomicU64::new(5));
		let wire = session.wire(crate::transport::Wire::from_source(Kernel(kernel.clone())));
		let row = |report: &Report, label: &str| {
			let row = report.sessions.iter().find(|row| row.label.as_str() == label).unwrap();
			(row.presence.wire_tx, row.presence.wire_rx)
		};
		assert_eq!(row(&drain(&registry), "old"), (5, 10));
		kernel.store(9, Relaxed);
		assert_eq!(row(&drain(&registry), "old"), (9, 18));

		kernel.store(12, Relaxed);
		session.retag(Tier::default(), crate::Path::from_static("new"));
		kernel.store(20, Relaxed);
		let report = drain(&registry);
		assert_eq!(row(&report, "old"), (12, 24));
		assert_eq!(row(&report, "new"), (8, 16));

		kernel.store(21, Relaxed);
		drop(wire);
		assert_eq!(row(&drain(&registry), "new"), (9, 18));
	}

	#[test]
	fn presence_wire_fields_survive_serialization() {
		let value: Presence = serde_json::from_str(r#"{"wire_tx":71,"wire_rx":29}"#).unwrap();
		let output = serde_json::to_value(value).unwrap();
		assert_eq!(output["wire_tx"], 71);
		assert_eq!(output["wire_rx"], 29);
	}

	/// A label that never routed writes no `routes` and reads back as zeros, and one count
	/// writes the whole readout.
	#[test]
	fn presence_routes_stay_off_the_wire_until_counted() {
		let mut presence = Presence::default();
		let output = serde_json::to_value(presence).unwrap();
		assert!(output.get("routes").is_none(), "{output}");
		assert_eq!(serde_json::from_value::<Presence>(output).unwrap(), presence);

		presence.routes.closed.other = 1;
		let output = serde_json::to_value(presence).unwrap();
		assert_eq!(output["routes"]["closed"]["other"], 1);
		assert_eq!(output["routes"]["changed"], 0);
		assert_eq!(serde_json::from_value::<Presence>(output).unwrap(), presence);
	}

	/// A zero credit counter stays off the wire and reads back as zero; a nonzero one is written.
	#[test]
	fn presence_credit_counters_stay_off_the_wire_while_zero() {
		let mut presence = Presence::default();
		let output = serde_json::to_value(presence).unwrap();
		for key in [
			"credit_stalls",
			"credit_stalled_us",
			"credit_held_readers_us",
			"credit_held_evicted_us",
			"wire_lost",
			"cwnd_blocked_us",
			"pacing_blocked_us",
		] {
			assert!(output.get(key).is_none(), "{output}");
		}
		assert_eq!(serde_json::from_value::<Presence>(output).unwrap(), presence);

		presence.credit_held_evicted_us = 5;
		let output = serde_json::to_value(presence).unwrap();
		assert_eq!(output["credit_held_evicted_us"], 5);
		assert!(output.get("credit_stalls").is_none(), "{output}");
		assert_eq!(serde_json::from_value::<Presence>(output).unwrap(), presence);
	}

	#[test]
	fn outcomes_survive_clones_tier_changes_and_pruning() {
		let stats = test_stats();
		let handle = stats.tier(Tier::new(crate::Path::from_static("gateway")));
		handle.refuse(Refusal::new(crate::Path::from_static("root"), RefusalKind::Forbidden));
		let session = handle.session(SessionInfo::new(crate::Path::from_static("root")));
		let clone = session.clone();
		session.retag(
			Tier::new(crate::Path::from_static("next")),
			crate::Path::from_static("root"),
		);
		// A reconnect's later end replaces an earlier one.
		clone.end(&crate::Error::Transport("lost".into()));
		session.end(&crate::Error::IdleTimeout);
		drop(clone);
		drop(session);
		let before = stats.snapshot();
		let gateway = before
			.sessions()
			.into_iter()
			.find(|(tier, _)| tier.as_str() == "gateway")
			.unwrap()
			.1;
		assert_eq!(gateway.sessions_refused.forbidden, 1);
		assert_eq!(gateway.sessions_failed, Failures::default());
		let next = before
			.sessions()
			.into_iter()
			.find(|(tier, _)| tier.as_str() == "next")
			.unwrap()
			.1;
		assert_eq!(next.sessions_failed.idle_timeout, 1);
		assert_eq!(next.sessions_failed.transport, 0);
		assert_eq!(next.active(), 0);
		drain(&stats);
		let after = stats.snapshot();
		assert_eq!(before.sessions(), after.sessions(), "retirement keeps outcomes once");
		let disabled = Registry::disabled();
		disabled
			.tier(Tier::default())
			.refuse(Refusal::new(crate::Path::from_static("root"), RefusalKind::Refused));
		disabled
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")))
			.end(&crate::Error::Expired);
		assert!(disabled.snapshot().sessions().is_empty());
	}

	#[test]
	fn outcome_wire_fields_default_and_roundtrip_without_changing_live_count() {
		let old: Presence = serde_json::from_str(r#"{"sessions_started":4,"sessions_ended":2}"#).unwrap();
		assert_eq!(old.sessions_refused, Refusals::default());
		assert_eq!(old.sessions_failed, Failures::default());
		let mut current = old;
		current.sessions_refused.request = 3;
		current.sessions_failed.expired = 1;
		assert_eq!(current.active(), 2);
		assert_eq!(
			serde_json::from_str::<Presence>(&serde_json::to_string(&current).unwrap()).unwrap(),
			current
		);
		let mut sum = current;
		sum.add(current);
		assert_eq!(sum.sessions_refused.request, 6);
		assert_eq!(sum.sessions_failed.expired, 2);
	}

	#[test]
	fn default_tier_has_empty_label() {
		let tier = Tier::default();
		assert_eq!(tier.as_str(), "");
		assert_eq!(tier.to_string(), "");
	}

	/// Counters for `(path, tier)`, creating the tier slot if absent.
	fn tier_counters(stats: &Registry, path: &str, tier: &Tier) -> Arc<TierCounters> {
		stats
			.shared()
			.entries
			.lock()
			.get(&crate::Path::try_from(path.to_string()).unwrap())
			.expect("entry")
			.tier(tier)
	}

	/// The [`Presence`] for `(tier, label)`, or `None` if absent.
	fn session_snapshot(stats: &Registry, tier: &Tier, label: &str) -> Option<Presence> {
		stats.shared().sessions.lock().get(tier).and_then(|labels| {
			labels
				.get(&(crate::Path::empty(), crate::Path::try_from(label.to_string()).unwrap()))
				.map(|c| c.snapshot(Instant::ZERO).0)
		})
	}

	fn test_stats() -> Registry {
		Registry::new(Config::new().with_exclude(".stats".parse().unwrap()))
	}

	#[test]
	fn default_and_named_tiers_are_independent() {
		let stats = test_stats();
		let default = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let regional = stats
			.tier(Tier::new(crate::Path::from_static("region/sjc")))
			.session(SessionInfo::new(crate::Path::from_static("root")));

		default.egress(crate::Path::from_static("demo/bbb")).meter().bytes(100);
		regional.ingress(crate::Path::from_static("demo/bbb")).meter().bytes(7);

		let default_counters = tier_counters(&stats, "demo/bbb", &Tier::default());
		let regional_counters = tier_counters(&stats, "demo/bbb", &Tier::new(crate::Path::from_static("region/sjc")));
		assert_eq!(default_counters.publisher.bytes.load(Relaxed), 100);
		assert_eq!(default_counters.subscriber.bytes.load(Relaxed), 0);
		assert_eq!(regional_counters.publisher.bytes.load(Relaxed), 0);
		assert_eq!(regional_counters.subscriber.bytes.load(Relaxed), 7);
	}

	/// Each label's sessions row carries the most any one of its sessions held against each
	/// cap, which a slot released does not lower and a rollup does not sum.
	#[test]
	#[cfg(feature = "async")]
	fn sessions_report_their_peaks_against_the_caps() {
		use crate::session::Slots;

		let stats = test_stats();
		let tier = stats.tier(Tier::default());
		let (s1, s2) = (
			tier.session(SessionInfo::new(crate::Path::from_static("acme"))),
			tier.session(SessionInfo::new(crate::Path::from_static("acme"))),
		);
		let announces = Slots::new(10).with_stats(&s1, Cap::Announces);
		let subscriptions = Slots::new(10).with_stats(&s2, Cap::Subscriptions);
		let other = Slots::new(10).with_stats(&s2, Cap::Announces);

		let held: Vec<_> = (0..3).map(|_| announces.acquire().unwrap()).collect();
		drop(held);
		let _one = announces.acquire().unwrap();
		let _subs: Vec<_> = (0..5).map(|_| subscriptions.acquire().unwrap()).collect();
		let _two: Vec<_> = (0..2).map(|_| other.acquire().unwrap()).collect();

		let (_, presence) = stats
			.snapshot()
			.sessions()
			.into_iter()
			.find(|(t, _)| *t == Tier::default())
			.expect("sessions row");
		assert_eq!(presence.announces_peak, 3, "the peak of one session, not the sum");
		assert_eq!(presence.subscriptions_peak, 5);

		let json = serde_json::to_string(&presence).unwrap();
		assert_eq!(serde_json::from_str::<Presence>(&json).unwrap(), presence);
	}

	/// A session moving tiers brings the slots it still holds to the new tier's peak, but
	/// not the old tier's history.
	#[test]
	#[cfg(feature = "async")]
	fn a_tier_change_carries_the_slots_still_held() {
		use crate::session::Slots;

		let stats = test_stats();
		let session = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		let subscriptions = Slots::new(10).with_stats(&session, Cap::Subscriptions);
		let mut held: Vec<_> = (0..5).map(|_| subscriptions.acquire().unwrap()).collect();
		held.truncate(3);

		let gold = Tier::new(crate::Path::from_static("gold"));
		session.retag(gold.clone(), crate::Path::from_static("acme"));

		let peak = |tier: &Tier| {
			let (_, presence) = stats
				.snapshot()
				.sessions()
				.into_iter()
				.find(|(t, _)| t == tier)
				.expect("sessions row");
			presence.subscriptions_peak
		};
		assert_eq!(peak(&Tier::default()), 5);
		assert_eq!(peak(&gold), 3, "the new tier sees what is still held");
	}

	#[test]
	fn snapshot_rolls_up_by_tier_role_and_sessions() {
		let stats = test_stats();
		let default = stats.tier(Tier::default());
		let regional = stats.tier(Tier::new(crate::Path::from_static("region/sjc")));

		// Two default-tier sessions under one label, one regional; presence sums them.
		let s1 = default.session(SessionInfo::new(crate::Path::from_static("acme")));
		let _s2 = default.session(SessionInfo::new(crate::Path::from_static("acme")));
		let s3 = regional.session(SessionInfo::new(crate::Path::from_static("peer")));

		// Default-tier egress across two broadcasts; the snapshot sums them.
		{
			let mut m = s1.egress(crate::Path::from_static("demo/aaa")).meter();
			m.bytes(100);
			m.frames(1);
			m.group();
		}
		s1.egress(crate::Path::from_static("demo/bbb")).meter().bytes(50);
		// Regional ingress on a different tier/role stays isolated.
		s3.ingress(crate::Path::from_static("demo/aaa")).meter().bytes(7);

		let snap = stats.snapshot();

		let slot = |tier, role| {
			snap.traffic()
				.into_iter()
				.find(|(t, r, _)| *t == tier && *r == role)
				.map(|(_, _, c)| c)
				.expect("row present")
		};

		let default_publisher = slot(Tier::default(), Role::Publisher);
		assert_eq!(
			default_publisher.bytes, 150,
			"default egress bytes sum across broadcasts"
		);
		assert_eq!(default_publisher.frames, 1);
		assert_eq!(default_publisher.groups, 1);

		let regional_subscriber = slot(Tier::new(crate::Path::from_static("region/sjc")), Role::Subscriber);
		assert_eq!(regional_subscriber.bytes, 7, "regional ingress isolated by tier/role");
		assert_eq!(slot(Tier::default(), Role::Subscriber).bytes, 0);
		assert_eq!(
			slot(Tier::new(crate::Path::from_static("region/sjc")), Role::Publisher).bytes,
			0
		);

		let sessions = |tier| {
			snap.sessions()
				.into_iter()
				.find(|(t, _)| *t == tier)
				.map(|(_, s)| s)
				.expect("tier present")
		};
		let default_sessions = sessions(Tier::default());
		assert_eq!(
			default_sessions.sessions_started, 2,
			"two default-tier sessions under one label"
		);
		assert_eq!(default_sessions.sessions_ended, 0, "guards still held");
		assert_eq!(
			sessions(Tier::new(crate::Path::from_static("region/sjc"))).sessions_started,
			1
		);
	}

	fn drain(stats: &Registry) -> Report {
		let mut report = Report::default();
		stats.report(&mut report, crate::clock::Instant::now());
		report
	}

	#[test]
	fn report_reuses_capacity() {
		// A reused report is cleared, not appended to, and keeps its buffers.
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let _scopes: Vec<_> = (0..8)
			.map(|i| ctx.egress(crate::Path::new(format!("b/{i}").as_str()).unwrap()))
			.collect();

		let mut report = Report::default();
		stats.report(&mut report, crate::clock::Instant::now());
		assert_eq!(report.traffic.len(), 8);
		assert_eq!(report.sessions.len(), 1);
		let (traffic, sessions) = (report.traffic.as_ptr(), report.sessions.as_ptr());

		stats.report(&mut report, crate::clock::Instant::now());
		assert_eq!(report.traffic.len(), 8, "refilled, not appended");
		assert_eq!(report.sessions.len(), 1);
		assert_eq!(report.traffic.as_ptr(), traffic, "traffic buffer reused");
		assert_eq!(report.sessions.as_ptr(), sessions, "sessions buffer reused");
	}

	#[test]
	fn report_returns_detail_and_prunes() {
		// report() surfaces per-broadcast rows while a guard is held, keeps the
		// entry across drains while live, and prunes it on the first drain
		// after the last guard drops (returning the final values that once).
		let stats = test_stats();
		let key = crate::Path::from_static("foo/bar");
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let scope = ctx.egress(crate::Path::from_static("foo/bar"));
		let sub = scope.subscribe();
		scope.meter().bytes(42);

		let report = drain(&stats);
		let row = report
			.traffic
			.iter()
			.find(|row| row.path == key)
			.expect("live entry present");
		assert_eq!(row.publisher.bytes, 42);
		assert_eq!(row.publisher.subscriptions_started, 1);
		assert!(!row.publisher.is_idle(), "subscription guard still open");
		assert!(!row.closed, "a held entry is not final");
		assert!(
			stats.shared().entries.lock().contains_key(&key),
			"live entry kept across drains"
		);

		drop(sub);
		drop(scope);

		// The drain after the last guard drops still returns the final values,
		// then prunes the entry.
		let report = drain(&stats);
		let row = report
			.traffic
			.iter()
			.find(|row| row.path == key)
			.expect("closing values still reported once");
		assert_eq!(row.publisher.subscriptions_ended, 1);
		assert!(row.publisher.is_idle());
		assert!(row.closed, "the closing readout is marked final");
		assert!(
			!stats.shared().entries.lock().contains_key(&key),
			"fully-closed entry pruned"
		);
		assert!(drain(&stats).traffic.is_empty(), "nothing left after the prune");
	}

	#[test]
	fn report_keeps_idle_but_announced_entry() {
		// A broadcast with a live announce guard but no traffic must stay in
		// the registry indefinitely: announces_started != announces_ended means a
		// subscription could still begin at any moment.
		let stats = test_stats();
		let key = crate::Path::from_static("foo/bar");
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let scope = ctx.egress(crate::Path::from_static("foo/bar"));
		let guard = scope.announce();

		for _ in 0..3 {
			let report = drain(&stats);
			assert!(
				report.traffic.iter().any(|row| row.path == key),
				"announced-but-idle broadcast stays while the guard is held"
			);
		}

		drop(guard);
		drop(scope);
		let report = drain(&stats);
		let row = report.traffic.iter().find(|row| row.path == key).expect("final report");
		assert!(row.publisher.is_idle());
		assert!(!stats.shared().entries.lock().contains_key(&key));
	}

	#[test]
	fn report_prunes_empty_session_labels() {
		// Once the last session under a label disconnects, the label leaves the
		// registry on the drain that reports its final gauge.
		let stats = test_stats();
		let session = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("acme")));

		let report = drain(&stats);
		let row = report
			.sessions
			.iter()
			.find(|row| row.label.as_str() == "acme")
			.expect("root present");
		assert_eq!(row.presence.active(), 1);
		assert!(!row.closed);

		drop(session);
		let report = drain(&stats);
		let row = report
			.sessions
			.iter()
			.find(|row| row.label.as_str() == "acme")
			.expect("final gauge reported once");
		assert_eq!(row.presence.active(), 0);
		assert!(row.closed, "the final gauge is marked closed");
		assert!(drain(&stats).sessions.is_empty(), "root pruned after the last drain");
		assert!(session_snapshot(&stats, &Tier::default(), "acme").is_none());
	}

	#[test]
	fn control_body_totals_follow_retags_and_survive_retirement() {
		let registry = Registry::new(Default::default());
		let first = Tier::new(crate::Path::from_static("internal"));
		let second = Tier::new(crate::Path::from_static("edge"));
		let context = registry
			.tier(first.clone())
			.session(SessionInfo::new(crate::Path::from_static("")));
		context.control(Message::Announce, 17, false);
		context.retag(second.clone(), crate::Path::from_static(""));
		context.control(Message::TrackInfo, 23, true);
		let expected = vec![
			(
				second,
				Message::TrackInfo,
				Totals {
					rx: 23,
					rx_messages: 1,
					..Default::default()
				},
			),
			(
				first,
				Message::Announce,
				Totals {
					tx: 17,
					tx_messages: 1,
					..Default::default()
				},
			),
		];
		assert_eq!(registry.snapshot().control(), expected);
		drop(context);
		registry.report(&mut Report::default(), crate::clock::Instant::now());
		assert_eq!(registry.snapshot().control(), expected);
		assert_eq!(registry.snapshot().control(), expected, "scrapes do not drain totals");
	}

	#[test]
	fn snapshot_preserves_retired_counters() {
		let stats = test_stats();
		let tier = Tier::default();
		let live = stats
			.tier(tier.clone())
			.session(SessionInfo::new(crate::Path::from_static("live")));
		let scope = live.egress(crate::Path::from_static("live/video"));
		let _live_sub = scope.subscribe();
		for _ in 0..2 {
			let session = stats
				.tier(tier.clone())
				.session(SessionInfo::new(crate::Path::from_static("retired")));
			let scope = session.egress(crate::Path::from_static("retired/video"));
			let sub = scope.subscribe();
			scope.meter().bytes(100);
			drop(sub);
			drop(scope);
			drop(session);
			let before = stats.snapshot();
			drain(&stats);
			assert_eq!(stats.snapshot(), before, "pruning must not reset host counters");
		}
		let snap = stats.snapshot();
		let traffic = snap
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == Role::Publisher)
			.unwrap()
			.2;
		assert_eq!(traffic.bytes, 200);
		assert_eq!(traffic.subscriptions_started, 3);
		assert_eq!(traffic.subscriptions_ended, 2);
		let sessions = snap.sessions().into_iter().find(|(label, _)| label == &tier).unwrap().1;
		assert_eq!(sessions.sessions_started, 3);
		assert_eq!(sessions.sessions_ended, 2);
		assert_eq!(stats.shared().entries.lock().len(), 1, "retired paths are still pruned");
		assert_eq!(
			stats.shared().sessions.lock()[&tier].len(),
			1,
			"retired labels are still pruned"
		);
		let retired = stats.shared().retired.lock();
		assert_eq!(retired.traffic.len(), 1, "retain only a total per tier");
		assert_eq!(retired.sessions.len(), 1);
	}

	#[test]
	fn snapshot_and_report_transfer_counters_once() {
		let stats = test_stats();
		let worker_stats = stats.clone();
		let worker = std::thread::spawn(move || {
			for i in 0..256 {
				let path = format!("root/{i}");
				let session = worker_stats
					.tier(Tier::default())
					.session(SessionInfo::new(crate::Path::new(path.as_str()).unwrap()));
				session
					.ingress(crate::Path::new(path.as_str()).unwrap())
					.meter()
					.bytes(1);
				drop(session);
				drain(&worker_stats);
			}
		});
		let mut previous = 0;
		let mut previous_received = 0;
		while !worker.is_finished() {
			let snap = stats.snapshot();
			let received = snap.sessions().iter().map(|(_, row)| row.received_bytes).sum::<u64>();
			assert!(
				received >= previous_received,
				"retiring a session must retain its final payload bytes"
			);
			assert!(received <= 256);
			previous_received = received;
			let bytes: u64 = snap.traffic().iter().map(|(_, _, traffic)| traffic.bytes).sum();
			assert!(
				bytes >= previous,
				"retiring an entry must not double-count or lose its bytes"
			);
			assert!(bytes <= 256);
			previous = bytes;
		}
		worker.join().unwrap();
		let snap = stats.snapshot();
		assert_eq!(
			snap.traffic().iter().map(|(_, _, traffic)| traffic.bytes).sum::<u64>(),
			256
		);
		assert_eq!(snap.sessions()[0].1.sessions_started, 256);
		assert_eq!(snap.sessions()[0].1.sessions_ended, 256);
		assert_eq!(snap.sessions()[0].1.received_bytes, 256);
		assert!(stats.shared().entries.lock().is_empty());
		assert!(stats.shared().sessions.lock().is_empty());
		let retired = stats.shared().retired.lock();
		assert_eq!(retired.traffic.len(), 1);
		assert_eq!(retired.sessions.len(), 1);
	}

	#[test]
	fn paths_under_exclude_are_no_op() {
		// Our own stats broadcasts (and any sibling category under the same
		// prefix) must not feed back into the registry.
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let scope = ctx.egress(crate::Path::from_static(".stats/node/sjc"));
		scope.meter().bytes(100);
		let _guard = scope.announce();
		let _sub = scope.subscribe();
		assert!(stats.shared().entries.lock().is_empty());
	}

	#[test]
	fn disabled_stats_are_noop() {
		// A disabled registry allocates no shared state; every handle is empty
		// and bumps are dropped.
		let stats = Registry::default();
		assert!(stats.shared.is_none());
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let scope = ctx.egress(crate::Path::from_static("demo/bbb"));
		scope.meter().bytes(100);
		let _guard = scope.announce();
		let _sub = scope.subscribe();
		assert!(drain(&stats).traffic.is_empty());
		assert!(stats.snapshot().traffic().is_empty());
	}

	#[test]
	fn session_counts_by_label() {
		// session() counts connected sessions per label, independent of any
		// broadcast: open bumps `sessions_started`, drop bumps `sessions_ended`.
		let stats = test_stats();
		let ext = stats.tier(Tier::default());

		let snap = |label: &str| {
			session_snapshot(&stats, &Tier::default(), label).map(|p| (p.sessions_started, p.sessions_ended))
		};

		let a1 = ext.session(SessionInfo::new(crate::Path::from_static("acme")));
		let a2 = ext.session(SessionInfo::new(crate::Path::from_static("acme")));
		let b1 = ext.session(SessionInfo::new(crate::Path::from_static("globex")));
		assert_eq!(snap("acme"), Some((2, 0)), "two sessions under one label");
		assert_eq!(snap("globex"), Some((1, 0)), "a distinct label is counted separately");

		drop(a1);
		assert_eq!(snap("acme"), Some((2, 1)));
		drop(a2);
		drop(b1);
		assert_eq!(snap("acme"), Some((2, 2)));
		assert_eq!(snap("globex"), Some((1, 1)));
	}

	#[test]
	fn traffic_parses_with_missing_and_unknown_fields() {
		// Wire forward/backward compat: a frame entry from an older publisher
		// (missing fields) or a newer one (extra fields) must still parse.
		let old: Traffic = serde_json::from_str(r#"{"announces_started":1,"bytes":5}"#).expect("older shape parses");
		assert_eq!(old.announces_started, 1);
		assert_eq!(old.bytes, 5);
		assert_eq!(old.announced_bytes, 0, "missing fields default to zero");

		let new: Traffic = serde_json::from_str(r#"{"announces_started":1,"announces_ended":1,"future_counter":9}"#)
			.expect("newer shape parses");
		assert!(new.is_idle());
	}

	#[test]
	fn snapshot_reads_ended_before_started() {
		// Reading ended counters before their started counterparts is the
		// guarantee that a readout never shows ended > started under concurrent
		// bumps. This unit-test pins the ordering at the source level so a
		// future refactor that re-orders the loads trips the test.
		let src = include_str!("stats.rs");
		// Find the body of `impl Counters { fn snapshot(...) ... }` and
		// check the line order.
		let body_start = src.find("fn snapshot(&self) -> Traffic").expect("snapshot fn present");
		let body = &src[body_start..];
		let body = &body[..body.find("\n\t}\n").expect("snapshot fn end")];
		let ended_pos = body.find("self.announces_ended.load").expect("announces_ended load");
		let started_pos = body
			.find("self.announces_started.load")
			.expect("announces_started load");
		assert!(
			ended_pos < started_pos,
			"announces_ended must be loaded before announces_started; reversing breaks the started>=ended invariant",
		);
		let subs_ended_pos = body
			.find("self.subscriptions_ended.load")
			.expect("subscriptions_ended load");
		let subs_pos = body
			.find("self.subscriptions_started.load")
			.expect("subscriptions_started load");
		assert!(
			subs_ended_pos < subs_pos,
			"subscriptions_ended must be loaded before subscriptions_started",
		);
		let bcast_ended_pos = body.find("self.broadcasts_ended.load").expect("broadcasts_ended load");
		let bcast_pos = body
			.find("self.broadcasts_started.load")
			.expect("broadcasts_started load");
		assert!(
			bcast_ended_pos < bcast_pos,
			"broadcasts_ended must be loaded before broadcasts_started",
		);
	}

	#[test]
	fn context_presence_closes_on_last_clone() {
		// The reshaped Session context bumps `sessions_started` once at creation and
		// `sessions_ended` only when the last clone drops.
		let stats = test_stats();
		let snap = |label: &str| {
			session_snapshot(&stats, &Tier::default(), label).map(|p| (p.sessions_started, p.sessions_ended))
		};

		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		assert_eq!(snap("acme"), Some((1, 0)));

		let clone = ctx.clone();
		// A clone shares the Arc: no extra `sessions_started`, and dropping one does nothing.
		assert_eq!(snap("acme"), Some((1, 0)));
		drop(ctx);
		assert_eq!(snap("acme"), Some((1, 0)));
		drop(clone);
		assert_eq!(snap("acme"), Some((1, 1)));
	}

	#[test]
	fn retag_moves_presence() {
		let stats = test_stats();
		let gold = Tier::new(crate::Path::from_static("gold"));
		let snap = |tier: &Tier| session_snapshot(&stats, tier, "acme").map(|p| (p.sessions_started, p.sessions_ended));

		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		ctx.retag(Tier::default(), crate::Path::from_static("acme"));
		assert_eq!(snap(&Tier::default()), Some((1, 0)), "the same tier is a no-op");

		ctx.retag(gold.clone(), crate::Path::from_static("acme"));
		assert_eq!(snap(&Tier::default()), Some((1, 1)));
		assert_eq!(snap(&gold), Some((1, 0)));

		drop(ctx);
		assert_eq!(snap(&gold), Some((1, 1)), "the session closes on its current tier");
	}

	#[test]
	fn retag_moves_subsequent_traffic() {
		let stats = test_stats();
		let gold = Tier::new(crate::Path::from_static("gold"));
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		let scope = ctx.egress(crate::Path::from_static("demo/bbb"));
		let clone = scope.clone();

		let before = scope.meter();
		let sub = scope.subscribe();
		let announce = scope.announce();
		before.bytes(10);

		ctx.retag(gold.clone(), crate::Path::from_static("acme"));
		// A meter handed out earlier keeps its tier; everything after moves.
		before.bytes(1);
		scope.meter().bytes(5);
		clone.meter().bytes(7);
		let sub2 = scope.subscribe();
		scope.fetch();

		drop(sub);
		drop(sub2);
		drop(announce);

		let old = tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();
		let new = tier_counters(&stats, "demo/bbb", &gold).publisher.snapshot();
		let old_presence = session_snapshot(&stats, &Tier::default(), "acme").unwrap();
		let new_presence = session_snapshot(&stats, &gold, "acme").unwrap();
		assert_eq!(old_presence.sent_bytes, 10);
		assert_eq!(new_presence.sent_bytes, 13, "a retained meter follows the retag");
		assert_eq!(old.bytes, 11);
		assert_eq!(new.bytes, 12);
		assert_eq!((old.fetches, new.fetches), (0, 1));

		// Each guard closes on the tier it opened on, so neither tier leaks a gauge.
		assert_eq!((old.subscriptions_started, old.subscriptions_ended), (1, 1));
		assert_eq!((new.subscriptions_started, new.subscriptions_ended), (1, 1));
		assert_eq!((old.announces_started, old.announces_ended), (1, 1));
		// The viewer opened on the old tier and closes there, even though the
		// session's last subscription was opened under the new one.
		assert_eq!((old.broadcasts_started, old.broadcasts_ended), (1, 1));
		assert_eq!((new.broadcasts_started, new.broadcasts_ended), (0, 0));
		assert!(old.is_idle() && new.is_idle());
	}

	#[test]
	fn retag_moves_presence_between_labels_on_one_tier() {
		let stats = test_stats();
		let tier = Tier::default();
		let session = stats
			.tier(tier.clone())
			.session(SessionInfo::new(crate::Path::from_static("project/root")));
		session
			.egress(crate::Path::from_static("project/live"))
			.meter()
			.bytes(5);

		session.retag(tier.clone(), crate::Path::from_static("project/key/123"));
		session
			.egress(crate::Path::from_static("project/live"))
			.meter()
			.bytes(7);

		let root = session_snapshot(&stats, &tier, "project/root").unwrap();
		let key = session_snapshot(&stats, &tier, "project/key/123").unwrap();
		assert_eq!((root.sessions_started, root.sessions_ended, root.sent_bytes), (1, 1, 5));
		assert_eq!((key.sessions_started, key.sessions_ended, key.sent_bytes), (1, 0, 7));
	}

	/// A rooted exclusion skips the subtree under the counting session's own root
	/// and no other, and a session's rows stay under its root across a retag.
	#[test]
	fn rooted_exclusion_follows_the_session_root() {
		let stats = Registry::new(Config::new().with_exclude_rooted(".stats".parse().unwrap()));
		let tier = Tier::default();
		let path = crate::Path::from_static;
		let rooted = stats
			.tier(tier.clone())
			.session(SessionInfo::new(path("x")).with_root(path("a")));
		let unrooted = stats.tier(tier.clone()).session(SessionInfo::new(path("x")));
		rooted.egress(path("a/.stats/node")).meter().bytes(1);
		rooted.egress(path("a/b/.stats/node")).meter().bytes(2);
		unrooted.egress(path(".stats/node")).meter().bytes(4);
		unrooted.egress(path("a/.stats/node")).meter().bytes(8);
		rooted.retag(tier.clone(), path("y"));
		rooted.egress(path("a/live")).meter().bytes(16);

		let mut report = Report::default();
		stats.report(&mut report, Instant::now());
		let mut traffic: Vec<_> = report
			.traffic
			.iter()
			.map(|row| (row.path.as_str(), row.publisher.bytes))
			.collect();
		traffic.sort();
		assert_eq!(traffic, [("a/.stats/node", 8), ("a/b/.stats/node", 2), ("a/live", 16)]);
		let mut sessions: Vec<_> = report
			.sessions
			.iter()
			.map(|row| (row.root.as_str(), row.label.as_str(), row.presence.sent_bytes))
			.collect();
		sessions.sort();
		assert_eq!(sessions, [("", "x", 8), ("a", "x", 2), ("a", "y", 16)]);
	}

	#[test]
	fn retag_back_counts_bytes_once() {
		let stats = test_stats();
		let tier = Tier::default();
		let session = stats
			.tier(tier.clone())
			.session(SessionInfo::new(crate::Path::from_static("a")));
		let meter = session.ingress(crate::Path::from_static("a/live")).meter();
		meter.bytes(1);
		session.retag(tier.clone(), crate::Path::from_static("b"));
		meter.bytes(2);
		session.retag(tier.clone(), crate::Path::from_static("a"));
		meter.bytes(4);

		let received = |label| session_snapshot(&stats, &tier, label).unwrap().received_bytes;
		assert_eq!((received("a"), received("b")), (5, 2));
	}

	#[test]
	fn session_bytes_outlive_the_session() {
		let stats = test_stats();
		let tier = Tier::default();
		let session = stats
			.tier(tier.clone())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		let meter = session.egress(crate::Path::from_static("acme/live")).meter();
		meter.bytes(3);
		drop(session);

		let mut report = Report::default();
		stats.report(&mut report, crate::clock::Instant::now());
		assert!(!report.sessions[0].closed, "a live meter keeps its label's row open");
		meter.datagram(4);
		drop(meter);

		stats.report(&mut report, crate::clock::Instant::now());
		assert_eq!(report.sessions[0].presence.sent_bytes, 7);
		assert!(report.sessions[0].closed);
		assert_eq!(
			stats.snapshot().sessions[&tier].sent_bytes,
			7,
			"retired totals keep the bytes"
		);
	}

	#[test]
	fn activity_follows_recent_payload() {
		let stats = test_stats();
		let tier = Tier::default();
		let at = |secs| Instant::ZERO.saturating_add(std::time::Duration::from_secs(secs));
		let activity = |secs| stats.snapshot_at(at(secs)).activity[&tier];
		let both = |idle, active| Activity { idle, active };

		let quiet = stats
			.tier(tier.clone())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		let busy = stats
			.tier(tier.clone())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		let _request = stats
			.tier(tier.clone())
			.request(SessionInfo::new(crate::Path::from_static("acme")));
		let meter = busy.egress(crate::Path::from_static("acme/live")).meter();
		let _held = quiet.ingress(crate::Path::from_static("acme/other")).meter();
		assert_eq!(
			activity(0),
			both(2, 0),
			"connecting moves no payload; requests never count"
		);

		meter.bytes(1);
		assert_eq!(activity(1), both(1, 1));
		assert_eq!(
			activity(10),
			both(1, 1),
			"still within the window of the readout that saw it"
		);
		assert_eq!(activity(11), both(2, 0), "the window ends");

		meter.bytes(1);
		busy.retag(tier.clone(), crate::Path::from_static("other"));
		assert_eq!(activity(12), both(1, 1), "a move before a retag is still seen after it");
		busy.retag(tier.clone(), crate::Path::from_static("acme"));
		assert_eq!(activity(13), both(1, 1), "a retag keeps recent activity");

		meter.datagram(1);
		drop(busy);
		assert_eq!(
			activity(14),
			both(1, 0),
			"an ended session is neither, even with a live meter"
		);

		drop((quiet, _held, _request, meter));
		stats.report(&mut Report::default(), at(15));
		assert_eq!(activity(15), both(0, 0), "a pruned tier still reports zero");
	}

	#[test]
	fn excluded_paths_skip_session_bytes() {
		let stats = test_stats();
		let tier = Tier::default();
		let session = stats
			.tier(tier.clone())
			.session(SessionInfo::new(crate::Path::from_static("acme")));
		session.egress(crate::Path::from_static(".stats/node")).meter().bytes(9);
		assert_eq!(session_snapshot(&stats, &tier, "acme").unwrap().sent_bytes, 0);
	}

	#[test]
	fn meter_bumps_the_right_side() {
		// A payload meter records on its own side only.
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));

		let mut egress = ctx.egress(crate::Path::from_static("demo/bbb")).meter();
		egress.group();
		egress.frames(3);
		egress.bytes(100);

		let mut ingress = ctx.ingress(crate::Path::from_static("demo/bbb")).meter();
		ingress.group();
		ingress.frames(1);
		ingress.bytes(7);

		let counters = tier_counters(&stats, "demo/bbb", &Tier::default());
		let pub_ = counters.publisher.snapshot();
		let sub = counters.subscriber.snapshot();
		assert_eq!((pub_.groups, pub_.frames, pub_.bytes), (1, 3, 100));
		assert_eq!((sub.groups, sub.frames, sub.bytes), (1, 1, 7));
	}

	#[test]
	fn egress_subscribe_drives_subscriptions_and_viewers() {
		// An egress subscription bumps `subscriptions_started` and, being the context's first
		// for the broadcast, `broadcasts_started`. Dropping closes both.
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let raw = || tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();

		let scope = ctx.egress(crate::Path::from_static("demo/bbb"));
		let s1 = scope.subscribe();
		let s2 = scope.subscribe();
		let r = raw();
		assert_eq!(r.subscriptions_started, 2, "two track subs");
		assert_eq!(r.broadcasts_started, 1, "one context => one viewer");
		assert_eq!(r.broadcasts_ended, 0);

		drop(s1);
		assert_eq!(raw().broadcasts_ended, 0, "context still has a sub open");
		drop(s2);
		let r = raw();
		assert_eq!(r.subscriptions_ended, 2);
		assert_eq!(r.broadcasts_ended, 1, "last sub closed => one broadcasts_ended");
	}

	#[test]
	fn distinct_contexts_are_distinct_viewers() {
		// Two contexts (sessions) subscribing to the same broadcast are two viewers.
		let stats = test_stats();
		let raw = || tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();

		let v1 = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("a")))
			.egress(crate::Path::from_static("demo/bbb"))
			.subscribe();
		assert_eq!(raw().broadcasts_started, 1);
		let v2 = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("b")))
			.egress(crate::Path::from_static("demo/bbb"))
			.subscribe();
		assert_eq!(raw().broadcasts_started, 2, "two distinct contexts => two viewers");

		drop(v1);
		assert_eq!(raw().active_broadcasts(), 1);
		drop(v2);
		assert_eq!(raw().broadcasts_ended, 2);
	}

	#[test]
	fn ingress_subscription_has_no_viewer() {
		// An ingress (producer-lifetime) subscription bumps subscriptions but never
		// the viewer refcount, which is egress-only.
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let guard = ctx.ingress(crate::Path::from_static("demo/bbb")).subscribe();
		let sub = tier_counters(&stats, "demo/bbb", &Tier::default())
			.subscriber
			.snapshot();
		assert_eq!(sub.subscriptions_started, 1);
		assert_eq!(sub.broadcasts_started, 0, "ingress has no viewer refcount");
		drop(guard);
		assert_eq!(
			tier_counters(&stats, "demo/bbb", &Tier::default())
				.subscriber
				.snapshot()
				.subscriptions_ended,
			1
		);
	}

	#[test]
	fn request_admission_survives_clones_retiering_and_retirement_without_presence() {
		let stats = test_stats();
		let request = stats
			.tier(Tier::new(crate::Path::from_static("old")))
			.request(SessionInfo::new(crate::Path::from_static("root")));
		let clone = request.clone();
		request.egress(crate::Path::from_static("root/video")).meter().bytes(7);
		request.retag(
			Tier::new(crate::Path::from_static("new")),
			crate::Path::from_static("root"),
		);
		clone.egress(crate::Path::from_static("root/video")).meter().bytes(11);
		drop(request);
		drop(clone);
		let mut report = Report::default();
		stats.report(&mut report, crate::clock::Instant::now());
		for (label, requests, bytes) in [("old", 1, 7), ("new", 0, 11)] {
			let tier = Tier::new(crate::Path::new(label).unwrap());
			let presence = report.sessions.iter().find(|entry| entry.tier == tier).unwrap();
			assert_eq!(presence.presence.requests, requests);
			assert_eq!(presence.presence.active(), 0);
			assert_eq!(
				(presence.presence.sessions_started, presence.presence.sessions_ended),
				(0, 0)
			);
			assert!(presence.closed);
			assert_eq!(
				report
					.traffic
					.iter()
					.find(|entry| entry.tier == tier)
					.unwrap()
					.publisher
					.bytes,
				bytes
			);
		}
		stats.report(&mut report, crate::clock::Instant::now());
		assert!(report.sessions.is_empty());
		let totals = stats.snapshot().sessions();
		assert_eq!(totals.iter().map(|(_, p)| p.requests).sum::<u64>(), 1);
	}

	#[test]
	fn request_counter_is_additive_and_compatible_with_old_frames() {
		let old: Presence = serde_json::from_str(r#"{"sessions_started":2,"sessions_ended":1}"#).unwrap();
		assert_eq!(old.requests, 0);
		let mut requests = Presence {
			requests: 3,
			..Default::default()
		};
		requests.add(old);
		assert_eq!(
			serde_json::from_str::<Presence>(&serde_json::to_string(&requests).unwrap()).unwrap(),
			requests
		);
		assert_eq!(
			(requests.requests, requests.sessions_started, requests.sessions_ended),
			(3, 2, 1)
		);
		assert!(serde_json::from_str::<Presence>(r#"{"requests":null}"#).is_err());
	}

	#[test]
	fn fetch_counts_separately_from_subscriptions() {
		// A fetch bumps `fetches`, not `subscriptions_started` or the viewer refcount.
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let scope = ctx.egress(crate::Path::from_static("demo/bbb"));
		scope.fetch();
		scope.fetch();
		let r = tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();
		assert_eq!(r.fetches, 2);
		assert_eq!(r.subscriptions_started, 0);
		assert_eq!(r.broadcasts_started, 0);
	}

	#[test]
	fn announce_guard_records_bytes_on_open_and_close() {
		// The announce guard bumps `announces_started` + the path length on open, and
		// `announces_ended` + the path length again on drop.
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let path_len = "demo/bbb".len() as u64;

		let guard = ctx.egress(crate::Path::from_static("demo/bbb")).announce();
		let r = tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();
		assert_eq!(r.announces_started, 1);
		assert_eq!(r.announces_ended, 0);
		assert_eq!(r.announced_bytes, path_len);

		drop(guard);
		let r = tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();
		assert_eq!(r.announces_ended, 1);
		assert_eq!(
			r.announced_bytes,
			path_len * 2,
			"path length recorded on open and close"
		);
	}

	#[kio::test]
	async fn announced_holds_the_start_while_any_guard_does() {
		let stats = test_stats();
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let scope = ctx.ingress(crate::Path::from_static("demo/bbb"));
		let announced = |stats: &Registry| {
			let report = drain(stats);
			let row = report
				.traffic
				.iter()
				.find(|row| row.path.as_str() == "demo/bbb")
				.expect("the held entry is reported");
			assert_eq!(row.announced.publisher, None, "egress never announced");
			let held = row.subscriber.announces_started > row.subscriber.announces_ended;
			assert_eq!(row.announced.subscriber.is_some(), held, "a start exactly while held");
			row.announced.subscriber
		};

		let first = scope.announce();
		let start = kio::clock::wall();
		kio::clock::sleep(std::time::Duration::from_secs(5)).await;
		// A second route overlapping the first keeps the start, after the first ends too.
		let second = scope.announce();
		assert_eq!(announced(&stats), Some(start));
		drop(first);
		kio::clock::sleep(std::time::Duration::from_secs(5)).await;
		assert_eq!(announced(&stats), Some(start), "the overlap keeps the start");

		drop(second);
		assert_eq!(announced(&stats), None, "nothing held, nothing announced");

		kio::clock::sleep(std::time::Duration::from_secs(5)).await;
		let _third = scope.announce();
		assert_eq!(
			announced(&stats),
			Some(kio::clock::wall()),
			"announced again after a gap starts over"
		);
	}

	#[test]
	fn disabled_context_is_noop() {
		// A default (disabled) context resolves empty scopes: every bump is dropped.
		let ctx = Session::default();
		let scope = ctx.egress(crate::Path::from_static("demo/bbb"));
		scope.meter().bytes(100);
		let _guard = scope.announce();
		let _sub = scope.subscribe();
		scope.fetch();
		// No registry to inspect; the point is that none of this panics or allocates.
		assert!(ctx.inner.is_none());
	}

	#[test]
	fn fetches_serde_roundtrips() {
		// The new `fetches` field is additive: an older frame omits it (defaults to
		// zero), and it survives a roundtrip.
		let old: Traffic = serde_json::from_str(r#"{"bytes":5}"#).expect("older shape parses");
		assert_eq!(old.fetches, 0);

		let t = Traffic {
			fetches: 9,
			..Default::default()
		};
		let json = serde_json::to_string(&t).unwrap();
		let back: Traffic = serde_json::from_str(&json).unwrap();
		assert_eq!(back.fetches, 9);
	}

	#[test]
	fn session_snapshot_reads_ended_before_started() {
		// Same `ended`-before-`started` invariant as `Counters::snapshot`, pinned
		// at the source level so a reordering refactor can't let
		// `sessions_ended > sessions_started` leak into a readout.
		// Anchor on the impl's column-0 header, which this test's escaped literal can't match,
		// so a signature change fails the search instead of finding the test's own strings.
		let src = include_str!("stats.rs");
		let impl_start = src
			.find("\nimpl SessionCounters {")
			.expect("impl SessionCounters present");
		let body = &src[impl_start..];
		let body = &body[..body.find("\n}\n").expect("impl SessionCounters end")];
		let body = &body[body
			.find("\tfn snapshot(")
			.expect("SessionCounters::snapshot fn present")..];
		let body = &body[..body.find("\n\t}\n").expect("SessionCounters::snapshot fn end")];
		let ended_pos = body.find("self.sessions_ended.load").expect("sessions_ended load");
		let started_pos = body.find("self.sessions_started.load").expect("sessions_started load");
		assert!(
			ended_pos < started_pos,
			"sessions_ended must be loaded before sessions_started",
		);
	}

	fn expected_traffic() -> Traffic {
		Traffic {
			announces_started: 2,
			announces_ended: 1,
			broadcasts_started: 4,
			broadcasts_ended: 3,
			subscriptions_started: 6,
			subscriptions_ended: 5,
			bytes: 9,
			..Default::default()
		}
	}

	fn expected_presence() -> Presence {
		Presence {
			sessions_started: 3,
			sessions_ended: 1,
			..Default::default()
		}
	}

	#[test]
	fn traffic_round_trips_each_counter_once() {
		let expected = expected_traffic();
		let json = serde_json::to_string(&expected).unwrap();
		for name in [
			"announces_started",
			"announces_ended",
			"broadcasts_started",
			"broadcasts_ended",
			"subscriptions_started",
			"subscriptions_ended",
		] {
			assert_eq!(json.matches(&format!("\"{name}\":")).count(), 1, "{json}");
		}
		for old in [
			"announced",
			"announced_closed",
			"broadcasts",
			"broadcasts_closed",
			"subscriptions",
			"subscriptions_closed",
		] {
			assert!(!json.contains(&format!("\"{old}\":")), "{json}");
		}
		assert_eq!(serde_json::from_str::<Traffic>(&json).unwrap(), expected);
		// A counter the frame omits reads as zero.
		let missing: Traffic = serde_json::from_str(r#"{"announces_started":2}"#).unwrap();
		assert_eq!(missing.announces_started, 2);
		assert_eq!(missing.announces_ended, 0);
	}

	#[test]
	fn presence_round_trips_each_counter_once() {
		let expected = expected_presence();
		let json = serde_json::to_string(&expected).unwrap();
		assert_eq!(json.matches("\"sessions_started\":3").count(), 1, "{json}");
		assert_eq!(json.matches("\"sessions_ended\":1").count(), 1, "{json}");
		assert!(!json.contains("\"sessions\":"), "{json}");
		assert!(!json.contains("\"sessions_closed\":"), "{json}");
		assert_eq!(serde_json::from_str::<Presence>(&json).unwrap(), expected);
		let missing: Presence = serde_json::from_str(r#"{"sessions_started":3}"#).unwrap();
		assert_eq!(missing.sessions_started, 3);
		assert_eq!(missing.sessions_ended, 0);
	}
}
