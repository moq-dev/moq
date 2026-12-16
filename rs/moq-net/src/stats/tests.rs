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

/// `transmitted_bytes` round-trips, an older node's frame without it reads as unknown rather
/// than zero, and a sum that mixes in an unknown stays unknown.
#[test]
fn presence_transmitted_bytes_tells_an_older_node_apart() {
	let known = Presence {
		transmitted_bytes: Some(5),
		..Default::default()
	};
	let output = serde_json::to_value(known).unwrap();
	assert_eq!(output["transmitted_bytes"], 5);
	assert_eq!(output["subscribers"], 0);
	assert_eq!(serde_json::from_value::<Presence>(output).unwrap(), known);

	let older: Presence = serde_json::from_str(r#"{"sessions_started":3}"#).unwrap();
	assert_eq!(older.transmitted_bytes, None);
	assert_eq!(older.subscribers, None);
	assert_eq!(Presence::default().transmitted_bytes, Some(0), "nothing counts as zero");

	let mut sum = Presence::default();
	sum.add(known);
	assert_eq!(sum.transmitted_bytes, Some(5));
	sum.add(older);
	assert_eq!(sum.transmitted_bytes, None);
	assert_eq!(sum.subscribers, None);
}

#[test]
fn credit_only_counters_exclude_payload_from_wire_overhead() {
	let registry = test_stats();
	let session = registry
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::from_static("root")));
	let wire = crate::transport::Wire::without_bytes();
	let _wire = session.wire(wire.clone());
	wire.set_sent_bytes(13);
	wire.set_received_bytes(17);
	assert_eq!((wire.sent_bytes(), wire.received_bytes()), (0, 0));
	let us = std::time::Duration::from_micros;
	wire.set_credit_stalls(2, us(30));
	wire.set_credit_held(us(40), us(10));
	session.egress(crate::Path::from_static("demo/bbb")).meter().bytes(7);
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
		let session = registry
			.tier(Tier::default())
			.session(SessionInfo::new(Path::from_static("root")));
		let measured = counters(11, 0);
		let credit = crate::transport::Wire::without_bytes();
		let publisher = session.clone().with_wire(Some(measured.clone()));
		let other = session.clone().with_wire(Some(credit.clone()));
		let _guards = if measured_first {
			[session.wire(measured), session.wire(credit)]
		} else {
			[session.wire(credit), session.wire(measured)]
		};
		publisher.egress(Path::from_static("demo")).meter().bytes(5);
		other.egress(Path::from_static("demo")).meter().bytes(7);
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
	let request = tier.request(SessionInfo::new(crate::Path::from_static("root")));
	request.egress(crate::Path::from_static("demo/bbb")).meter().bytes(7);
	let session = tier.session(SessionInfo::new(crate::Path::from_static("root")));
	let _wire = session.wire(crate::transport::Wire::new());
	session.egress(crate::Path::from_static("demo/bbb")).meter().bytes(5);
	let report = drain(&registry);
	let row = report.sessions.iter().find(|row| row.label.as_str() == "root").unwrap();
	assert_eq!((row.presence.sent_bytes, row.presence.transmitted_bytes), (12, Some(5)));
}

#[kio::test]
async fn outcomes_follow_the_final_label_and_end_once() {
	let registry = test_stats();
	let label = Path::from_static("room");
	let handle = registry.tier(Tier::default());
	let mut outcomes = registry.outcomes(&label).unwrap();
	let endpoint = Endpoint::new("/live", "quic");
	drop(handle.session(SessionInfo::new(&label)));
	let session = handle.session(SessionInfo::new(Path::empty()).with_endpoint(endpoint.clone()));
	let clone = session.clone();
	session.retag(Tier::default(), &label);
	session.end(&crate::Error::IdleTimeout);
	drop(session);
	let noop = kio::Waiter::noop();
	assert!(outcomes.poll_next(&noop).is_pending());
	kio::clock::sleep(std::time::Duration::from_millis(250)).await;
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
		.entry(Path::new(path).unwrap(), &Path::empty(), tier)
		.expect("entry")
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

#[kio::test]
async fn report_keeps_idle_but_announced_entry() {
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
fn excluded_egress_isolated_by_prefix_side_and_tier() {
	let path = Path::from_static;
	let tier = Tier::default();
	let mut config = Config::new().with_tracks(true).with_track_activity(1);
	let all = config.track_excluded_egress(".stats".parse().unwrap(), tier.clone());
	let node = config.track_excluded_egress(".stats/node".parse().unwrap(), tier.clone());
	let observed = node.clone();
	let stats = Registry::new(config);
	let session = stats.tier(tier.clone()).session(SessionInfo::new(path("peer")));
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
	session.retag(Tier::new(path("other")), path("peer"));
	bill.deliver(400);
	assert_eq!((all.bytes(), node.bytes()), (16, 11));
	assert!(session.tracks().is_empty());

	let report = drain(&stats);
	assert!(report.track_activity.is_empty());
	assert_eq!(report.traffic.len(), 1);
	assert_eq!(report.traffic[0].path, path(".stats2"));
	assert_eq!(report.traffic[0].publisher.bytes, 7);
	assert_eq!(report.sessions.len(), 2);
	for row in report.sessions {
		assert_eq!(row.presence.received_bytes, 0);
		assert_eq!(row.presence.sent_bytes, if row.tier == tier { 7 } else { 0 });
	}
	session.retag(tier, path("peer"));
	bill.deliver(3);
	assert_eq!((all.bytes(), node.bytes(), observed.bytes()), (19, 14, 14));
}

#[test]
fn aggregate_retags_excluded_egress_without_reopening_the_session() {
	let mut config = Config::new();
	let total = config.track_excluded_egress(".stats".parse().unwrap(), Tier::default());
	let stats = Registry::aggregate(config);
	let session = stats
		.tier(Tier::new(Path::from_static("other")))
		.session(SessionInfo::new(Path::empty()));
	let scope = session.egress(Path::from_static(".stats/node"));
	scope.meter().bytes(10);
	session.retag(Tier::default(), Path::empty());
	scope.meter().bytes(3);
	assert_eq!(total.bytes(), 3);
	let presence = stats.snapshot().sessions()[0].1;
	assert_eq!(
		(presence.sessions_started, presence.sessions_ended, presence.sent_bytes),
		(1, 0, 0)
	);
}

#[test]
fn disabled_stats_are_noop() {
	// A disabled registry, like a default session, allocates no shared state; every
	// handle is empty and bumps are dropped.
	let stats = Registry::default();
	assert!(!stats.is_enabled());
	let session = stats
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::from_static("root")));
	assert!(Session::default().inner.is_none());
	for ctx in [session, Session::default()] {
		let scope = ctx.egress(crate::Path::from_static("demo/bbb"));
		scope.meter().bytes(100);
		let _guard = scope.announce();
		let _sub = scope.subscribe();
		scope.fetch();
	}
	assert!(drain(&stats).traffic.is_empty());
	assert!(stats.snapshot().traffic().is_empty());
}

#[test]
fn session_counts_by_label() {
	// session() counts connected sessions per label, independent of any
	// broadcast: open bumps `sessions_started`, drop bumps `sessions_ended`.
	let stats = test_stats();
	let ext = stats.tier(Tier::default());

	let snap =
		|label: &str| session_snapshot(&stats, &Tier::default(), label).map(|p| (p.sessions_started, p.sessions_ended));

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
fn context_presence_closes_on_last_clone() {
	// The reshaped Session context bumps `sessions_started` once at creation and
	// `sessions_ended` only when the last clone drops.
	let stats = test_stats();
	let snap =
		|label: &str| session_snapshot(&stats, &Tier::default(), label).map(|p| (p.sessions_started, p.sessions_ended));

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

#[kio::test]
async fn retag_moves_subsequent_traffic() {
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
fn subscribers_follow_sessions_across_broadcasts_and_retags() {
	let stats = test_stats();
	let tier = stats.tier(Tier::default());
	let info = || SessionInfo::new(Path::from_static("room"));
	let count = |label| session_snapshot(&stats, &Tier::default(), label).unwrap().subscribers;
	let a = tier.session(info());
	let b = tier.session(info());
	let first = Path::from_static("room/one");
	let second = Path::from_static("room/two");
	let _publishing = a.ingress(first.clone()).subscribe();
	let _request = tier.request(info()).egress(first.clone()).subscribe();
	let _excluded = b.egress(Path::from_static(".stats/node")).subscribe();
	assert_eq!(count("room"), Some(0));

	let audio = a.egress(first.clone()).subscribe();
	let video = a.egress(first.clone()).subscribe();
	let other = a.egress(second.clone()).subscribe();
	assert_eq!(count("room"), Some(1));
	let peer = b.egress(second).subscribe();
	assert_eq!(count("room"), Some(2));
	drop((audio, other));
	assert_eq!(count("room"), Some(2));
	a.retag(Tier::default(), Path::from_static("new"));
	assert_eq!((count("room"), count("new")), (Some(1), Some(1)));
	drop((video, peer));
	assert_eq!((count("room"), count("new")), (Some(0), Some(0)));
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
fn a_track_lists_while_its_session_holds_and_uses_it() {
	let stats = tracked_stats();
	let ctx = stats
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::from_static("root")));
	let path = crate::Path::from_static("demo/bbb");
	let _ingress = ctx.ingress(path.clone()).track("data").subscribe();
	let _excluded = ctx
		.egress(crate::Path::from_static(".stats/node"))
		.track("data")
		.subscribe();
	assert!(ctx.tracks().is_empty(), "ingress and excluded paths list nothing");

	// A lookup alone, as a peer asking about the track holds, lists nothing.
	let scope = ctx.egress(path.clone()).track("data");
	assert_eq!(ctx.track(&path, "data"), None);
	let subscription = scope.subscribe();
	let entry = ctx.track(&path, "data").expect("subscribed");
	assert_eq!((entry.path.as_str(), &*entry.name), ("demo/bbb", "data"));
	assert_eq!(
		entry.egress,
		TrackTraffic {
			subscriptions: 1,
			..Default::default()
		}
	);
	assert_eq!(ctx.track(&path, "other"), None);
	assert_eq!(ctx.tracks(), vec![entry]);

	let mut meter = scope.meter().with_group();
	meter.frames(2);
	meter.bytes(10);
	drop(subscription);
	let egress = ctx.track(&path, "data").expect("sent on, and still held").egress;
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
	let scope = ctx.egress(path.clone()).track("data");
	let _subscription = scope.subscribe();
	assert_eq!(ctx.track(&path, "data").unwrap().egress.bytes, 0);
}

/// A held track lists only while it has an open subscription or has sent payload: one whose
/// subscription closed with nothing sent lists no all-zero row, and one that sent does.
#[test]
fn a_held_track_lists_only_once_it_sent_after_its_subscription_closed() {
	let stats = tracked_stats();
	let ctx = stats
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::from_static("root")));
	let path = crate::Path::from_static("demo/bbb");
	let idle = ctx.egress(path.clone()).track("idle");
	drop(idle.subscribe());
	let sent = ctx.egress(path.clone()).track("sent");
	let subscription = sent.subscribe();
	sent.meter().bytes(10);
	drop(subscription);

	assert_eq!(ctx.track(&path, "idle"), None, "held, but nothing open or sent");
	let entry = ctx.track(&path, "sent").expect("held, and sent on");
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
	let raw = || tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();
	let ctx = stats
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::from_static("root")));
	let path = crate::Path::from_static("demo/bbb");
	let broadcast = ctx.egress(path.clone());
	let stream = broadcast.track("audio");
	let datagrams = broadcast.track("audio");

	let _subscription = stream.subscribe();
	let reading = datagrams.read_datagrams();
	datagrams.meter().datagram(7);
	let egress = ctx.track(&path, "audio").unwrap().egress;
	assert_eq!((egress.subscriptions, egress.datagrams, egress.bytes), (2, 1, 7));
	assert_eq!(ctx.tracks().len(), 1);
	// A datagram reader is no subscription or viewer of the broadcast's traffic.
	let traffic = raw();
	assert_eq!((traffic.subscriptions_started, traffic.broadcasts_started), (1, 1));
	assert_eq!(traffic.datagrams, 1);

	drop(reading);
	assert_eq!(ctx.track(&path, "audio").unwrap().egress.subscriptions, 1);
}

#[test]
fn each_session_counts_its_own_tracks() {
	let stats = tracked_stats();
	let path = crate::Path::from_static("demo/bbb");
	let sessions: Vec<_> = ["a", "b"]
		.map(|label| {
			stats
				.tier(Tier::default())
				.session(SessionInfo::new(crate::Path::from_static(label)))
		})
		.into();
	let scopes: Vec<_> = sessions
		.iter()
		.map(|ctx| ctx.egress(path.clone()).track("data"))
		.collect();
	scopes[0].meter().bytes(3);
	scopes[1].meter().bytes(5);
	assert_eq!(sessions[0].track(&path, "data").unwrap().egress.bytes, 3);
	assert_eq!(sessions[1].track(&path, "data").unwrap().egress.bytes, 5);
}

#[test]
fn a_track_lookup_never_lists_unless_tracks_are_kept_apart() {
	let path = crate::Path::from_static("demo/bbb");
	for ctx in [
		Session::default(),
		Registry::disabled()
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("a"))),
		test_stats()
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("a"))),
	] {
		let scope = ctx.egress(path.clone()).track("data");
		let _subscription = scope.subscribe();
		scope.meter().bytes(3);
		assert!(scope.carried().is_none());
		assert!(ctx.tracks().is_empty());
	}
}

/// A registry whose sessions keep their egress tracks apart.
fn tracked_stats() -> Registry {
	Registry::new(Config::new().with_exclude(".stats".parse().unwrap()).with_tracks(true))
}

/// The broadcast traffic and session totals one egress workload leaves, kept apart by track
/// or not, which must agree.
#[test]
fn keeping_tracks_apart_leaves_every_total_unchanged() {
	let run = |stats: Registry| {
		let ctx = stats
			.tier(Tier::default())
			.session(SessionInfo::new(crate::Path::from_static("root")));
		let path = crate::Path::from_static("demo/bbb");
		let broadcast = ctx.egress(path.clone());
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
		delivery.frame(0, 5, None);
		delivery.deliver(5);
		drop((subscriptions, reading, meter, delegated, delivery));
		let kept = ctx.tracks().len();
		let traffic = tier_counters(&stats, "demo/bbb", &Tier::default()).publisher.snapshot();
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

/// Off by default, a session holds no track map, and narrowing a lookup hands out the
/// broadcast's own scope, so the per-track path allocates nothing.
#[test]
fn the_default_keeps_no_per_track_state() {
	let ctx = test_stats()
		.tier(Tier::default())
		.session(SessionInfo::new(crate::Path::from_static("root")));
	assert!(ctx.inner.as_ref().expect("tagged").tracks.is_none());
	let scope = ctx.egress(crate::Path::from_static("demo/bbb")).track("data");
	assert!(scope.carried().is_none());
	assert!(scope.meter().track().is_none());
	assert!(scope.read_datagrams().0.is_none());
	assert!(scope.counters().unwrap().activity.is_none());
}

#[test]
fn track_activity_is_independent_of_session_tracks() {
	for tracks in [false, true] {
		let registry = Registry::new(Config::new().with_tracks(tracks));
		let session = registry.tier(Tier::default()).session(SessionInfo::new(Path::empty()));
		let _reader = session.egress(Path::from_static("live")).track("video").subscribe();
		assert_eq!(session.tracks().len(), usize::from(tracks));
		assert!(drain(&registry).track_activity.is_empty());
	}
}

#[kio::test]
async fn track_activity_counts_overlapping_subscriptions_once_and_retires_with_the_path() {
	use kio::clock::sim::advance;
	let registry = Registry::new(Config::new().with_track_activity(1));
	let path = Path::from_static("live");
	let first = registry.tier(Tier::default()).session(SessionInfo::new(Path::empty()));
	let second = registry
		.tier(Tier::new(Path::from_static("other")))
		.session(SessionInfo::new(Path::empty()));
	let track = first.egress(&path).track("video");
	let mut report = Report::default();
	let mut check = |started, ended, seconds, closed| {
		registry.report(&mut report, Instant::now());
		let [row] = &report.track_activity[..] else {
			panic!("expected a single track")
		};
		assert_eq!((&row.path, row.name.as_ref()), (&path, "video"));
		assert_eq!((row.subscriptions_started, row.subscriptions_ended), (started, ended));
		assert_eq!(row.active_subscriptions(), started - ended);
		assert_eq!(row.active_duration, Duration::from_secs(seconds));
		assert_eq!(row.closed, closed);
	};
	assert!(drain(&registry).track_activity.is_empty());
	let one = track.subscribe();
	assert!(first.tracks().is_empty());
	advance(Duration::from_secs(1)).await;
	check(1, 0, 1, false);
	let two = second.egress(&path).track("video").subscribe();
	advance(Duration::from_secs(2)).await;
	check(2, 0, 3, false);
	drop(one);
	check(2, 1, 3, false);
	advance(Duration::from_secs(1)).await;
	drop(two);
	advance(Duration::from_secs(5)).await;
	check(2, 2, 4, false);
	let reading = track.subscribe();
	drop(track);
	advance(Duration::from_secs(2)).await;
	check(3, 2, 6, false);
	drop(reading);
	check(3, 3, 6, true);
	registry.report(&mut report, Instant::now());
	assert!(report.track_activity.is_empty());
	assert!(registry.shared().entries.lock().is_empty());
}

#[test]
fn track_activity_caps_live_names_per_broadcast_across_tiers() {
	let registry = Registry::new(
		Config::new()
			.with_track_activity(2)
			.with_tracks(true)
			.with_exclude("internal".parse().unwrap())
			.with_exclude_rooted(".stats".parse().unwrap()),
	);
	let path = Path::from_static;
	let session = registry
		.tier(Tier::default())
		.session(SessionInfo::new(Path::empty()).with_root(path("room")));
	let _excluded = session.egress(path("internal/a")).track("audio").subscribe();
	let _rooted = session.egress(path("room/.stats/a")).track("audio").subscribe();
	let _ingress = session.ingress(path("room/live")).track("source").subscribe();
	let live = session.egress(path("room/live"));
	live.track("fetch").fetch();
	assert!(drain(&registry).track_activity.is_empty());
	drop(live.track("a").subscribe());
	let b = live.track("b").subscribe();
	session.retag(Tier::new(path("other")), Path::empty());
	for i in 0..32 {
		drop(live.track(&i.to_string()).subscribe());
	}
	let _a = live.track("a").subscribe();
	let _other = session.egress(path("room/other")).track("c").subscribe();
	let report = drain(&registry);
	let mut rows: Vec<_> = report
		.track_activity
		.iter()
		.map(|row| (row.path.as_str(), row.name.as_ref(), row.subscriptions_started))
		.collect();
	rows.sort_unstable();
	assert_eq!(
		rows,
		[("room/live", "a", 2), ("room/live", "b", 1), ("room/other", "c", 1)]
	);
	assert_eq!(
		report
			.traffic
			.iter()
			.map(|row| row.publisher.subscriptions_started)
			.sum::<u64>(),
		36
	);
	assert_eq!(session.tracks().len(), 3);
	drop(b);
}

#[cfg(feature = "async")]
#[kio::test]
async fn only_accepted_datagrams_claim_track_activity_slots() {
	use crate::model::ProduceTest;

	let registry = Registry::new(
		Config::new()
			.with_activity_windows([Tier::default()], 1)
			.with_track_activity(1)
			.with_tracks(true),
	);
	let windows = registry.activity_windows().unwrap();
	let session = registry.tier(Tier::default()).session(SessionInfo::new(Path::empty()));
	let origin = crate::origin::Config::default().produce();
	let route = origin.route("live", Default::default()).unwrap();
	let mut requests = route.broadcast().requests().datagrams();
	let broadcast = origin
		.consume()
		.with_stats(session.clone())
		.request("live", None)
		.await
		.unwrap();

	let missing = broadcast.datagrams("missing").unwrap();
	requests
		.requested()
		.await
		.unwrap()
		.reject(crate::Error::Stream(crate::StreamError::NotFound));
	drop(missing);
	let reader = broadcast.datagrams("audio").unwrap();
	let second = reader.clone();
	drop(reader.clone());
	assert_eq!(session.tracks()[0].egress.subscriptions, 2);
	assert_eq!(drain(&registry).sessions[0].presence.subscribers, Some(0));
	assert!(drain(&registry).track_activity.is_empty());
	assert!(windows.snapshot().unwrap().windows.is_empty());

	let _producer = requests.requested().await.unwrap().accept(Default::default());
	let report = drain(&registry);
	assert_eq!(report.sessions[0].presence.subscribers, Some(1));
	assert_eq!(report.track_activity.len(), 1);
	let row = &report.track_activity[0];
	assert_eq!(row.name.as_ref(), "audio");
	assert_eq!(row.active_subscriptions(), 2);
	let active = windows.snapshot().unwrap();
	assert_eq!(active.windows.len(), 1);
	assert_eq!(active.windows[0].name.as_ref(), "audio");
	assert_eq!(active.windows[0].end, None);
	let mut lookup = broadcast.datagrams_lookup("audio").unwrap();
	assert_eq!(drain(&registry).track_activity[0].subscriptions_started, 2);
	lookup.set_priority(1);
	lookup.set_priority(2);
	assert_eq!(drain(&registry).track_activity[0].active_subscriptions(), 3);
	drop((reader, second, lookup));
	assert_eq!(drain(&registry).sessions[0].presence.subscribers, Some(0));
	assert_eq!(drain(&registry).track_activity[0].subscriptions_ended, 3);
	assert_eq!(windows.snapshot().unwrap().windows[0].end, Some(Instant::now()));
}

#[cfg(feature = "async")]
#[kio::test]
async fn track_activity_reports_never_wake_lazy_producers() {
	use crate::model::ProduceTest;
	use std::task::Wake;
	#[derive(Default)]
	struct Flag(AtomicBool);
	impl Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Relaxed);
		}
	}

	let registry = Registry::new(
		Config::new()
			.with_activity_windows([Tier::default()], 1)
			.with_track_activity(1),
	);
	let windows = registry.activity_windows().unwrap();
	let session = registry.tier(Tier::default()).session(SessionInfo::new(Path::empty()));
	let origin = crate::origin::Config::default().produce();
	let route = origin.route("live", Default::default()).unwrap();
	let mut requests = route.broadcast().requests();
	let broadcast = origin
		.consume()
		.with_stats(session)
		.request("live", None)
		.await
		.unwrap();
	let lazy = broadcast.track("video").unwrap();
	let flag = Arc::new(Flag::default());
	let waiter = kio::Waiter::new(flag.clone().into());
	assert!(requests.poll_requested_track(&waiter).is_pending());
	for _ in 0..3 {
		assert!(drain(&registry).track_activity.is_empty());
		assert!(windows.snapshot().unwrap().windows.is_empty());
		assert!(!flag.0.load(Relaxed));
		assert!(requests.poll_requested_track(&waiter).is_pending());
	}
	let subscribing = lazy.subscribe(None);
	let request = requests.requested_track().await.unwrap();
	assert!(flag.0.swap(false, Relaxed));
	let producer = request.accept(None);
	let reader = subscribing.await.unwrap();
	let mut demand = producer.demand();
	assert!(demand.wanted_changed().await.unwrap());
	assert_eq!(drain(&registry).track_activity[0].active_subscriptions(), 1);
	drop(reader);
	assert!(!demand.wanted_changed().await.unwrap());
	assert!(demand.poll_wanted_changed(&waiter).is_pending());
	flag.0.store(false, Relaxed);
	for _ in 0..3 {
		assert_eq!(drain(&registry).track_activity[0].active_subscriptions(), 0);
		assert!(windows.snapshot().unwrap().windows[0].end.is_some());
		assert!(!flag.0.load(Relaxed));
		assert!(!demand.wanted());
		assert!(demand.poll_wanted_changed(&waiter).is_pending());
	}
	let _metadata = broadcast.meta("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(drain(&registry).track_activity[0].subscriptions_started, 1);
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

#[kio::test]
async fn announce_guard_records_bytes_on_open_and_close() {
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
fn aggregate_reclaims_churn_without_a_scrape() {
	let registry = Registry::aggregate(Config::new().with_exclude(".stats".parse().unwrap()));
	let Storage::Aggregate(total) = &registry.storage else {
		unreachable!()
	};
	let count = if cfg!(miri) { 4 } else { 4096 };
	let mut guards = Vec::new();
	for i in 0..count {
		let path = Path::new(&format!("room/{i}")).unwrap();
		let handle = registry.tier(Tier::new(path.clone()));
		let info = || SessionInfo::new(path.clone()).with_root(path.clone());
		let session = handle.session(info());
		let wire = session.wire(counters(3, 4));
		session.egress(Path::from_static(".stats/node/peer")).meter().bytes(13);
		session.route_changed(2);
		session.control(Message::Session, 5, false);
		session.retag(Tier::default(), Path::empty());
		assert_eq!(session.inner.as_ref().unwrap().generation.load(Relaxed), 0);
		let scope = session.egress(&path);
		let a = scope.subscribe();
		let b = scope.subscribe();
		scope.meter().bytes(7);
		drop((a, b));
		drop(session.ingress(&path).announce());
		handle.request(info()).ingress(&path).meter().bytes(11);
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
	drop(full.tier(Tier::default()).session(SessionInfo::new(Path::empty())));
	let mut report = drain(&full);
	assert!(!report.sessions.is_empty());
	registry.report(&mut report, Instant::now());
	assert!(report.sessions.is_empty() && report.traffic.is_empty());
}

#[kio::test]
async fn selected_activity_windows() {
	use kio::clock::sim::advance;
	let secs = Duration::from_secs;
	let other = Tier::new(Path::from_static("other"));
	let ignored = Tier::new(Path::from_static("ignored"));
	let start = Instant::now();
	let registry = Registry::new(
		Config::new()
			.with_track_activity(1)
			.with_activity_windows([Tier::default(), other.clone()], 1),
	);
	let windows = registry.activity_windows().unwrap();
	let session = |tier| registry.tier(tier).session(SessionInfo::new(Path::empty()));
	let path = Path::from_static("live");
	let default = session(Tier::default());
	let named = session(other);
	let excluded = session(ignored);
	let _noise = excluded.egress(&path).track("noise").subscribe();
	let _same = excluded.egress(&path).track("video").subscribe();
	advance(secs(1)).await;
	let first = default.egress(&path).track("video").subscribe();
	advance(secs(2)).await;
	let second = named.egress(&path).track("video").subscribe();
	advance(secs(1)).await;
	drop(first);
	let live = windows.snapshot().unwrap();
	assert_eq!(live.since, Some(start));
	assert_eq!(live.at, start.saturating_add(secs(4)));
	assert_eq!(live.wall, kio::clock::wall());
	assert_eq!(live.windows.len(), 1);
	let row = &live.windows[0];
	assert_eq!((&row.path, row.name.as_ref()), (&path, "video"));
	assert_eq!((row.start, row.end), (start.saturating_add(secs(1)), None));
	advance(secs(1)).await;
	drop(second);
	advance(secs(2)).await;
	let report = drain(&registry);
	assert_eq!(report.track_activity[0].name.as_ref(), "noise");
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
	let session = registry.tier(Tier::default()).session(SessionInfo::new(Path::empty()));
	let live = session.egress(Path::from_static("live"));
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
	let ctx = first
		.tier(Tier::new(Path::from_static("other")))
		.session(SessionInfo::new(Path::empty()));
	let track = ctx.egress(Path::from_static("live")).track("video");
	ctx.retag(Tier::default(), Path::empty());
	let reader = track.subscribe();
	ctx.retag(Tier::new(Path::from_static("other")), Path::empty());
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
	let subscribe = |registry: &Registry| {
		registry
			.tier(Tier::default())
			.session(SessionInfo::new(Path::empty()))
			.egress(Path::from_static("live"))
			.track("video")
			.subscribe()
	};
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
