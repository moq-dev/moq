use std::{
	sync::{Arc, atomic::Ordering::Relaxed},
	time::Duration,
};

use super::*;

fn path(path: &'static str) -> Path {
	Path::from_static(path)
}

fn named(tier: &'static str) -> Tier {
	Tier::new(path(tier))
}

fn info(label: &'static str) -> SessionInfo {
	SessionInfo::new(path(label))
}

fn test_stats() -> Registry {
	Registry::new(Config::new().with_exclude(".stats".parse().unwrap()))
}

/// A registry whose sessions keep their egress tracks apart.
fn tracked_stats() -> Registry {
	Registry::new(Config::new().with_exclude(".stats".parse().unwrap()).with_tracks(true))
}

/// A session of the default tier.
fn open(stats: &Registry, label: &'static str) -> Session {
	stats.tier(Tier::default()).session(info(label))
}

fn drain(stats: &Registry) -> Report {
	let mut report = Report::default();
	stats.report(&mut report, Instant::now());
	report
}

#[test]
fn tier_limit_survives_retirement_and_applies_to_retags() {
	let mut config = Config::new();
	assert_eq!(config.max_tiers, 64);
	config.max_tiers = 1;
	let registry = Registry::new(config.clone());
	let clone = registry.clone();
	let edge = named("edge");
	let session = registry.try_tier(edge.clone()).unwrap().session(info("a"));
	assert!(!session.try_retag(named("other"), path("b"), None));
	assert_eq!(presence(&registry, &edge).active(), 1);
	session.retag(named("other"), path("b"), None);
	assert_eq!(presence(&registry, &Tier::default()).active(), 1);
	drop(session);
	assert_eq!(drain(&registry).sessions.len(), 2);
	assert!(clone.try_tier(edge.clone()).is_some());
	assert!(clone.try_tier(Tier::default()).is_some());
	for i in 0..128 {
		let new = Tier::new(Path::new(&format!("tier-{i}")).unwrap());
		assert!(clone.try_tier(new.clone()).is_none());
		drop(clone.tier(new).session(info("c")));
	}
	assert_eq!(drain(&registry).sessions.len(), 1);
	let totals = registry.snapshot().sessions();
	assert_eq!(totals.len(), 2);
	assert_eq!(totals[0].0, Tier::default());
	assert_eq!(totals[0].1.sessions_started, 129);
	assert_eq!(totals[1].0, edge);

	config.max_tiers = 0;
	let full = Registry::new(config.clone());
	assert!(full.try_tier(named("edge")).is_none());
	assert!(full.try_tier(Tier::default()).is_some());
	for stats in [Registry::aggregate(config), Registry::disabled()] {
		assert!(stats.try_tier(named("edge")).is_some());
	}
}

/// The tier's counters for `demo/bbb`, creating the tier slot if absent.
fn tier_counters(stats: &Registry, tier: &Tier) -> Arc<TierCounters> {
	stats.entry(path("demo/bbb"), tier).expect("entry")
}

/// The tier's egress of `demo/bbb`.
fn egress(stats: &Registry, tier: &Tier) -> Traffic {
	tier_counters(stats, tier).publisher.snapshot()
}

/// The [`Presence`] for `(tier, label)`, or `None` if absent.
fn session_snapshot(stats: &Registry, tier: &Tier, label: &'static str) -> Option<Presence> {
	let sessions = stats.shared().sessions.lock();
	let counters = sessions.get(tier)?.get(&(Path::empty(), path(label)))?;
	Some(counters.snapshot(Instant::ZERO).0)
}

/// The sessions `(tier, label)` started and ended.
fn started_ended(stats: &Registry, tier: &Tier, label: &'static str) -> Option<(u64, u64)> {
	session_snapshot(stats, tier, label).map(|presence| (presence.sessions_started, presence.sessions_ended))
}

/// The snapshot's presence for `tier`.
fn presence(stats: &Registry, tier: &Tier) -> Presence {
	let sessions = stats.snapshot().sessions();
	sessions.into_iter().find(|(at, _)| at == tier).expect("sessions row").1
}

fn wire_bytes(row: &Presence) -> (u64, u64) {
	(row.wire_tx, row.wire_rx)
}

fn counters(sent: u64, received: u64) -> crate::transport::Wire {
	let wire = crate::transport::Wire::new();
	wire.set_sent_bytes(sent);
	wire.set_received_bytes(received);
	wire
}

fn json(value: impl serde::Serialize) -> serde_json::Value {
	serde_json::to_value(value).unwrap()
}

fn parse<T: serde::de::DeserializeOwned>(json: serde_json::Value) -> T {
	serde_json::from_value(json).unwrap()
}

#[test]
fn wire_deltas_follow_label_and_tier_changes() {
	let registry = test_stats();
	let old = named("old");
	let new = named("new");
	let session = registry.tier(old.clone()).session(info("room"));
	let bytes = counters(10, 20);
	let _wire = session.wire(bytes.clone());
	let report = drain(&registry);
	assert_eq!(report.sessions.len(), 1);
	assert_eq!(report.sessions[0].label.as_str(), "room");
	assert_eq!(report.sessions[0].tier, old);
	assert_eq!(wire_bytes(&report.sessions[0].presence), (10, 20));
	bytes.set_sent_bytes(15);
	bytes.set_received_bytes(27);
	let ms = Duration::from_millis;
	bytes.set_credit_stalls(2, ms(3));
	bytes.set_credit_held(ms(4), ms(1));
	bytes.set_lost_bytes(3);
	bytes.set_congestion_blocked(ms(6), ms(2));
	session.retag(new.clone(), path("hall"), None);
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
		assert_eq!(wire_bytes(&row.presence), expected);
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
	let session = open(&registry, "room");
	let bytes = crate::transport::Wire::new();
	let _wire = session.wire(bytes.clone());
	for (reading, expected) in [((20, 30), (20, 30)), ((3, 4), (20, 30)), ((8, 10), (25, 36))] {
		bytes.set_sent_bytes(reading.0);
		bytes.set_received_bytes(reading.1);
		let report = drain(&registry);
		assert_eq!(wire_bytes(&report.sessions[0].presence), expected);
	}
}

#[test]
fn wire_guards_hold_the_session_until_the_final_reading() {
	let registry = test_stats();
	let session = open(&registry, "room");
	let wire = session.wire(counters(19, 23));
	drop(session);
	assert_eq!(drain(&registry).sessions[0].presence.active(), 1);
	drop(wire);
	let report = drain(&registry);
	assert!(report.sessions[0].closed);
	assert_eq!(report.sessions[0].presence.active(), 0);
	assert_eq!(wire_bytes(&report.sessions[0].presence), (19, 23));
}

#[kio::test]
async fn ingress_publisher_ids_are_refcounted_and_retagged() {
	let registry = test_stats();
	let publisher = |id: &str| {
		registry
			.tier(Tier::default())
			.session(SessionInfo::new(path("label")).with_publisher(Some(id.to_owned())))
	};
	let first = publisher("alpha");
	let second = publisher("beta");
	let shared = publisher("beta");
	let first_p1 = first.ingress(path("p1")).announce();
	let first_p2 = first.ingress(path("p2")).announce();
	let second_p1 = second.ingress(path("p1")).announce();
	let shared_p1 = shared.ingress(path("p1")).announce();
	let publishers = |report: &Report, path: &Path| {
		report
			.traffic
			.iter()
			.find(|entry| &entry.path == path)
			.expect("path row")
			.publishers
			.clone()
	};
	let report = drain(&registry);
	assert_eq!(publishers(&report, &path("p1")), ["alpha", "beta"]);
	assert_eq!(publishers(&report, &path("p2")), ["alpha"]);

	first.retag(Tier::default(), path("label"), Some("gamma".into()));
	let report = drain(&registry);
	assert_eq!(publishers(&report, &path("p1")), ["beta", "gamma"]);
	assert_eq!(publishers(&report, &path("p2")), ["gamma"]);
	drop(first_p1);
	let report = drain(&registry);
	assert_eq!(publishers(&report, &path("p1")), ["beta"]);
	drop(second_p1);
	let report = drain(&registry);
	assert_eq!(publishers(&report, &path("p1")), ["beta"]);
	drop(shared_p1);
	let report = drain(&registry);
	assert!(publishers(&report, &path("p1")).is_empty());
	drop(first_p2);
	assert!(publishers(&drain(&registry), &path("p2")).is_empty());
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
	let session = open(&registry, "old");
	let kernel = Arc::new(std::sync::atomic::AtomicU64::new(5));
	let wire = session.wire(crate::transport::Wire::from_source(Kernel(kernel.clone())));
	let row = |report: &Report, label: &str| {
		let row = report.sessions.iter().find(|row| row.label.as_str() == label).unwrap();
		wire_bytes(&row.presence)
	};
	assert_eq!(row(&drain(&registry), "old"), (5, 10));
	kernel.store(9, Relaxed);
	assert_eq!(row(&drain(&registry), "old"), (9, 18));

	kernel.store(12, Relaxed);
	session.retag(Tier::default(), path("new"), None);
	kernel.store(20, Relaxed);
	let report = drain(&registry);
	assert_eq!(row(&report, "old"), (12, 24));
	assert_eq!(row(&report, "new"), (8, 16));

	kernel.store(21, Relaxed);
	drop(wire);
	assert_eq!(row(&drain(&registry), "new"), (9, 18));
}

#[test]
fn credit_only_counters_exclude_payload_from_wire_overhead() {
	let registry = test_stats();
	let session = open(&registry, "root");
	let wire = crate::transport::Wire::without_bytes();
	let _wire = session.wire(wire.clone());
	wire.set_sent_bytes(13);
	wire.set_received_bytes(17);
	assert_eq!((wire.sent_bytes(), wire.received_bytes()), (0, 0));
	let us = Duration::from_micros;
	wire.set_credit_stalls(2, us(30));
	wire.set_credit_held(us(40), us(10));
	session.egress(path("demo/bbb")).meter().bytes(7);
	let report = drain(&registry);
	let row = &report.sessions[0].presence;
	assert_eq!((row.credit_stalls, row.credit_stalled_us), (2, 30));
	assert_eq!((row.credit_held_readers_us, row.credit_held_evicted_us), (40, 10));
	assert_eq!(row.sent_bytes, 7);
	assert_eq!((row.wire_tx, row.wire_rx, row.transmitted_bytes), (0, 0, Some(0)));
}

#[test]
fn shared_context_pairs_payload_with_its_own_connection() {
	for measured_first in [true, false] {
		let registry = test_stats();
		let session = open(&registry, "root");
		let measured = counters(11, 0);
		let credit = crate::transport::Wire::without_bytes();
		let publisher = session.clone().with_wire(Some(measured.clone()));
		let other = session.clone().with_wire(Some(credit.clone()));
		let _guards = if measured_first {
			[session.wire(measured), session.wire(credit)]
		} else {
			[session.wire(credit), session.wire(measured)]
		};
		publisher.egress(path("demo")).meter().bytes(5);
		other.egress(path("demo")).meter().bytes(7);
		let report = drain(&registry);
		let row = &report.sessions[0].presence;
		assert_eq!((row.wire_tx, row.sent_bytes, row.transmitted_bytes), (11, 12, Some(5)));
	}
}

/// Payload counts as transmitted only on a context a wire counter reports, so a label that
/// also serves requests, which have none, never reads their payload as missing overhead.
#[test]
fn transmitted_bytes_counts_only_beside_a_wire() {
	let registry = test_stats();
	let tier = registry.tier(Tier::default());
	let request = tier.request(info("root"));
	request.egress(path("demo/bbb")).meter().bytes(7);
	let session = tier.session(info("root"));
	let _wire = session.wire(crate::transport::Wire::new());
	session.egress(path("demo/bbb")).meter().bytes(5);
	let report = drain(&registry);
	let row = report.sessions.iter().find(|row| row.label.as_str() == "root").unwrap();
	assert_eq!((row.presence.sent_bytes, row.presence.transmitted_bytes), (12, Some(5)));
}

#[kio::test]
async fn outcomes_follow_the_final_label_and_end_once() {
	let registry = test_stats();
	let label = path("room");
	let handle = registry.tier(Tier::default());
	let mut outcomes = registry.outcomes(&label).unwrap();
	let endpoint = Endpoint::new("/live", "quic");
	drop(handle.session(SessionInfo::new(&label)));
	let session = handle.session(info("").with_endpoint(endpoint.clone()));
	let clone = session.clone();
	session.retag(Tier::default(), &label, None);
	session.end(&crate::Error::IdleTimeout);
	drop(session);
	let noop = kio::Waiter::noop();
	assert!(outcomes.poll_next(&noop).is_pending());
	kio::clock::sleep(Duration::from_millis(250)).await;
	drop(clone);
	let std::task::Poll::Ready(Outcome::Failed {
		reason,
		duration_ms,
		endpoint: got,
		..
	}) = outcomes.poll_next(&noop)
	else {
		panic!("missing abnormal end")
	};
	assert_eq!(reason, Failure::IdleTimeout);
	assert_eq!(duration_ms, 250);
	assert_eq!(got, Some(endpoint));
	assert!(outcomes.poll_next(&noop).is_pending());
	drop(outcomes);
	assert!(registry.shared().outcomes.lock().is_empty());
}

/// Every session error a peer or this side can end with maps to one kind, or to a clean end.
#[test]
fn each_session_error_has_its_failure_kind() {
	use crate::{Error, SessionError};
	for (err, kind) in [
		(SessionError::Cancel, None),
		(SessionError::GoawayTimeout, None),
		(SessionError::Expired, Some(Failure::Expired)),
		(SessionError::ProtocolViolation, Some(Failure::ProtocolViolation)),
		(SessionError::Unauthorized, Some(Failure::Unauthorized)),
		(SessionError::MalformedAuthToken, Some(Failure::Unauthorized)),
		(SessionError::TooManyRequests, Some(Failure::TooManyRequests)),
		(SessionError::Internal, Some(Failure::Application)),
		(SessionError::Timeout, Some(Failure::Application)),
		(SessionError::Version, Some(Failure::Application)),
		(SessionError::Unsupported, Some(Failure::Application)),
		(SessionError::App(7), Some(Failure::Application)),
		(SessionError::Unknown(33), Some(Failure::Application)),
	] {
		assert_eq!(Failure::of(&Error::Session(err.clone())), kind, "{err:?}");
	}
	// Local errors map through the code the peer is sent.
	for (err, kind) in [
		(Error::IdleTimeout, Failure::IdleTimeout),
		(Error::Transport("lost".into()), Failure::Transport),
		(Error::Expired, Failure::Expired),
		(Error::UnexpectedMessage, Failure::ProtocolViolation),
		(Error::Stream(crate::StreamError::Unauthorized), Failure::Unauthorized),
		(Error::TooManyRequests, Failure::TooManyRequests),
		(Error::Dropped, Failure::Application),
	] {
		assert_eq!(Failure::of(&err), Some(kind), "{err:?}");
	}
}

/// A kind's wire string is its stable name, and one from a newer node reads as `application`.
#[test]
fn failure_kinds_round_trip_and_tolerate_new_ones() {
	for &kind in Failure::ALL {
		assert_eq!(json(kind), kind.as_str());
		assert_eq!(parse::<Failure>(json(kind)), kind);
	}
	assert_eq!(parse::<Failure>("future".into()), Failure::Application);
	assert!(serde_json::from_str::<Failure>("7").is_err());
}

/// Each kind keeps its own count on individual records, overflow summaries, and snapshots.
#[kio::test]
async fn failures_keep_their_kind_past_the_overflow() {
	let registry = test_stats();
	let mut outcomes = registry.outcomes(path("room")).unwrap();
	let ends = [
		(crate::SessionError::ProtocolViolation, Failure::ProtocolViolation),
		(crate::SessionError::Unauthorized, Failure::Unauthorized),
		(crate::SessionError::TooManyRequests, Failure::TooManyRequests),
		(crate::SessionError::Internal, Failure::Application),
	];
	// 32 records an interval, then 8 more to summarize.
	for _ in 0..10 {
		for (err, _) in &ends {
			let session = open(&registry, "room");
			session.end(&crate::Error::Session(err.clone()));
		}
	}
	let noop = kio::Waiter::noop();
	for index in 0..32 {
		let std::task::Poll::Ready(Outcome::Failed { reason, .. }) = outcomes.poll_next(&noop) else {
			panic!("missing failure {index}")
		};
		assert_eq!(reason, ends[index % ends.len()].1);
	}
	assert!(outcomes.poll_next(&noop).is_pending());
	let Some(Outcome::Summary { failed, .. }) = outcomes.flush() else {
		panic!("missing summary")
	};
	let total = presence(&registry, &Tier::default()).sessions_failed;
	for (_, kind) in ends {
		assert_eq!((failed.count(kind), total.count(kind)), (2, 10), "{kind:?}");
	}
	assert!(failed.regressed(&total));
	assert!(!total.regressed(&failed));
	let mut sum = failed;
	sum.add(failed);
	assert_eq!(sum.count(Failure::TooManyRequests), 4);
}

#[test]
fn outcomes_survive_clones_tier_changes_and_pruning() {
	let stats = test_stats();
	let handle = stats.tier(named("gateway"));
	handle.refuse(Refusal::new(path("root"), RefusalKind::Forbidden));
	let session = handle.session(info("root"));
	let clone = session.clone();
	session.retag(named("next"), path("root"), None);
	// A reconnect's later end replaces an earlier one.
	clone.end(&crate::Error::Transport("lost".into()));
	session.end(&crate::Error::IdleTimeout);
	drop(clone);
	drop(session);
	let before = stats.snapshot();
	let gateway = presence(&stats, &named("gateway"));
	assert_eq!(gateway.sessions_refused.forbidden, 1);
	assert_eq!(gateway.sessions_failed, Failures::default());
	let next = presence(&stats, &named("next"));
	assert_eq!(next.sessions_failed.idle_timeout, 1);
	assert_eq!(next.sessions_failed.transport, 0);
	assert_eq!(next.active(), 0);
	drain(&stats);
	let after = stats.snapshot();
	assert_eq!(before.sessions(), after.sessions(), "retirement keeps outcomes once");
}

/// A disconnected session is counted as ended, with its failure, while clones of its context
/// live on, and neither their drop nor a late tier change counts it again.
#[cfg(feature = "_relay")]
#[test]
fn a_disconnect_ends_the_session_once() {
	let stats = test_stats();
	let session = open(&stats, "root");
	let held = session.clone();
	session.end(&crate::Error::IdleTimeout);
	session.disconnect();
	session.disconnect();
	drop(session);

	let ended = |stats: &Registry| {
		let sessions = stats.snapshot().sessions();
		assert_eq!(sessions.len(), 1);
		let presence = sessions[0].1;
		let failed = presence.sessions_failed.idle_timeout;
		(presence.sessions_started, presence.sessions_ended, failed)
	};
	assert_eq!(ended(&stats), (1, 1, 1));
	held.retag(named("next"), path("root"), None);
	drop(held);
	assert_eq!(ended(&stats), (1, 1, 1));
}

#[test]
fn every_refusal_kind_counts_and_round_trips() {
	let registry = Registry::new(Default::default());
	let handle = registry.tier(Tier::default());
	for (index, kind) in RefusalKind::ALL.iter().copied().enumerate() {
		for _ in 0..=index {
			handle.refuse(Refusal::new(crate::Path::empty(), kind));
		}
	}
	let counts = registry.snapshot().sessions()[0].1.sessions_refused;
	let mut sum = counts;
	sum.add(counts);
	for (index, kind) in RefusalKind::ALL.iter().copied().enumerate() {
		let count = index as u64 + 1;
		assert_eq!(counts.count(kind), count, "{kind:?}");
		assert_eq!(sum.count(kind), 2 * count, "{kind:?}");

		let name = serde_json::json!(kind.as_str());
		assert_eq!(json(kind), name);
		assert_eq!(parse::<RefusalKind>(name), kind);

		// The struct's fields are named as its kinds, and each going backwards alone is a reset.
		let mut less = json(counts);
		less[kind.as_str()] = (count - 1).into();
		let less: Refusals = parse(less);
		assert_eq!(less.count(kind), count - 1);
		assert!(less.regressed(&counts), "{kind:?}");
		assert!(!counts.regressed(&less), "{kind:?}");
	}
	assert_eq!(parse::<RefusalKind>("future".into()), RefusalKind::Refused);
}

/// Each label's sessions row carries the most any one of its sessions held against each
/// cap, which a slot released does not lower and a rollup does not sum.
#[test]
fn sessions_report_their_peaks_against_the_caps() {
	use crate::session::Slots;

	let stats = test_stats();
	let tier = stats.tier(Tier::default());
	let (s1, s2) = (tier.session(info("acme")), tier.session(info("acme")));
	let announces = Slots::new(10).with_stats(&s1, Cap::Announces);
	let subscriptions = Slots::new(10).with_stats(&s2, Cap::Subscriptions);
	let tracks = Slots::new(10).with_stats(&s2, Cap::Tracks);
	let other = Slots::new(10).with_stats(&s2, Cap::Announces);

	let held: Vec<_> = (0..3).map(|_| announces.acquire().unwrap()).collect();
	drop(held);
	let _one = announces.acquire().unwrap();
	let _subs: Vec<_> = (0..5).map(|_| subscriptions.acquire().unwrap()).collect();
	let _tracks: Vec<_> = (0..7).map(|_| tracks.acquire().unwrap()).collect();
	let _two: Vec<_> = (0..2).map(|_| other.acquire().unwrap()).collect();

	let presence = presence(&stats, &Tier::default());
	assert_eq!(presence.announces_peak, 3, "the peak of one session, not the sum");
	assert_eq!(presence.subscriptions_peak, 5);
	assert_eq!(presence.tracks_peak, 7);

	let mut lower = Presence {
		tracks_peak: 4,
		..Default::default()
	};
	lower.add(presence);
	assert_eq!(lower.tracks_peak, 7);
	assert_eq!(parse::<Presence>(json(presence)), presence);
}

/// A session moving tiers brings the slots it still holds to the new tier's peak, but
/// not the old tier's history.
#[test]
fn a_tier_change_carries_the_slots_still_held() {
	use crate::session::Slots;

	let stats = test_stats();
	let session = open(&stats, "acme");
	let subscriptions = Slots::new(10).with_stats(&session, Cap::Subscriptions);
	let mut held: Vec<_> = (0..5).map(|_| subscriptions.acquire().unwrap()).collect();
	held.truncate(3);

	let gold = named("gold");
	session.retag(gold.clone(), path("acme"), None);

	assert_eq!(presence(&stats, &Tier::default()).subscriptions_peak, 5);
	let held = presence(&stats, &gold).subscriptions_peak;
	assert_eq!(held, 3, "the new tier sees what is still held");
}

#[test]
fn report_reuses_capacity() {
	// A reused report is cleared, not appended to, and keeps its buffers.
	let stats = test_stats();
	let ctx = open(&stats, "root");
	let _scopes: Vec<_> = (0..8)
		.map(|i| ctx.egress(crate::Path::new(format!("b/{i}").as_str()).unwrap()))
		.collect();

	let mut report = drain(&stats);
	assert_eq!(report.traffic.len(), 8);
	assert_eq!(report.sessions.len(), 1);
	let (traffic, sessions) = (report.traffic.as_ptr(), report.sessions.as_ptr());

	stats.report(&mut report, Instant::now());
	assert_eq!(report.traffic.len(), 8, "refilled, not appended");
	assert_eq!(report.sessions.len(), 1);
	assert_eq!(report.traffic.as_ptr(), traffic, "traffic buffer reused");
	assert_eq!(report.sessions.as_ptr(), sessions, "sessions buffer reused");
}

#[test]
fn control_body_totals_follow_retags_and_survive_retirement() {
	let registry = Registry::new(Default::default());
	let first = named("internal");
	let second = named("edge");
	let context = registry.tier(first.clone()).session(info(""));
	context.control(Message::Announce, 17, false);
	context.retag(second.clone(), path(""), None);
	context.control(Message::TrackInfo, 23, true);
	let mut received = Totals::default();
	(received.rx, received.rx_messages) = (23, 1);
	let mut sent = Totals::default();
	(sent.tx, sent.tx_messages) = (17, 1);
	let expected = vec![(second, Message::TrackInfo, received), (first, Message::Announce, sent)];
	assert_eq!(registry.snapshot().control(), expected);
	drop(context);
	registry.report(&mut Report::default(), Instant::now());
	assert_eq!(registry.snapshot().control(), expected);
	assert_eq!(registry.snapshot().control(), expected, "scrapes do not drain totals");
}

#[test]
fn snapshot_preserves_retired_counters() {
	let stats = test_stats();
	let tier = Tier::default();
	let live = open(&stats, "live");
	let scope = live.egress(path("live/video"));
	let _live_sub = scope.subscribe();
	for _ in 0..2 {
		let session = open(&stats, "retired");
		let scope = session.egress(path("retired/video"));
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
	let sessions = presence(&stats, &tier);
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
fn excluded_egress_isolated_by_prefix_side_and_tier() {
	let tier = Tier::default();
	let mut config = Config::new().with_tracks(true);
	let all = config.track_excluded_egress(".stats".parse().unwrap(), tier.clone());
	let node = config.track_excluded_egress(".stats/node".parse().unwrap(), tier.clone());
	let observed = node.clone();
	let stats = Registry::new(config);
	let session = open(&stats, "peer");
	let mut scope = session.egress(path(".stats/node")).track("data");
	let _subscription = scope.subscribe();
	let _announce = scope.announce();
	scope.fetch();
	scope.meter().datagram(100);
	session.ingress(path(".stats/node")).meter().bytes(200);
	session.egress(path(".stats2")).meter().bytes(7);
	assert_eq!(all.bytes(), 0);

	let bill = scope.bill();
	scope.meter().bytes(300);
	bill.deliver(11);
	assert_eq!(observed.bytes(), 11);
	session.egress(path(".stats/other")).meter().bytes(5);
	session.retag(named("other"), path("peer"), None);
	bill.deliver(400);
	assert_eq!((all.bytes(), node.bytes()), (16, 11));
	assert!(session.tracks().is_empty());

	let report = drain(&stats);
	assert_eq!(report.traffic.len(), 1);
	assert_eq!(report.traffic[0].path, path(".stats2"));
	assert_eq!(report.traffic[0].publisher.bytes, 7);
	assert_eq!(report.sessions.len(), 2);
	for row in report.sessions {
		assert_eq!(row.presence.received_bytes, 0);
		assert_eq!(row.presence.sent_bytes, if row.tier == tier { 7 } else { 0 });
	}
	session.retag(tier, path("peer"), None);
	bill.deliver(3);
	assert_eq!((all.bytes(), node.bytes(), observed.bytes()), (19, 14, 14));
}

#[test]
fn aggregate_retags_excluded_egress_without_reopening_the_session() {
	let mut config = Config::new();
	let total = config.track_excluded_egress(".stats".parse().unwrap(), Tier::default());
	let stats = Registry::aggregate(config);
	let session = stats.tier(named("other")).session(info(""));
	let scope = session.egress(path(".stats/node"));
	scope.meter().bytes(10);
	session.retag(Tier::default(), Path::empty(), None);
	scope.meter().bytes(3);
	assert_eq!(total.bytes(), 3);
	let presence = stats.snapshot().sessions()[0].1;
	assert_eq!(
		(presence.sessions_started, presence.sessions_ended, presence.sent_bytes),
		(1, 0, 0)
	);
}

/// A disabled registry, like a default session, allocates no shared state: every handle is
/// empty, and each count, wire reading, refusal, and failure is dropped.
#[test]
fn disabled_stats_are_noop() {
	assert!(!Registry::default().is_enabled());
	assert!(Session::default().inner.is_none());
	let stats = Registry::disabled();
	stats
		.tier(Tier::default())
		.refuse(Refusal::new(path("root"), RefusalKind::Refused));
	for ctx in [open(&stats, "root"), Session::default()] {
		let scope = ctx.egress(path("demo/bbb"));
		scope.meter().bytes(100);
		let _guard = scope.announce();
		let _sub = scope.subscribe();
		scope.fetch();
		let wire = ctx.wire(counters(5, 7));
		assert!(drain(&stats).sessions.is_empty());
		drop(wire);
		ctx.end(&crate::Error::Expired);
	}
	let report = drain(&stats);
	assert!(report.traffic.is_empty() && report.sessions.is_empty());
	let snap = stats.snapshot();
	assert!(snap.traffic().is_empty() && snap.sessions().is_empty());
}

#[kio::test]
async fn retag_moves_subsequent_traffic() {
	let stats = test_stats();
	let gold = named("gold");
	let ctx = open(&stats, "acme");
	let scope = ctx.egress(path("demo/bbb"));
	let clone = scope.clone();

	let before = scope.meter();
	let sub = scope.subscribe();
	let announce = scope.announce();
	before.bytes(10);

	ctx.retag(gold.clone(), path("acme"), None);
	// A meter handed out earlier keeps its tier; everything after moves.
	before.bytes(1);
	scope.meter().bytes(5);
	clone.meter().bytes(7);
	let sub2 = scope.subscribe();
	scope.fetch();

	drop(sub);
	drop(sub2);
	drop(announce);

	let old = egress(&stats, &Tier::default());
	let new = egress(&stats, &gold);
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

/// A nested exclusion skips the name at every depth, whatever the session's root, and a
/// session's rows stay under its root across a retag.
#[test]
fn nested_exclusion_covers_every_depth() {
	let config = Config::new().with_exclude_nested(".stats".parse().unwrap());
	let aggregate = Registry::aggregate(config.clone());
	open(&aggregate, "x").egress(path("a/.stats/node")).meter().bytes(1);
	assert_eq!(
		aggregate.snapshot().traffic[&Tier::default()][Role::Publisher.idx()].bytes,
		0
	);

	let stats = Registry::new(config);
	let tier = Tier::default();
	let rooted = stats.tier(tier.clone()).session(info("x").with_root(path("a")));
	let unrooted = open(&stats, "x");
	rooted.egress(path("a/.stats/node")).meter().bytes(1);
	rooted.egress(path("a/b/.stats/node")).meter().bytes(2);
	unrooted.egress(path(".stats/node")).meter().bytes(4);
	unrooted.egress(path("a/.stats/node")).meter().bytes(8);
	unrooted.egress(path("a/.statsish/node")).meter().bytes(32);
	rooted.retag(tier.clone(), path("y"), None);
	rooted.egress(path("a/live")).meter().bytes(16);

	let report = drain(&stats);
	let mut traffic: Vec<_> = report
		.traffic
		.iter()
		.map(|row| (row.path.as_str(), row.publisher.bytes))
		.collect();
	traffic.sort();
	assert_eq!(traffic, [("a/.statsish/node", 32), ("a/live", 16)]);
	let mut sessions: Vec<_> = report
		.sessions
		.iter()
		.map(|row| (row.root.as_str(), row.label.as_str(), row.presence.sent_bytes))
		.collect();
	sessions.sort();
	assert_eq!(sessions, [("", "x", 32), ("a", "x", 0), ("a", "y", 16)]);
}

/// A level beneath an excluded name is the one above it, and no session's reach holds the whole
/// node's.
#[test]
fn an_excluded_path_stands_for_the_level_above() {
	let stats = Registry::new(Config::new().with_exclude_nested(".stats".parse().unwrap()));
	let levels = || drain(&stats).levels;
	for root in ["", ".stats", ".stats/node/a"] {
		let session = stats.tier(Tier::default()).session(info("x").with_root(path(root)));
		assert!(session.level(path(root)).is_none());
		assert_eq!(levels(), [], "{root}");
	}
	let session = stats
		.tier(Tier::default())
		.session(info("x").with_root(path("a/.stats/node/b")));
	assert_eq!(levels(), [path("a")]);
	let held = session.level(path("c/d/.stats")).unwrap();
	assert_eq!(held.path(), &path("c/d"));
	drop(session);
	assert_eq!(levels(), [path("c/d")]);
	drop(held);
	let _whole = stats.level(path(".stats/node"));
	assert_eq!(levels(), [Path::empty()]);
	assert!(Session::default().level(path("a")).is_none());
}

/// Naming ever more paths grows neither the entries nor a report, and every byte is still
/// counted, at or beneath whichever level was held.
#[test]
fn endless_paths_roll_up_exactly() {
	const MAX: usize = 4;
	let stats = Registry::new(Config::new().with_max_entries_per_prefix(MAX));
	let peer = open(&stats, "peer");
	let tenant = stats
		.tier(Tier::default())
		.session(info("tenant").with_root(path("tenant")));
	let room = stats.level(path("tenant/room"));
	let mut levels = drain(&stats).levels;
	levels.sort();
	assert_eq!(
		levels,
		[path("tenant"), path("tenant/room")],
		"a session holds its own root's"
	);

	let mut scopes = Vec::new();
	for index in 0..500 {
		for (session, prefix) in [
			(&peer, "other"),
			(&peer, "tenant/room"),
			(&tenant, "tenant/room"),
			(&tenant, "tenant"),
		] {
			let scope = session.egress(Path::new(&format!("{prefix}/{index}/secret")).unwrap());
			scope.meter().bytes(1);
			scopes.push(scope);
		}
	}
	let beneath = |report: &Report, prefix: &str| {
		let rows = report
			.traffic
			.iter()
			.filter(|row| row.path.has_prefix(&Path::new(prefix).unwrap()));
		rows.map(|row| row.publisher.bytes).sum::<u64>()
	};
	let report = drain(&stats);
	assert!(report.traffic.len() < 5 * MAX, "{} rows", report.traffic.len());
	assert_eq!(beneath(&report, ""), 2000);
	assert_eq!(beneath(&report, "tenant"), 1500);
	assert_eq!(beneath(&report, "tenant/room"), 1000);

	// Room comes back as rows end, and the totals outlive them.
	drop((scopes, room));
	drain(&stats);
	assert!(drain(&stats).traffic.is_empty());
	peer.egress(path("other/late/secret")).meter().bytes(1);
	assert_eq!(drain(&stats).traffic[0].path, path("other/late/secret"));
	assert_eq!(
		stats.snapshot().traffic[&Tier::default()][Role::Publisher.idx()].bytes,
		2001
	);
	drop(tenant);
	assert_eq!(drain(&stats).levels, []);
}

#[test]
fn retag_back_counts_bytes_once() {
	let stats = test_stats();
	let tier = Tier::default();
	let session = open(&stats, "a");
	let meter = session.ingress(path("a/live")).meter();
	meter.bytes(1);
	session.retag(tier.clone(), path("b"), None);
	meter.bytes(2);
	session.retag(tier.clone(), path("a"), None);
	meter.bytes(4);

	let received = |label| session_snapshot(&stats, &tier, label).unwrap().received_bytes;
	assert_eq!((received("a"), received("b")), (5, 2));
}

#[test]
fn session_bytes_outlive_the_session() {
	let stats = test_stats();
	let tier = Tier::default();
	let session = open(&stats, "acme");
	let meter = session.egress(path("acme/live")).meter();
	meter.bytes(3);
	drop(session);

	let mut report = drain(&stats);
	assert!(!report.sessions[0].closed, "a live meter keeps its label's row open");
	meter.datagram(4);
	drop(meter);

	stats.report(&mut report, Instant::now());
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
	let at = |secs| Instant::ZERO.saturating_add(Duration::from_secs(secs));
	let activity = |secs| stats.snapshot_at(at(secs)).activity[&tier];
	let both = |idle, active| Activity { idle, active };

	let quiet = open(&stats, "acme");
	let busy = open(&stats, "acme");
	let _request = stats.tier(tier.clone()).request(info("acme"));
	let meter = busy.egress(path("acme/live")).meter();
	let _held = quiet.ingress(path("acme/other")).meter();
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
	busy.retag(tier.clone(), path("other"), None);
	assert_eq!(activity(12), both(1, 1), "a move before a retag is still seen after it");
	busy.retag(tier.clone(), path("acme"), None);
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
fn subscribers_follow_sessions_across_broadcasts_and_retags() {
	let stats = test_stats();
	let tier = stats.tier(Tier::default());
	let info = || info("room");
	let count = |label| session_snapshot(&stats, &Tier::default(), label).unwrap().subscribers;
	let a = tier.session(info());
	let b = tier.session(info());
	let first = path("room/one");
	let second = path("room/two");
	let _publishing = a.ingress(first.clone()).subscribe();
	let _request = tier.request(info()).egress(first.clone()).subscribe();
	let _excluded = b.egress(path(".stats/node")).subscribe();
	assert_eq!(count("room"), Some(0));

	let audio = a.egress(first.clone()).subscribe();
	let video = a.egress(first.clone()).subscribe();
	let other = a.egress(second.clone()).subscribe();
	assert_eq!(count("room"), Some(1));
	let peer = b.egress(second).subscribe();
	assert_eq!(count("room"), Some(2));
	drop((audio, other));
	assert_eq!(count("room"), Some(2));
	a.retag(Tier::default(), path("new"), None);
	assert_eq!((count("room"), count("new")), (Some(1), Some(1)));
	drop((video, peer));
	assert_eq!((count("room"), count("new")), (Some(0), Some(0)));
}

#[test]
fn a_track_lists_while_its_session_holds_and_uses_it() {
	let stats = tracked_stats();
	let ctx = open(&stats, "root");
	let key = path("demo/bbb");
	let _ingress = ctx.ingress(key.clone()).track("data").subscribe();
	let _excluded = ctx.egress(path(".stats/node")).track("data").subscribe();
	assert!(ctx.tracks().is_empty(), "ingress and excluded paths list nothing");

	// A lookup alone, as a peer asking about the track holds, lists nothing.
	let scope = ctx.egress(key.clone()).track("data");
	assert_eq!(ctx.track(&key, "data"), None);
	let subscription = scope.subscribe();
	let entry = ctx.track(&key, "data").expect("subscribed");
	assert_eq!((entry.path.as_str(), &*entry.name), ("demo/bbb", "data"));
	assert_eq!(
		entry.egress,
		TrackTraffic {
			subscriptions: 1,
			..Default::default()
		}
	);
	assert_eq!(ctx.track(&key, "other"), None);
	assert_eq!(ctx.tracks(), vec![entry]);

	let mut meter = scope.meter().with_group();
	meter.frames(2);
	meter.bytes(10);
	drop(subscription);
	let egress = ctx.track(&key, "data").expect("sent on, and still held").egress;
	assert_eq!(
		egress,
		TrackTraffic {
			subscriptions: 0,
			bytes: 10,
			frames: 2,
			groups: 1,
			datagrams: 0,
		}
	);
	drop((scope, meter));
	assert!(ctx.tracks().is_empty());
	let inner = ctx.inner.as_ref().expect("tagged");
	let tracks = inner.tracks.as_ref().expect("kept apart");
	assert!(tracks.lock().unwrap().is_empty(), "the session forgets the track");

	// A later subscription starts from zero.
	let scope = ctx.egress(key.clone()).track("data");
	let _subscription = scope.subscribe();
	assert_eq!(ctx.track(&key, "data").unwrap().egress.bytes, 0);
}

/// A held track lists only while it has an open subscription or has sent payload: one whose
/// subscription closed with nothing sent lists no all-zero row, and one that sent does.
#[test]
fn a_held_track_lists_only_once_it_sent_after_its_subscription_closed() {
	let stats = tracked_stats();
	let ctx = open(&stats, "root");
	let key = path("demo/bbb");
	let idle = ctx.egress(key.clone()).track("idle");
	drop(idle.subscribe());
	let sent = ctx.egress(key.clone()).track("sent");
	let subscription = sent.subscribe();
	sent.meter().bytes(10);
	drop(subscription);

	assert_eq!(ctx.track(&key, "idle"), None, "held, but nothing open or sent");
	let entry = ctx.track(&key, "sent").expect("held, and sent on");
	assert_eq!(
		entry.egress,
		TrackTraffic {
			bytes: 10,
			..Default::default()
		}
	);
	assert_eq!(ctx.tracks(), vec![entry]);
	drop((idle, sent));
	assert!(ctx.tracks().is_empty());
}

#[test]
fn stream_and_datagram_readers_of_a_name_share_one_entry() {
	let stats = tracked_stats();
	let raw = || egress(&stats, &Tier::default());
	let ctx = open(&stats, "root");
	let key = path("demo/bbb");
	let broadcast = ctx.egress(key.clone());
	let stream = broadcast.track("audio");
	let datagrams = broadcast.track("audio");

	let _subscription = stream.subscribe();
	let reading = datagrams.read_datagrams();
	datagrams.meter().datagram(7);
	let egress = ctx.track(&key, "audio").unwrap().egress;
	assert_eq!((egress.subscriptions, egress.datagrams, egress.bytes), (2, 1, 7));
	assert_eq!(ctx.tracks().len(), 1);
	// A datagram reader is no subscription or viewer of the broadcast's traffic.
	let traffic = raw();
	assert_eq!((traffic.subscriptions_started, traffic.broadcasts_started), (1, 1));
	assert_eq!(traffic.datagrams, 1);

	drop(reading);
	assert_eq!(ctx.track(&key, "audio").unwrap().egress.subscriptions, 1);
}

/// The broadcast traffic and session totals one egress workload leaves, kept apart by track
/// or not, which must agree.
#[test]
fn keeping_tracks_apart_leaves_every_total_unchanged() {
	let run = |stats: Registry| {
		let ctx = open(&stats, "root");
		let key = path("demo/bbb");
		let broadcast = ctx.egress(key.clone());
		let video = broadcast.track("video");
		let audio = broadcast.track("audio");
		let subscriptions = (video.subscribe(), audio.subscribe());
		let reading = audio.read_datagrams();
		let mut meter = video.meter().with_group();
		meter.frames(3);
		meter.bytes(30);
		audio.meter().datagram(7);
		let mut delegated = video.meter().with_group();
		let mut delivery = Delivery::new(delegated.delegate());
		delivery.frame(0, 5, None, false);
		delivery.deliver(5);
		drop((subscriptions, reading, meter, delegated, delivery));
		let kept = ctx.tracks().len();
		let traffic = egress(&stats, &Tier::default());
		let presence = session_snapshot(&stats, &Tier::default(), "root").expect("session");
		(kept, traffic, presence.sent_bytes)
	};
	let (kept, traffic, sent) = run(tracked_stats());
	assert_eq!(kept, 2, "both tracks were sent on");
	assert_eq!((traffic.bytes, traffic.datagrams, sent), (42, 1, 42));
	assert_eq!(
		run(test_stats()),
		(0, traffic, sent),
		"the default counts the same totals"
	);
}

#[test]
fn request_admission_survives_clones_retiering_and_retirement_without_presence() {
	let stats = test_stats();
	let request = stats.tier(named("old")).request(info("root"));
	let clone = request.clone();
	request.egress(path("root/video")).meter().bytes(7);
	request.retag(named("new"), path("root"), None);
	clone.egress(path("root/video")).meter().bytes(11);
	drop(request);
	drop(clone);
	let mut report = drain(&stats);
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
	stats.report(&mut report, Instant::now());
	assert!(report.sessions.is_empty());
	let totals = stats.snapshot().sessions();
	assert_eq!(totals.iter().map(|(_, p)| p.requests).sum::<u64>(), 1);
}

#[kio::test]
async fn announce_guard_records_bytes_on_open_and_close() {
	// The announce guard bumps `announces_started` + the path length on open, and
	// `announces_ended` + the path length again on drop.
	let stats = test_stats();
	let ctx = open(&stats, "root");
	let path_len = "demo/bbb".len() as u64;

	let guard = ctx.egress(path("demo/bbb")).announce();
	let r = egress(&stats, &Tier::default());
	assert_eq!(r.announces_started, 1);
	assert_eq!(r.announces_ended, 0);
	assert_eq!(r.announced_bytes, path_len);

	drop(guard);
	let r = egress(&stats, &Tier::default());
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
	let ctx = open(&stats, "root");
	let scope = ctx.ingress(path("demo/bbb"));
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
	kio::clock::sleep(Duration::from_secs(5)).await;
	// A second route overlapping the first keeps the start, after the first ends too.
	let second = scope.announce();
	assert_eq!(announced(&stats), Some(start));
	drop(first);
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert_eq!(announced(&stats), Some(start), "the overlap keeps the start");

	drop(second);
	assert_eq!(announced(&stats), None, "nothing held, nothing announced");

	kio::clock::sleep(Duration::from_secs(5)).await;
	let _third = scope.announce();
	assert_eq!(
		announced(&stats),
		Some(kio::clock::wall()),
		"announced again after a gap starts over"
	);
}

#[test]
fn aggregate_reclaims_churn_without_a_scrape() {
	let registry = Registry::aggregate(Config::new().with_exclude(".stats".parse().unwrap()));
	let Storage::Aggregate(total) = &registry.storage else {
		unreachable!()
	};
	let count = if cfg!(miri) { 4 } else { 4096 };
	let mut guards = Vec::new();
	for i in 0..count {
		let room = Path::new(&format!("room/{i}")).unwrap();
		let handle = registry.tier(Tier::new(room.clone()));
		let info = || SessionInfo::new(room.clone()).with_root(room.clone());
		let session = handle.session(info());
		let wire = session.wire(counters(3, 4));
		session.egress(path(".stats/node/peer")).meter().bytes(13);
		session.route_changed(2);
		session.control(Message::Session, 5, false);
		session.retag(Tier::default(), Path::empty(), None);
		assert_eq!(session.inner.as_ref().unwrap().generation.load(Relaxed), 0);
		let scope = session.egress(&room);
		let a = scope.subscribe();
		let b = scope.subscribe();
		scope.meter().bytes(7);
		drop((a, b));
		drop(session.ingress(&room).announce());
		handle.request(info()).ingress(&room).meter().bytes(11);
		guards.push(wire);
	}
	assert_eq!(total.sessions.bytes().live.len(), count);
	let live_capacity = total.sessions.bytes().live.capacity();
	let wire_capacity = total.wire.lock().capacity();
	drop(guards);
	assert!(total.sessions.bytes().live.is_empty());
	assert!(total.wire.lock().is_empty());
	if !cfg!(miri) {
		assert!(total.sessions.bytes().live.capacity() < live_capacity);
		assert!(total.wire.lock().capacity() < wire_capacity);
	}
	let snap = registry.snapshot();
	let count = count as u64;
	let sessions = snap.sessions();
	assert_eq!(sessions.len(), 1);
	let (tier, row) = &sessions[0];
	assert_eq!(tier, &Tier::default());
	assert_eq!(
		(row.sessions_started, row.sessions_ended, row.requests),
		(count, count, count)
	);
	assert_eq!((row.sent_bytes, row.received_bytes), (7 * count, 11 * count));
	assert_eq!((row.wire_tx, row.wire_rx), (3 * count, 4 * count));
	assert_eq!((row.routes.changed, row.routes.rewritten), (count, 2 * count));
	assert_eq!(snap.control()[0].2.tx, 5 * count);
	let traffic = &snap.traffic[&Tier::default()][Role::Publisher.idx()];
	assert_eq!((traffic.broadcasts_started, traffic.broadcasts_ended), (count, count));
	assert_eq!(traffic.subscriptions_started, 2 * count);
	assert!(registry.outcomes(Path::empty()).is_none());
	let full = test_stats();
	drop(full.tier(Tier::default()).session(info("")));
	let mut report = drain(&full);
	assert!(!report.sessions.is_empty());
	registry.report(&mut report, Instant::now());
	assert!(report.sessions.is_empty() && report.traffic.is_empty());
}

#[kio::test]
async fn selected_activity_windows() {
	use kio::clock::sim::advance;
	let secs = Duration::from_secs;
	let other = named("other");
	let ignored = named("ignored");
	let start = Instant::now();
	let registry = Registry::new(Config::new().with_activity_windows([Tier::default(), other.clone()], 1));
	let windows = registry.activity_windows().unwrap();
	let session = |tier| registry.tier(tier).session(info(""));
	let key = path("live");
	let default = session(Tier::default());
	let named = session(other);
	let excluded = session(ignored);
	let _noise = excluded.egress(&key).track("noise").subscribe();
	let _same = excluded.egress(&key).track("video").subscribe();
	advance(secs(1)).await;
	let first = default.egress(&key).track("video").subscribe();
	advance(secs(2)).await;
	let second = named.egress(&key).track("video").subscribe();
	advance(secs(1)).await;
	drop(first);
	let live = windows.snapshot().unwrap();
	assert_eq!(live.since, Some(start));
	assert_eq!(live.at, start.saturating_add(secs(4)));
	assert_eq!(live.wall, kio::clock::wall());
	assert_eq!(live.windows.len(), 1);
	let row = &live.windows[0];
	assert_eq!((&row.path, row.name.as_ref()), (&key, "video"));
	assert_eq!((row.start, row.end), (start.saturating_add(secs(1)), None));
	advance(secs(1)).await;
	drop(second);
	advance(secs(2)).await;
	let _report = drain(&registry);
	let idle = windows.snapshot().unwrap();
	assert_eq!(idle.source, live.source);
	assert_eq!(idle.since, Some(start));
	assert_eq!(idle.windows.len(), 1);
	assert_eq!(
		(idle.windows[0].start, idle.windows[0].end),
		(start.saturating_add(secs(1)), Some(start.saturating_add(secs(5))))
	);
}

#[kio::test]
async fn activity_windows_bound_history_and_recover_from_omissions() {
	use kio::clock::sim::advance;
	let registry = Registry::new(Config::new().with_activity_windows([Tier::default()], 1));
	let windows = registry.activity_windows().unwrap();
	let session = open(&registry, "");
	let live = session.egress(path("live"));
	let tick = Duration::from_secs(1);
	let a = live.track("a").subscribe();
	advance(tick).await;
	drop(a);
	let cutoff = Instant::now();
	let b = live.track("b").subscribe();
	advance(tick).await;
	drop(b);
	let snapshot = windows.snapshot().unwrap();
	assert_eq!(snapshot.since, Some(cutoff));
	assert_eq!(snapshot.windows.len(), 1);
	assert_eq!(snapshot.windows[0].name.as_ref(), "b");

	let held = live.track("held").subscribe();
	let missed = live.track("overflow").subscribe();
	assert!(windows.snapshot().unwrap().since.is_none());
	drop(held);
	let admitted = live.track("overflow").subscribe();
	advance(tick).await;
	drop(missed);
	let recovered = Instant::now();
	advance(tick).await;
	drop(admitted);
	let snapshot = windows.snapshot().unwrap();
	assert_eq!(snapshot.since, Some(recovered));
	assert_eq!(snapshot.windows.len(), 1);
	assert_eq!(snapshot.windows[0].end, Some(Instant::now()));
}

#[kio::test]
async fn activity_windows_are_scoped_to_the_registry_run() {
	use kio::clock::sim::advance;
	fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	unwind_safe::<Config>();
	unwind_safe::<Registry>();
	let config = Config::new().with_activity_windows([Tier::default()], 2);
	assert!(Registry::aggregate(config.clone()).activity_windows().is_none());
	assert!(Registry::new(Config::new()).activity_windows().is_none());
	let first = Registry::new(config.clone());
	let old = first.activity_windows().unwrap();
	let ctx = first.tier(named("other")).session(info(""));
	let track = ctx.egress(path("live")).track("video");
	ctx.retag(Tier::default(), Path::empty(), None);
	let reader = track.subscribe();
	ctx.retag(named("other"), Path::empty(), None);
	advance(Duration::from_secs(2)).await;
	drop((reader, track, ctx));
	let previous = old.snapshot().unwrap();
	assert_eq!(previous.windows.len(), 1);
	assert_eq!(previous.windows[0].end, Some(Instant::now()));
	drop(first);
	assert!(old.snapshot().is_none());
	let restarted = Registry::new(config);
	let fresh = restarted.activity_windows().unwrap().snapshot().unwrap();
	assert_ne!(fresh.source, previous.source);
	assert_eq!(fresh.since, Some(Instant::now()));
	assert!(fresh.windows.is_empty());
}

#[kio::test]
async fn activity_windows_align_overlapping_nodes_at_different_sample_times() {
	use kio::clock::sim::advance;
	let config = Config::new().with_activity_windows([Tier::default()], 1);
	let a = Registry::new(config.clone());
	let b = Registry::new(config);
	let subscribe = |registry: &Registry| open(registry, "").egress(path("live")).track("video").subscribe();
	let interval = |registry: &Registry| {
		let snapshot = registry.activity_windows().unwrap().snapshot().unwrap();
		let window = &snapshot.windows[0];
		let wall = |t| snapshot.wall.checked_sub(snapshot.at - t).unwrap();
		(wall(window.start), wall(window.end.unwrap_or(snapshot.at)))
	};
	let first = subscribe(&a);
	advance(Duration::from_secs(2)).await;
	let _second = subscribe(&b);
	advance(Duration::from_secs(1)).await;
	drop(first);
	let (a_start, a_end) = interval(&a);
	advance(Duration::from_secs(2)).await;
	let (b_start, b_end) = interval(&b);
	assert_eq!(a_end.checked_duration_since(b_start), Some(Duration::from_secs(1)));
	assert_eq!(b_end.checked_duration_since(a_start), Some(Duration::from_secs(5)));
}

#[cfg(feature = "_relay")]
#[test]
fn observed_streams_distinguish_unknown_readers_and_restarts() {
	let changes = Changes::new();
	let revision = changes.subscribe();
	let observation = Arc::new(Observation::new(changes));
	let session = Session {
		observation: Some(observation.clone()),
		..Default::default()
	};
	let key = path("room/one");
	let scope = session.egress(&key);
	let before = *revision.read();
	let audio = scope.track("audio").subscribe();
	let video = scope.track("video").subscribe();
	assert_ne!(*revision.read(), before);
	drop(audio);
	assert_eq!(observation.streams(), [(key.clone(), None)]);

	let open = |epoch| {
		let incarnation = crate::origin::RouteInfo::new()
			.with_identity("live".parse().unwrap(), epoch)
			.incarnation();
		let mut resolved = scope.clone();
		resolved.bind(&incarnation);
		let before = *revision.read();
		let reader = resolved.track("audio").subscribe();
		assert_ne!(*revision.read(), before);
		assert!(observation.streams().contains(&(key.clone(), Some(incarnation))));
		reader
	};
	let first = open(1);
	let second = open(2);
	assert_eq!(observation.streams().len(), 3);
	let active = *revision.read();
	drop((first, second));
	assert_ne!(*revision.read(), active);
	assert_eq!(observation.streams(), [(key, None)]);
	drop(video);
	assert!(observation.streams().is_empty());
}

/// A counter an idle label never bumped stays off the wire and reads back as zero, and one
/// count writes its whole field.
#[test]
fn presence_counters_stay_off_the_wire_while_zero() {
	let five = serde_json::json!(5);
	let counted = [
		("routes", serde_json::json!({"closed": {"other": 1}})),
		("credit_stalls", five.clone()),
		("credit_stalled_us", five.clone()),
		("credit_held_readers_us", five.clone()),
		("credit_held_evicted_us", five.clone()),
		("wire_lost", five.clone()),
		("cwnd_blocked_us", five.clone()),
		("pacing_blocked_us", five),
	];
	let idle = json(Presence::default());
	assert_eq!(parse::<Presence>(idle.clone()), Presence::default());
	for (key, value) in &counted {
		assert!(idle.get(key).is_none(), "{idle}");
		let mut input = idle.clone();
		input[key] = value.clone();
		let presence: Presence = parse(input);
		let output = json(presence);
		for (other, _) in &counted {
			assert_eq!(output.get(other).is_some(), other == key, "{output}");
		}
		assert_eq!(parse::<Presence>(output.clone()), presence);
		match *key {
			"routes" => {
				assert_eq!(output["routes"]["closed"]["other"], 1);
				assert_eq!(output["routes"]["changed"], 0);
			}
			_ => assert_eq!(output[key], 5),
		}
	}
}

/// An older node's presence reads what it never counted as zero, or as unknown where zero
/// would mislead, and a sum that mixes in an unknown stays unknown.
#[test]
fn an_older_presence_parses_and_adds() {
	let older: Presence = serde_json::from_str(r#"{"sessions_started":4,"sessions_ended":2}"#).unwrap();
	assert_eq!((older.active(), older.requests, older.tracks_peak), (2, 0, 0));
	assert_eq!(older.sessions_refused, Refusals::default());
	assert_eq!(older.sessions_failed, Failures::default());
	assert_eq!((older.transmitted_bytes, older.subscribers), (None, None));
	assert_eq!(Presence::default().transmitted_bytes, Some(0), "nothing counts as zero");

	let mut known = Presence {
		transmitted_bytes: Some(5),
		requests: 3,
		..Default::default()
	};
	known.sessions_refused.request = 3;
	known.sessions_failed.expired = 1;
	let output = json(known);
	assert_eq!(
		(&output["transmitted_bytes"], &output["subscribers"]),
		(&5.into(), &0.into())
	);
	assert_eq!(parse::<Presence>(output), known);

	let mut sum = Presence::default();
	sum.add(known);
	sum.add(known);
	assert_eq!((sum.transmitted_bytes, sum.requests), (Some(10), 6));
	assert_eq!((sum.sessions_refused.request, sum.sessions_failed.expired), (6, 2));
	sum.add(older);
	assert_eq!((sum.transmitted_bytes, sum.subscribers), (None, None));
	assert_eq!((sum.requests, sum.sessions_started, sum.sessions_ended), (6, 4, 2));
	assert!(serde_json::from_str::<Presence>(r#"{"requests":null}"#).is_err());
}

/// A traffic row from an older publisher (missing fields) or a newer one (extra fields) still
/// parses, and a sum saturates.
#[test]
fn traffic_parses_across_versions_and_saturates() {
	let old: Traffic = serde_json::from_str(r#"{"announces_started":1,"bytes":5}"#).unwrap();
	assert_eq!((old.announces_started, old.bytes, old.announced_bytes), (1, 5, 0));
	assert!(!old.is_idle());
	let new = r#"{"announces_started":1,"announces_ended":1,"future_counter":9}"#;
	assert!(serde_json::from_str::<Traffic>(new).unwrap().is_idle());

	let datagrams = |datagrams| Traffic {
		datagrams,
		..Default::default()
	};
	let mut total = datagrams(u64::MAX - 1);
	total.add(datagrams(2));
	assert_eq!(total, datagrams(u64::MAX));
}

#[test]
fn snapshot_rolls_up_by_tier_role_and_sessions() {
	let stats = test_stats();
	let (default, region) = (Tier::default(), named("region/sjc"));
	assert_eq!((default.as_str(), default.to_string()), ("", String::new()));
	let first = open(&stats, "acme");
	let _second = open(&stats, "acme");
	let regional = stats.tier(region.clone()).session(info("peer"));

	let mut sent = first.egress(path("demo/aaa")).meter();
	sent.bytes(100);
	sent.frames(1);
	sent.group();
	first.egress(path("demo/bbb")).meter().bytes(50);
	let mut received = regional.ingress(path("demo/aaa")).meter();
	received.bytes(7);
	received.frames(3);
	received.group();

	let rows = stats.snapshot().traffic();
	let traffic = |tier: &Tier, role| {
		let row = rows.iter().find(|(at, of, _)| at == tier && *of == role);
		let traffic = row.expect("row present").2;
		(traffic.bytes, traffic.frames, traffic.groups)
	};
	assert_eq!(
		traffic(&default, Role::Publisher),
		(150, 1, 1),
		"summed across broadcasts"
	);
	assert_eq!(traffic(&default, Role::Subscriber), (0, 0, 0));
	assert_eq!(traffic(&region, Role::Publisher), (0, 0, 0));
	assert_eq!(traffic(&region, Role::Subscriber), (7, 3, 1));
	for (tier, started) in [(&default, 2), (&region, 1)] {
		let presence = presence(&stats, tier);
		assert_eq!((presence.sessions_started, presence.sessions_ended), (started, 0));
	}
}

/// A broadcast's row is reported while anything holds it, even an announcement with no
/// traffic, then once more with its final values before it is pruned.
#[kio::test]
async fn a_report_prunes_a_broadcast_once_nothing_holds_it() {
	for announced in [false, true] {
		let stats = test_stats();
		let ctx = open(&stats, "root");
		let scope = ctx.egress(path("demo/bbb"));
		let guards = match announced {
			true => (Some(scope.announce()), None),
			false => (None, Some(scope.subscribe())),
		};
		scope.meter().bytes(42);
		for _ in 0..3 {
			let report = drain(&stats);
			let [row] = &report.traffic[..] else {
				panic!("one live row: {:?}", report.traffic.len());
			};
			assert_eq!((row.path.as_str(), row.publisher.bytes), ("demo/bbb", 42));
			assert_eq!(row.publisher.subscriptions_started, u64::from(!announced));
			assert!(!row.publisher.is_idle() && !row.closed, "announced={announced}");
		}

		drop((guards, scope));
		let report = drain(&stats);
		let row = &report.traffic[0];
		assert_eq!(row.publisher.subscriptions_ended, u64::from(!announced));
		assert!(row.publisher.is_idle() && row.closed, "announced={announced}");
		assert!(stats.shared().entries.lock().is_empty());
		assert!(drain(&stats).traffic.is_empty());
	}
}

/// A label counts each session once, until the last clone of its context drops, and leaves the
/// registry on the drain that reports its final gauge.
#[test]
fn a_label_counts_its_sessions_until_their_last_clone() {
	let stats = test_stats();
	let count = |label| started_ended(&stats, &Tier::default(), label);
	let first = open(&stats, "acme");
	let second = open(&stats, "acme");
	let other = open(&stats, "globex");
	assert_eq!((count("acme"), count("globex")), (Some((2, 0)), Some((1, 0))));

	let clone = first.clone();
	drop(first);
	assert_eq!(count("acme"), Some((2, 0)), "a clone still holds it");
	drop(clone);
	assert_eq!(count("acme"), Some((2, 1)));
	drop(second);
	assert_eq!((count("acme"), count("globex")), (Some((2, 2)), Some((1, 0))));

	let row = |report: &Report, label: &str| {
		let row = report.sessions.iter().find(|row| row.label.as_str() == label);
		row.map(|row| (row.presence.active(), row.closed))
	};
	let report = drain(&stats);
	assert_eq!(row(&report, "acme"), Some((0, true)));
	assert_eq!(row(&report, "globex"), Some((1, false)));
	assert_eq!(count("acme"), None, "pruned once reported");
	assert_eq!(row(&drain(&stats), "acme"), None);
	drop(other);
}

/// A retag ends the session under its old tier and label and starts it under the new.
#[test]
fn retag_moves_presence() {
	let stats = test_stats();
	let (default, gold) = (Tier::default(), named("gold"));
	let session = open(&stats, "root");
	session.egress(path("live")).meter().bytes(5);
	session.retag(default.clone(), path("root"), None);
	assert_eq!(started_ended(&stats, &default, "root"), Some((1, 0)), "nothing changed");

	session.retag(default.clone(), path("key"), None);
	session.egress(path("live")).meter().bytes(7);
	session.retag(gold.clone(), path("key"), None);
	session.egress(path("live")).meter().bytes(9);
	drop(session);
	for (tier, label, sent) in [(&default, "root", 5), (&default, "key", 7), (&gold, "key", 9)] {
		assert_eq!(started_ended(&stats, tier, label), Some((1, 1)), "{tier} {label}");
		assert_eq!(session_snapshot(&stats, tier, label).unwrap().sent_bytes, sent);
	}
}

/// Our own stats broadcasts, and anything beside them, never feed back into the registry.
#[test]
fn excluded_paths_count_nothing() {
	let stats = test_stats();
	let ctx = open(&stats, "root");
	let scope = ctx.egress(path(".stats/node/sjc"));
	scope.meter().bytes(100);
	let _guards = (scope.announce(), scope.subscribe());
	assert!(stats.shared().entries.lock().is_empty());
	assert_eq!(
		session_snapshot(&stats, &Tier::default(), "root").unwrap().sent_bytes,
		0
	);
}

/// Each session subscribed to a broadcast is one viewer of it, however many tracks it reads. A
/// fetch, or a producer's own subscription, is none.
#[test]
fn a_viewer_is_a_session_subscribed_to_a_broadcast() {
	let stats = test_stats();
	let raw = || egress(&stats, &Tier::default());
	let viewers = || (raw().broadcasts_started, raw().broadcasts_ended);
	let (a, b) = (open(&stats, "a"), open(&stats, "b"));
	let scope = a.egress(path("demo/bbb"));
	scope.fetch();
	scope.fetch();
	assert_eq!((raw().fetches, raw().subscriptions_started, viewers()), (2, 0, (0, 0)));

	let first = scope.subscribe();
	let second = scope.subscribe();
	assert_eq!((raw().subscriptions_started, viewers()), (2, (1, 0)));
	let other = b.egress(path("demo/bbb")).subscribe();
	assert_eq!((raw().active_broadcasts(), viewers()), (2, (2, 0)));
	drop(first);
	assert_eq!(viewers(), (2, 0), "the session still has a subscription open");
	drop(second);
	assert_eq!((raw().active_broadcasts(), viewers()), (1, (2, 1)));
	drop(other);
	assert_eq!((raw().subscriptions_ended, viewers()), (3, (2, 2)));

	drop(a.ingress(path("demo/bbb")).subscribe());
	let ingress = tier_counters(&stats, &Tier::default()).subscriber.snapshot();
	assert_eq!((ingress.subscriptions_started, ingress.subscriptions_ended), (1, 1));
	assert_eq!(ingress.broadcasts_started, 0);
}

#[test]
fn each_session_counts_its_own_tracks() {
	let stats = tracked_stats();
	let live = path("demo/bbb");
	let sessions = ["a", "b"].map(|label| open(&stats, label));
	let scopes = sessions.each_ref().map(|ctx| ctx.egress(live.clone()).track("data"));
	scopes[0].meter().bytes(3);
	scopes[1].meter().bytes(5);
	assert_eq!(
		sessions.map(|ctx| ctx.track(&live, "data").unwrap().egress.bytes),
		[3, 5]
	);
}

/// Off by default, a session holds no track map, and narrowing a lookup hands out the
/// broadcast's own scope, so the per-track path allocates nothing.
#[test]
fn the_default_keeps_no_per_track_state() {
	for ctx in [
		Session::default(),
		open(&Registry::disabled(), "a"),
		open(&test_stats(), "a"),
	] {
		assert!(ctx.inner.as_ref().is_none_or(|inner| inner.tracks.is_none()));
		let scope = ctx.egress(path("demo/bbb")).track("data");
		let _subscription = scope.subscribe();
		scope.meter().bytes(3);
		assert!(scope.carried().is_none());
		assert!(scope.meter().track().is_none());
		assert!(scope.read_datagrams().0.is_none());
		assert!(ctx.tracks().is_empty());
	}
}

/// Only a peer's announcements count, its first and last alone change the answer, and neither
/// a disabled registry nor an excluded path hides them.
#[cfg(feature = "_relay")]
#[kio::test]
async fn publishing_follows_the_first_and_last_announce() {
	use std::task::Poll;
	let excluded = Config::new().with_exclude(".stats".parse().unwrap());
	for stats in [Registry::new(excluded), Registry::disabled()] {
		let session = open(&stats, "root");
		let retagged = session.clone();
		let poll = |seen| session.poll_publishing(&kio::Waiter::noop(), seen);
		let _egress = session.egress(path("demo")).announce();
		assert_eq!(poll(false), Poll::Pending);

		let first = session.ingress(path("one")).announce();
		assert_eq!(poll(false), Poll::Ready(true));
		assert_eq!(poll(true), Poll::Pending);
		retagged.retag(named("gold"), path("other"), None);
		let second = session.ingress(path(".stats/two")).announce();
		drop(first);
		assert_eq!(poll(true), Poll::Pending);
		drop(second);
		assert_eq!(poll(true), Poll::Ready(false));
	}
	let untagged = Session::default();
	let _announce = untagged.ingress(path("one")).announce();
	assert_eq!(untagged.poll_publishing(&kio::Waiter::noop(), false), Poll::Pending);
}
