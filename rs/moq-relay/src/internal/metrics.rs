//! OpenMetrics exposition for the internal listener.

use std::collections::{BTreeMap, HashMap};

use axum::{
	extract::State,
	http,
	response::{IntoResponse, Response},
};
use moq_net::stats::Histogram;
use prometheus_client::{
	collector::Collector,
	encoding::{DescriptorEncoder, EncodeGaugeValue, EncodeLabelSet, EncodeMetric},
	metrics::{MetricType, counter::ConstCounter, gauge::ConstGauge, info::Info},
};

/// One io_uring worker's counters, as `Internal::with_uring` takes them.
///
/// Uninhabited without the io_uring listener, so the list is always empty there.
#[cfg(uring)]
type UringWorker = moq_uring::metrics::Metrics;

/// One io_uring worker's counters. See the io_uring build's alias.
#[cfg(not(uring))]
type UringWorker = std::convert::Infallible;

/// Sources read only when a scraper asks for them.
#[derive(Clone)]
pub(super) struct Metrics {
	stats: moq_net::stats::Registry,
	refusals: Option<crate::refusals::Refusals>,
	pool: Option<moq_net::cache::PoolWeak>,
	listeners: Vec<moq_tokio::accept::Health>,
	certificates: Vec<(&'static str, moq_tokio::tls::Certificates)>,
	tokio: Vec<moq_tokio::quic::Metrics>,
	uring: Vec<UringWorker>,
	demux: Option<moq_tokio::quic::demux::Counters>,
}

impl Metrics {
	/// Include the internal listener only when configured. An embedder can mount
	/// the routes elsewhere and should see no series for a socket it never opened.
	pub(super) fn new(stats: moq_net::stats::Registry, health: Option<moq_tokio::accept::Health>) -> Self {
		Self {
			stats,
			refusals: None,
			pool: None,
			listeners: health.into_iter().collect(),
			certificates: Vec::new(),
			tokio: Vec::new(),
			uring: Vec::new(),
			demux: None,
		}
	}

	pub(super) fn attach(&mut self, cluster: &crate::cluster::Cluster) {
		self.refusals = Some(cluster.shared.refusals.clone());
		// A strong pool would keep the headroom governor running past the cluster.
		self.pool = Some(cluster.origin.config().pool.downgrade());
	}
}

impl super::Internal {
	pub(crate) fn with_tokio(mut self, workers: Vec<moq_tokio::quic::Metrics>) -> Self {
		self.state.metrics.tokio = workers;
		self
	}

	pub(crate) fn with_demux(mut self, counters: Option<moq_tokio::quic::demux::Counters>) -> Self {
		self.state.metrics.demux = counters;
		self
	}

	/// Report other listeners' accept health at `/metrics`.
	///
	/// Takes an iterator so the accessors feed it directly, however many listeners
	/// they turn out to describe: [`Web::accept_health`](crate::web::Web::accept_health)
	/// yields an `Option`, [`moq_tokio::Server::accept_health`] a `Vec`, and an
	/// embedder can pass its own. Register every socket on the node, so a scrape
	/// covers the one that actually went quiet.
	///
	/// Register nothing for a listener that isn't running. A permanently-zero series
	/// is worse than an absent one: it reads as a watch that is passing. See
	/// [`moq_tokio::accept`] for that argument, and for why no QUIC backend has
	/// anything to register.
	pub fn with_listeners(mut self, health: impl IntoIterator<Item = moq_tokio::accept::Health>) -> Self {
		let sources = &mut self.state.metrics.listeners;
		for health in health {
			// Two handles under one name would emit the same `listener` label twice,
			// which is a malformed exposition: a scraper is entitled to reject the whole
			// payload, taking the node's traffic counters down with it. Drop the
			// duplicate loudly instead, so one mis-registered listener cannot blind the
			// rest of the endpoint.
			if sources.iter().any(|seen| seen.listener() == health.listener()) {
				tracing::warn!(
					listener = health.listener(),
					"ignoring a second listener registered under a name already in use; \
					 its accept failures will not be reported"
				);
				continue;
			}
			sources.push(health);
		}
		self
	}

	/// Report the certificates each named TLS listener serves at `/metrics`: when they
	/// expire and how many reloads have failed.
	///
	/// Register only listeners that serve TLS, as for [`with_listeners`](Self::with_listeners).
	pub fn with_certificates(
		mut self,
		certificates: impl IntoIterator<Item = (&'static str, moq_tokio::tls::Certificates)>,
	) -> Self {
		let sources = &mut self.state.metrics.certificates;
		for (listener, certificates) in certificates {
			// Dropped loudly for the reason a duplicate in `with_listeners` is.
			if sources.iter().any(|(seen, _)| *seen == listener) {
				tracing::warn!(
					listener,
					"ignoring a second listener registered under a name already in use; \
					 its certificates will not be reported"
				);
				continue;
			}
			sources.push((listener, certificates));
		}
		self
	}

	/// Report the io_uring QUIC workers' runtime counters at `/metrics`.
	///
	/// Takes the counter sets `uring::Workers::metrics` hands out at bind time,
	/// in shard order: the position in the iterator is the `worker` label.
	/// Register them before the threads start, so a worker that never came up
	/// (or has died) still has a series that has stopped moving rather than no
	/// series at all.
	#[cfg(uring)]
	pub(crate) fn with_uring(mut self, workers: impl IntoIterator<Item = UringWorker>) -> Self {
		self.state.metrics.uring.extend(workers);
		self
	}
}

/// OpenMetrics text metrics for this node's own MoQ traffic counters
/// (bytes/frames/groups, announces, subscriptions, viewers, and connected sessions),
/// summed across broadcasts and split by `tier`/`role`.
///
/// Unauthenticated, which is why it lives on the internal listener rather than
/// the public web one; a scraper needs no JWT. Host system metrics
/// (CPU/memory/disk/network) are deliberately out of scope: run a dedicated node
/// exporter for those, per the relay's separation of concerns. Returns the
/// current cumulative snapshot; a downstream scraper derives rates and live
/// counts (`open - closed`).
pub(super) async fn serve(State(state): State<super::InternalState>) -> Response {
	let metrics = state.metrics;
	let mut scrape = Scrape::new(metrics.stats.snapshot(), &metrics.listeners, &metrics.uring);
	scrape.certificates = metrics.certificates;
	scrape.tokio = metrics.tokio;
	scrape.demux = metrics.demux;
	scrape.draining = state.shutdown.as_ref().map(|shutdown| shutdown.draining_count());
	scrape.forced = state.shutdown.and_then(|shutdown| shutdown.external_forced());
	scrape.refusals = metrics.refusals.map(|refusals| refusals.snapshot());
	scrape.cache = metrics
		.pool
		.and_then(|pool| pool.upgrade())
		.map(|pool| CacheUsage::new(&pool));
	(
		[(
			http::header::CONTENT_TYPE,
			"application/openmetrics-text; version=1.0.0; charset=utf-8",
		)],
		scrape.render(),
	)
		.into_response()
}

/// Encode whatever `encode` writes as one OpenMetrics text exposition.
fn render(encode: impl Fn(&mut DescriptorEncoder) -> std::fmt::Result + Send + Sync + 'static) -> String {
	/// The registry only takes collectors, so this adapts a closure into one.
	struct Encode<F>(F);

	impl<F> std::fmt::Debug for Encode<F> {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			f.debug_struct("Encode").finish_non_exhaustive()
		}
	}

	impl<F: Fn(&mut DescriptorEncoder) -> std::fmt::Result + Send + Sync + 'static> Collector for Encode<F> {
		fn encode(&self, mut encoder: DescriptorEncoder) -> std::fmt::Result {
			(self.0)(&mut encoder)
		}
	}

	let mut registry = prometheus_client::registry::Registry::default();
	registry.register_collector(Box::new(Encode(encode)));
	let mut body = String::new();
	// Writing to a String cannot fail, and nothing here fails on its own.
	let _ = prometheus_client::encoding::text::encode(&mut body, &registry);
	body
}

/// One metric family: its HELP/TYPE header, then a sample per label set.
fn family<L: EncodeLabelSet, M: EncodeMetric>(
	encoder: &mut DescriptorEncoder,
	name: &str,
	help: &str,
	kind: MetricType,
	rows: impl IntoIterator<Item = (L, M)>,
) -> std::fmt::Result {
	let mut family = encoder.encode_descriptor(name, help, None, kind)?;
	for (labels, metric) in rows {
		metric.encode(family.encode_family(&labels)?)?;
	}
	Ok(())
}

/// A labeled counter family. The name leaves off `_total`, which the encoder
/// appends to every sample.
fn counter<L: EncodeLabelSet>(
	encoder: &mut DescriptorEncoder,
	name: &str,
	help: &str,
	rows: impl IntoIterator<Item = (L, u64)>,
) -> std::fmt::Result {
	let rows = rows
		.into_iter()
		.map(|(labels, value)| (labels, ConstCounter::new(value)));
	family(encoder, name, help, MetricType::Counter, rows)
}

/// A labeled gauge family.
fn gauge<L: EncodeLabelSet, V: EncodeGaugeValue>(
	encoder: &mut DescriptorEncoder,
	name: &str,
	help: &str,
	rows: impl IntoIterator<Item = (L, V)>,
) -> std::fmt::Result {
	let rows = rows.into_iter().map(|(labels, value)| (labels, ConstGauge::new(value)));
	family(encoder, name, help, MetricType::Gauge, rows)
}

/// An unlabeled family with its one sample. A counter's name leaves off `_total`.
fn single(encoder: &mut DescriptorEncoder, name: &str, help: &str, metric: impl EncodeMetric) -> std::fmt::Result {
	metric.encode(encoder.encode_descriptor(name, help, None, metric.metric_type())?)
}

/// Each byte is one observation. The source only retains disjoint bucket counts,
/// so use the lower edge (zero for the first bucket, 5s for the open bucket) for
/// a conservative sum in byte-seconds. The encoder accumulates counts into `le`
/// buckets. Their bounds are the source's exclusive cut points in seconds.
struct Timeliness<'a>(&'a Histogram);

impl EncodeMetric for Timeliness<'_> {
	fn encode(&self, mut encoder: prometheus_client::encoding::MetricEncoder) -> std::fmt::Result {
		let mut buckets = [(f64::INFINITY, 0); Histogram::EDGES.len() + 1];
		let mut lower = 0.0;
		let mut sum = 0.0;
		let mut count = 0;
		for (i, &bytes) in self.0.buckets().iter().enumerate() {
			// Keep the encoder's running total in range even when tiers saturate.
			let weight = bytes.min(u64::MAX - count);
			count += weight;
			sum += lower * weight as f64;
			let upper = Histogram::EDGES.get(i).map_or(f64::INFINITY, |edge| edge.as_secs_f64());
			buckets[i] = (upper, weight);
			lower = upper;
		}
		encoder.encode_histogram::<prometheus_client::encoding::NoLabelSet>(sum, count, &buckets, None)
	}

	fn metric_type(&self) -> MetricType {
		MetricType::Histogram
	}
}

/// Everything one `/metrics` scrape reports, read when the scrape arrives.
///
/// The counters already live in atomics behind [`moq_net::stats::Registry`] and
/// the other sources, so a scrape reads them into a fresh `prometheus-client`
/// registry rather than mirroring them into live metrics on the hot path.
struct Scrape {
	stats: moq_net::stats::Snapshot,
	listeners: Vec<moq_tokio::accept::Health>,
	certificates: Vec<(&'static str, moq_tokio::tls::Certificates)>,
	tokio: Vec<moq_tokio::quic::Metrics>,
	uring: Vec<UringWorker>,
	demux: Option<moq_tokio::quic::demux::Counters>,
	draining: Option<usize>,
	/// Sessions the external phase of a two-phase drain cut, by grant tier.
	forced: Option<HashMap<moq_net::stats::Tier, usize>>,
	refusals: Option<moq_net::stats::Refusals>,
	cache: Option<CacheUsage>,
	panics: u64,
}

/// What the cache pool holds at a scrape.
struct CacheUsage {
	used: u64,
	pinned: u64,
	capacity: Option<u64>,
}

impl CacheUsage {
	fn new(pool: &moq_net::cache::Pool) -> Self {
		let used = pool.used();
		Self {
			used,
			// Read apart from `used`, so a write between the two could show more pinned than used.
			pinned: pool.pinned().min(used),
			capacity: pool.capacity(),
		}
	}

	/// What the pool charges, the part of it no eviction can free, and its target when
	/// bounded. An unbounded pool has no capacity series rather than a sentinel.
	fn encode(&self, encoder: &mut DescriptorEncoder) -> std::fmt::Result {
		single(
			encoder,
			"moq_relay_cache_used_bytes",
			"Bytes the group cache charges: cached payload plus its bookkeeping.",
			ConstGauge::new(self.used),
		)?;
		single(
			encoder,
			"moq_relay_cache_pinned_bytes",
			"The part of the cache's charge pressure never evicts: live edges, floors, and consumer pins.",
			ConstGauge::new(self.pinned),
		)?;
		if let Some(capacity) = self.capacity {
			single(
				encoder,
				"moq_relay_cache_capacity_bytes",
				"The group cache's current byte capacity, as the headroom governor last set it if one runs.",
				ConstGauge::new(capacity),
			)?;
		}
		Ok(())
	}
}

/// Datagrams the QUIC port dropped instead of handing to QUIC or the WebRTC or SRT feed,
/// one row per reason from zero. `unclaimed` is WebRTC or SRT traffic while no embedder
/// takes its feed, which is every such datagram on a bare relay.
fn encode_demux(encoder: &mut DescriptorEncoder, counters: &moq_tokio::quic::demux::Counters) -> std::fmt::Result {
	counter(
		encoder,
		"moq_relay_demux_dropped",
		"Datagrams the QUIC port dropped, by reason.",
		moq_tokio::quic::demux::Discard::ALL
			.iter()
			.map(|&reason| ([("reason", reason.as_str())], counters.get(reason))),
	)
}

impl Scrape {
	fn new(stats: moq_net::stats::Snapshot, listeners: &[moq_tokio::accept::Health], uring: &[UringWorker]) -> Self {
		Self {
			stats,
			listeners: listeners.to_vec(),
			certificates: Vec::new(),
			tokio: Vec::new(),
			uring: uring.to_vec(),
			demux: None,
			draining: None,
			forced: None,
			refusals: None,
			cache: None,
			panics: moq_tokio::panic::count(),
		}
	}

	fn render(self) -> String {
		render(move |encoder| self.encode(encoder))
	}

	fn encode(&self, encoder: &mut DescriptorEncoder) -> std::fmt::Result {
		// An info metric's name leaves off `_info`, which the encoder appends.
		single(
			encoder,
			"moq_relay_build",
			"The relay build serving this endpoint.",
			Info::new([("version", env!("CARGO_PKG_VERSION"))]),
		)?;

		Self::encode_traffic(encoder, &self.stats.traffic())?;
		self.encode_sessions(encoder)?;
		encode_accepts(encoder, &self.listeners)?;
		if !self.certificates.is_empty() {
			encode_certificates(encoder, &self.certificates)?;
		}
		if !self.tokio.is_empty() {
			counter(
				encoder,
				"moq_relay_tokio_tx_oversized",
				"Data datagrams rejected as oversized by a Tokio QUIC socket, counting each GSO segment and excluding MTU probes.",
				self.tokio
					.iter()
					.enumerate()
					.map(|(worker, metrics)| ([("worker", worker)], metrics.tx_oversized())),
			)?;
		}
		encode_uring(encoder, &self.uring)?;
		if let Some(demux) = &self.demux {
			encode_demux(encoder, demux)?;
		}
		if let Some(cache) = &self.cache {
			cache.encode(encoder)?;
		}

		// The sessions a shutdown drain is still waiting on: 0 until the drain
		// starts, and back to 0 when every session has left, which is when a
		// single-phase relay exits. A scrape that last saw it above 0 shortly before
		// the deadline means the deadline force-closed the rest; the exit log records
		// how many, and a two-phase relay counts them below.
		if let Some(draining) = self.draining {
			single(
				encoder,
				"moq_relay_draining_sessions",
				"Sessions sent a shutdown GOAWAY that have not left yet.",
				ConstGauge::new(draining as u64),
			)?;
		}

		if let Some(forced) = &self.forced {
			self.encode_forced(encoder, forced)?;
		}

		// Sessions admission turned away, one row per reason, every reason present
		// from zero so a rate over it is defined from the first scrape. A refused
		// session never reaches the traffic counters above.
		if let Some(refusals) = &self.refusals {
			use crate::refusals::RefusalKind;
			counter(
				encoder,
				"moq_relay_sessions_refused",
				"Sessions admission refused, by reason.",
				RefusalKind::ALL
					.iter()
					.map(|&refusal| ([("reason", refusal.as_str())], refusals.count(refusal))),
			)?;
		}

		// Panics contained to one session's task, process-wide. Each one is a bug
		// that closed a session instead of the process; the error log carries its
		// message and the session's span.
		single(
			encoder,
			"moq_relay_panics",
			"Panics that ended a single session instead of the process.",
			ConstCounter::new(self.panics),
		)
	}

	/// The `(tier, role)` traffic counters, summed across broadcasts.
	fn encode_traffic(
		encoder: &mut DescriptorEncoder,
		traffic: &[(moq_net::stats::Tier, moq_net::stats::Role, moq_net::stats::Traffic)],
	) -> std::fmt::Result {
		use moq_net::stats::{Role, Traffic};

		for (name, help, field) in [
			(
				"moq_relay_bytes",
				"Media payload bytes transferred.",
				(|c: &Traffic| c.bytes) as fn(&Traffic) -> u64,
			),
			("moq_relay_frames", "Media frames transferred.", |c| c.frames),
			("moq_relay_groups", "Media groups transferred.", |c| c.groups),
			(
				"moq_relay_datagrams",
				"Datagrams of datagram tracks transferred, disjoint from groups.",
				|c| c.datagrams,
			),
			(
				"moq_relay_inflated_bytes",
				"Payload bytes inflated from compressed groups for peers that cannot carry compression, once per group.",
				|c| c.inflated,
			),
			(
				"moq_relay_stale_bytes",
				"Media payload bytes skipped after drifting beyond a subscriber's latency budget.",
				|c| c.stale.bytes,
			),
			(
				"moq_relay_stale_frames",
				"Media frames skipped after drifting beyond a subscriber's latency budget.",
				|c| c.stale.frames,
			),
			(
				"moq_relay_stale_groups",
				"Media groups skipped after drifting beyond a subscriber's latency budget.",
				|c| c.stale.groups,
			),
			(
				"moq_relay_dropped_bytes",
				"Written payload bytes unacknowledged at stream end.",
				|c| c.dropped.bytes,
			),
			(
				"moq_relay_dropped_frames",
				"Frames with written payload unacknowledged at stream end.",
				|c| c.dropped.frames,
			),
			(
				"moq_relay_dropped_groups",
				"Groups with written payload unacknowledged at stream end.",
				|c| c.dropped.groups,
			),
			("moq_relay_fetches", "Group fetches requested.", |c| c.fetches),
			("moq_relay_announces_started", "Broadcast announces started.", |c| {
				c.announces_started
			}),
			(
				"moq_relay_announces_ended",
				"Broadcast announces ended; subtract from started for live announces.",
				|c| c.announces_ended,
			),
			("moq_relay_subscriptions_opened", "Track subscriptions opened.", |c| {
				c.subscriptions_started
			}),
			(
				"moq_relay_subscriptions_closed",
				"Track subscriptions closed; subtract from opened for live subscriptions.",
				|c| c.subscriptions_ended,
			),
			(
				"moq_relay_viewers_opened",
				"Distinct (broadcast, session) subscriptions opened.",
				|c| c.broadcasts_started,
			),
			(
				"moq_relay_viewers_closed",
				"Distinct (broadcast, session) subscriptions closed; subtract from opened for live viewers.",
				|c| c.broadcasts_ended,
			),
		] {
			let rows = traffic
				.iter()
				.map(|(tier, role, totals)| ([("tier", tier.as_str()), ("role", role.as_str())], field(totals)));
			counter(encoder, name, help, rows)?;
		}
		let by_role = |role| traffic.iter().filter(move |(_, r, _)| *r == role);
		family(
			encoder,
			"moq_relay_egress_lag_bytes",
			"Viewer ACK lag in seconds per produced byte. Count is bytes, sum is byte-seconds at bucket lower bounds.",
			MetricType::Histogram,
			by_role(Role::Publisher).map(|(tier, _, c)| ([("tier", tier.as_str())], Timeliness(&c.lag))),
		)?;
		family(
			encoder,
			"moq_relay_ingress_drift_bytes",
			"Publisher arrival drift in seconds per byte. Count is bytes, sum is byte-seconds at bucket lower bounds.",
			MetricType::Histogram,
			by_role(Role::Subscriber).map(|(tier, _, c)| ([("tier", tier.as_str())], Timeliness(&c.drift))),
		)?;
		counter(
			encoder,
			"moq_relay_ingress_timestamp_regressions",
			"Live frames with a timestamp earlier than the previous group's newest timestamp.",
			by_role(Role::Subscriber).map(|(tier, _, c)| ([("tier", tier.as_str())], c.timestamp_regressions)),
		)
	}

	/// The per-tier route-layer counters of `moq-lite-07` sessions and `kixel-00-wip` links.
	fn encode_routes(
		&self,
		encoder: &mut DescriptorEncoder,
		sessions: &[(moq_net::stats::Tier, moq_net::stats::Presence)],
	) -> std::fmt::Result {
		use moq_net::stats::{RouteClose, RouteRefusal, Withdrawal};

		counter(
			encoder,
			"moq_relay_route_changes",
			"Changes to a relay's route that a peer caused.",
			sessions
				.iter()
				.map(|(tier, presence)| ([("tier", tier.as_str())], presence.routes.changed)),
		)?;
		counter(
			encoder,
			"moq_relay_route_rewrites",
			"Broadcasts rewritten into the origin behind route changes.",
			sessions
				.iter()
				.map(|(tier, presence)| ([("tier", tier.as_str())], presence.routes.rewritten)),
		)?;
		counter(
			encoder,
			"moq_relay_route_withdrawals",
			"Route withdrawals sent and received, by kind.",
			sessions.iter().flat_map(|(tier, presence)| {
				let routes = &presence.routes;
				[("sent", routes.sent), ("received", routes.received)]
					.into_iter()
					.flat_map(move |(direction, counts)| {
						Withdrawal::ALL.iter().map(move |&kind| {
							(
								[
									("tier", tier.as_str()),
									("direction", direction),
									("kind", kind.as_str()),
								],
								counts.count(kind),
							)
						})
					})
			}),
		)?;
		counter(
			encoder,
			"moq_relay_route_refusals",
			"Routes and claims a peer forwarded that the relay refused, keeping the session, by reason.",
			sessions.iter().flat_map(|(tier, presence)| {
				RouteRefusal::ALL.iter().map(|&reason| {
					(
						[("tier", tier.as_str()), ("reason", reason.as_str())],
						presence.routes.refused.count(reason),
					)
				})
			}),
		)?;
		counter(
			encoder,
			"moq_relay_route_sessions_closed",
			"Sessions closed for their route layer, by kind.",
			sessions.iter().flat_map(|(tier, presence)| {
				RouteClose::ALL.iter().map(|&kind| {
					(
						[("tier", tier.as_str()), ("kind", kind.as_str())],
						presence.routes.closed.count(kind),
					)
				})
			}),
		)
	}

	/// Forced closes of a two-phase drain's external phase, one row per tier the stats keep apart.
	/// The rest, every tier under aggregate or disabled stats, count under the default tier as
	/// their other series do.
	fn encode_forced(
		&self,
		encoder: &mut DescriptorEncoder,
		forced: &HashMap<moq_net::stats::Tier, usize>,
	) -> std::fmt::Result {
		let sessions = self.stats.sessions();
		let mut rows: BTreeMap<&str, u64> = sessions.iter().map(|(tier, _)| (tier.as_str(), 0)).collect();
		for (tier, &count) in forced {
			let tier = match rows.contains_key(tier.as_str()) {
				true => tier.as_str(),
				false => "",
			};
			*rows.entry(tier).or_default() += count as u64;
		}
		counter(
			encoder,
			"moq_relay_drain_forced",
			"Accepted sessions the external phase of a two-phase drain force-closed at its deadline. \
			 Absent on a single-phase relay, whose final drain exits at the deadline: watch \
			 moq_relay_draining_sessions and the exit log there.",
			rows.into_iter().map(|(tier, count)| ([("tier", tier)], count)),
		)
	}

	/// The per-tier session counters, plus control bytes and messages split by message class.
	fn encode_sessions(&self, encoder: &mut DescriptorEncoder) -> std::fmt::Result {
		use moq_net::stats::{Presence, Totals};

		let sessions = self.stats.sessions();
		for (name, help, field) in [
			(
				"moq_relay_wire_tx_bytes",
				"Transport bytes sent, including framing and retransmissions, excluding IP, UDP, and TCP headers.",
				(|p: &Presence| p.wire_tx) as fn(&Presence) -> u64,
			),
			(
				"moq_relay_wire_rx_bytes",
				"Transport bytes received, including framing, excluding IP, UDP, and TCP headers.",
				|p| p.wire_rx,
			),
			(
				"moq_relay_wire_lost_bytes",
				"Transport bytes sent and declared lost; over moq_relay_wire_tx_bytes, the loss rate.",
				|p| p.wire_lost,
			),
			(
				"moq_relay_cwnd_blocked_microseconds",
				"Time connections had data ready to send held back by a full congestion window.",
				|p| p.cwnd_blocked_us,
			),
			(
				"moq_relay_pacing_blocked_microseconds",
				"Time connections had data ready to send held back by the congestion controller's pacer.",
				|p| p.pacing_blocked_us,
			),
			(
				"moq_relay_credit_stalls",
				"Times a connection's write blocked with all the peer's connection-level credit (MAX_DATA) spent.",
				|p| p.credit_stalls,
			),
			(
				"moq_relay_credit_stalled_microseconds",
				"Time connections spent with a write blocked on the peer's connection-level credit (MAX_DATA).",
				|p| p.credit_stalled_us,
			),
			(
				"moq_relay_credit_held_readers_microseconds",
				"Time peers had a connection's whole receive window spent while a reader behind held eviction off.",
				|p| p.credit_held_readers_us,
			),
			(
				"moq_relay_credit_held_evicted_microseconds",
				"Time peers had a connection's whole receive window spent while an evicted reader had yet to stop its stream.",
				|p| p.credit_held_evicted_us,
			),
			("moq_relay_requests", "Admitted request/response exchanges.", |p| {
				p.requests
			}),
			("moq_relay_sessions_opened", "Connected sessions opened.", |p| {
				p.sessions_started
			}),
			(
				"moq_relay_sessions_closed",
				"Connected sessions closed; subtract from opened for live sessions.",
				|p| p.sessions_ended,
			),
		] {
			let rows = sessions
				.iter()
				.map(|(tier, presence)| ([("tier", tier.as_str())], field(presence)));
			counter(encoder, name, help, rows)?;
		}

		// Split by what costs work: a session forwarding media against one that only holds
		// keepalives, announces, or quiet subscriptions. Regressed against process CPU and
		// memory, the two give the marginal cost of each.
		let activity = self.stats.activity();
		gauge(
			encoder,
			"moq_relay_sessions_connected",
			"Connected sessions; active if media payload moved through them within the last 10 seconds, idle otherwise.",
			activity.iter().flat_map(|(tier, activity)| {
				[("idle", activity.idle), ("active", activity.active)]
					.map(|(state, count)| ([("tier", tier.as_str()), ("state", state)], count))
			}),
		)?;

		counter(
			encoder,
			"moq_relay_sessions_failed",
			"Admitted sessions ending abnormally, by kind.",
			sessions.iter().flat_map(|(tier, presence)| {
				moq_net::stats::Failure::ALL.iter().map(|&kind| {
					(
						[("tier", tier.as_str()), ("kind", kind.as_str())],
						presence.sessions_failed.count(kind),
					)
				})
			}),
		)?;

		self.encode_routes(encoder, &sessions)?;

		let control = self.stats.control();
		for (name, help, field) in [
			(
				"moq_relay_control_tx_bytes",
				"Control-message bytes encoded for sending, including codec prefixes; excludes transport overhead.",
				(|b: &Totals| b.tx) as fn(&Totals) -> u64,
			),
			(
				"moq_relay_control_rx_bytes",
				"Control-message bytes decoded, including codec prefixes; excludes transport overhead.",
				|b| b.rx,
			),
			(
				"moq_relay_control_tx_messages",
				"Control messages encoded for sending.",
				|b| b.tx_messages,
			),
			("moq_relay_control_rx_messages", "Control messages decoded.", |b| {
				b.rx_messages
			}),
		] {
			let rows = control
				.iter()
				.map(|(tier, class, bytes)| ([("tier", tier.as_str()), ("class", class.as_str())], field(bytes)));
			counter(encoder, name, help, rows)?;
		}
		Ok(())
	}
}

/// The accept-loop health of every listener on the node.
///
/// The counters are the load-bearing half: a process out of descriptors cannot
/// answer this scrape either, so an episode is often only readable once it is over,
/// and the gauge below has gone back to zero by then. Only `exhausted` is worth
/// paging on; `connection` is junk traffic the node is fielding, and `unknown` is an
/// errno the classifier has never seen (worth a dashboard, never an escalation, since
/// a remote peer could drive it).
fn encode_accepts(encoder: &mut DescriptorEncoder, listeners: &[moq_tokio::accept::Health]) -> std::fmt::Result {
	use moq_tokio::accept::Failure;

	counter(
		encoder,
		"moq_relay_accept_failures",
		"Failed accept() calls on a listener, by class.",
		listeners.iter().flat_map(|health| {
			Failure::ALL.iter().map(|&failure| {
				(
					[("listener", health.listener()), ("class", failure.as_str())],
					health.failures(failure),
				)
			})
		}),
	)?;
	gauge(
		encoder,
		"moq_relay_accept_stalled_seconds",
		"How long a listener has been unable to accept a connection; 0 when it is serving.",
		listeners.iter().map(|health| {
			(
				[("listener", health.listener())],
				health.stalled().unwrap_or_default().as_secs_f64(),
			)
		}),
	)
}

/// When each listener's certificates expire, and how many reloads kept the old ones.
///
/// `index` is the certificate's place in the configuration: it keeps two certificates for
/// one name apart, and unlike a fingerprint it holds still across a rotation.
fn encode_certificates(
	encoder: &mut DescriptorEncoder,
	listeners: &[(&'static str, moq_tokio::tls::Certificates)],
) -> std::fmt::Result {
	gauge(
		encoder,
		"moq_relay_tls_certificate_not_after_seconds",
		"When a served TLS certificate expires, in Unix seconds.",
		listeners.iter().flat_map(|(listener, certificates)| {
			let served = certificates.served().into_iter().enumerate();
			served.filter_map(move |(index, cert)| {
				let not_after = cert.expiry?.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH);
				let labels = [
					("listener", listener.to_string()),
					("index", index.to_string()),
					("name", cert.name.unwrap_or_default()),
				];
				Some((labels, not_after.as_secs()))
			})
		}),
	)?;
	counter(
		encoder,
		"moq_relay_tls_reload_failures",
		"Failed TLS certificate reloads on a listener, each of which kept the previous certificates.",
		listeners
			.iter()
			.map(|(listener, certificates)| ([("listener", *listener)], certificates.reload_failures())),
	)
}

/// The io_uring runtime's per-worker counters and gauges, one `worker` label
/// per bound worker.
///
/// These describe the runtime rather than the traffic: how well the receive
/// pool, the batching mechanisms, and the ring itself are holding up on each
/// pinned thread. A worker is a thread that never yields to anything else on the
/// node, so nothing else here can report that one of them has gone sick, and the
/// failure modes are quiet ones: a receive pool running dry leaves datagrams
/// queued in the kernel with no error anywhere, and batching that has collapsed
/// just costs syscalls.
///
/// The ratios are what to watch, not the raw counts: `rx_datagrams / rx_receives`
/// is the GRO coalescing actually achieved, `tx_datagrams / tx_sends` the GSO
/// batching, and datagrams over `enters` the syscall amortization the runtime
/// exists for. The pool gauges are the buffer space each worker has allocated,
/// which stays at its high-water mark after a burst; only the pages datagrams
/// have touched count toward RSS.
#[cfg(uring)]
fn encode_uring(encoder: &mut DescriptorEncoder, workers: &[UringWorker]) -> std::fmt::Result {
	use moq_uring::metrics::Snapshot;

	if workers.is_empty() {
		return Ok(());
	}
	let snaps: Vec<Snapshot> = workers.iter().map(|worker| worker.snapshot()).collect();
	let rows = |field: fn(&Snapshot) -> u64| {
		snaps
			.iter()
			.enumerate()
			.map(move |(worker, snap)| ([("worker", worker)], field(snap)))
	};

	for (name, help, field) in [
		(
			"moq_relay_uring_rx_datagrams",
			"UDP datagrams received by an io_uring worker, counting each UDP_GRO segment.",
			(|snap: &Snapshot| snap.rx_datagrams) as fn(&Snapshot) -> u64,
		),
		(
			"moq_relay_uring_rx_receives",
			"Receive completions that delivered datagrams; datagrams over this is the GRO coalescing achieved.",
			|snap| snap.rx_receives,
		),
		(
			"moq_relay_uring_rx_enobufs",
			"Receives the kernel ended with ENOBUFS: no provided buffer was free, so the receive never ran. Backpressure, not a confirmed loss.",
			|snap| snap.rx_enobufs,
		),
		(
			"moq_relay_uring_rx_exhausted",
			"Receive re-arms that found no free buffer, leaving the socket unarmed until a packet was read.",
			|snap| snap.rx_exhausted,
		),
		(
			"moq_relay_uring_tx_datagrams",
			"UDP datagrams sent by an io_uring worker, counting each UDP_SEGMENT segment.",
			|snap| snap.tx_datagrams,
		),
		(
			"moq_relay_uring_tx_sends",
			"sendmsg operations staged; datagrams over this is the GSO batching achieved.",
			|snap| snap.tx_sends,
		),
		(
			"moq_relay_uring_tx_stalls",
			"Times the send-buffer pool became drained at its ceiling and an acquisition had to wait.",
			|snap| snap.tx_stalls,
		),
		(
			"moq_relay_uring_tx_oversized",
			"Data datagrams refused with EMSGSIZE as too large for the route, counting each GSO segment; MTU probes are not counted.",
			|snap| snap.tx_oversized,
		),
		(
			"moq_relay_uring_submissions",
			"Submission queue entries the kernel accepted.",
			|snap| snap.submissions,
		),
		(
			"moq_relay_uring_completions",
			"Completion queue entries dispatched.",
			|snap| snap.completions,
		),
		(
			"moq_relay_uring_enters",
			"io_uring_enter calls; datagrams over this is the syscall amortization.",
			|snap| snap.enters,
		),
		(
			"moq_relay_uring_turns",
			"Worker drive-loop turns, including the final poll that completes the root future.",
			|snap| snap.turns,
		),
		(
			"moq_relay_uring_passes",
			"Worker passes over its woken tasks; over turns, the passes a turn takes to settle.",
			|snap| snap.passes,
		),
		(
			"moq_relay_uring_sq_full_enters",
			"io_uring_enter calls forced by a full submission queue.",
			|snap| snap.sq_full_enters,
		),
		(
			"moq_relay_uring_parks",
			"Times a worker parked in io_uring_enter with nothing left to poll.",
			|snap| snap.parks,
		),
		(
			"moq_relay_uring_wakes",
			"futex wakes another thread had to issue because the worker was parked.",
			|snap| snap.wakes,
		),
		(
			"moq_relay_uring_timers_armed",
			"Timers armed, re-arms included.",
			|snap| snap.timers_armed,
		),
		(
			"moq_relay_uring_timers_fired",
			"Timers that reached their deadline.",
			|snap| snap.timers_fired,
		),
		(
			"moq_relay_uring_timers_cancelled",
			"Timers dropped or re-armed before their deadline.",
			|snap| snap.timers_cancelled,
		),
	] {
		counter(encoder, name, help, rows(field))?;
	}
	gauge(
		encoder,
		"moq_relay_uring_timers_active",
		"Timers currently in a worker's heap.",
		rows(Snapshot::timers_active),
	)?;
	for (name, help, field) in [
		(
			"moq_relay_uring_rx_pool_bytes",
			"Receive buffer bytes a worker's sockets have allocated; pools grow under load and never shrink; reserved, not resident.",
			(|snap: &Snapshot| snap.rx_pool_bytes) as fn(&Snapshot) -> u64,
		),
		(
			"moq_relay_uring_rx_pool_in_use_bytes",
			"Receive buffer bytes holding a packet the relay has not consumed yet.",
			|snap| snap.rx_pool_in_use_bytes,
		),
		(
			"moq_relay_uring_tx_pool_bytes",
			"Send buffer bytes a worker's sockets have allocated; pools grow under load and never shrink; reserved, not resident.",
			|snap| snap.tx_pool_bytes,
		),
		(
			"moq_relay_uring_tx_pool_in_use_bytes",
			"Send buffer bytes being filled or in flight to the kernel.",
			|snap| snap.tx_pool_in_use_bytes,
		),
	] {
		gauge(encoder, name, help, rows(field))?;
	}

	for (name, help, field) in [
		(
			"moq_relay_uring_sqes_per_enter",
			"Submission entries accepted by each enter, including zero.",
			(|snap: &Snapshot| snap.sqes) as fn(&Snapshot) -> moq_uring::metrics::Histogram,
		),
		(
			"moq_relay_uring_cqes_per_enter",
			"Completion entries made visible by each enter, including zero.",
			|snap| snap.cqes,
		),
	] {
		let rows = snaps
			.iter()
			.enumerate()
			.map(|(worker, snap)| ([("worker", worker)], Distribution::from(field(snap))));
		family(encoder, name, help, MetricType::Histogram, rows)?;
	}
	Ok(())
}

/// Off the io_uring path there are no workers to describe, and [`UringWorker`]
/// is uninhabited, so the list handed here is always empty.
#[cfg(not(uring))]
fn encode_uring(_encoder: &mut DescriptorEncoder, _workers: &[UringWorker]) -> std::fmt::Result {
	Ok(())
}

/// An io_uring worker's histogram, whose cumulative buckets the encoder takes as
/// per-bucket counts.
#[cfg(uring)]
struct Distribution {
	/// Inclusive bucket bounds, `None` for infinity.
	bounds: &'static [Option<u64>],
	/// Cumulative counts at each of `bounds`.
	buckets: Vec<u64>,
	sum: u64,
}

#[cfg(uring)]
impl From<moq_uring::metrics::Histogram> for Distribution {
	fn from(histogram: moq_uring::metrics::Histogram) -> Self {
		Self {
			bounds: moq_uring::metrics::Histogram::bounds(),
			buckets: histogram.buckets().to_vec(),
			sum: histogram.sum(),
		}
	}
}

#[cfg(uring)]
impl EncodeMetric for Distribution {
	fn encode(&self, mut encoder: prometheus_client::encoding::MetricEncoder) -> std::fmt::Result {
		let mut below = 0;
		let buckets: Vec<(f64, u64)> = self
			.bounds
			.iter()
			.zip(self.buckets.iter().copied())
			.map(|(bound, cumulative)| {
				// The encoder writes `f64::INFINITY` as `+Inf`. Bucket reads may be a few
				// operations apart, so a later bucket can read below an earlier one.
				let bucket = (
					bound.map_or(f64::INFINITY, |bound| bound as f64),
					cumulative.saturating_sub(below),
				);
				below = below.max(cumulative);
				bucket
			})
			.collect();
		encoder.encode_histogram::<prometheus_client::encoding::NoLabelSet>(
			self.sum as f64,
			// The last bucket is unbounded, so it counts every observation.
			self.buckets.last().copied().unwrap_or_default(),
			&buckets,
			None,
		)
	}

	fn metric_type(&self) -> MetricType {
		MetricType::Histogram
	}
}

#[cfg(test)]
mod tests;
