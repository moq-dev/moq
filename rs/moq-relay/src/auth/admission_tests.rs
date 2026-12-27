//! Admission and lease behavior for a gateway embedding the relay.

use crate::{auth, cluster};
use axum::http;
use moq_auth::{Grant, Prefix, Prefixes, Role, Transport, lease};

fn prefixes(texts: &[&str]) -> Prefixes {
	texts.iter().map(|text| text.parse::<Prefix>().unwrap()).collect()
}

#[tokio::test]
async fn gateway_admission_scopes_origins_and_revoke_stops_work() {
	let cluster = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	let mut grant = Grant::new(prefixes(&["media"]), prefixes(&["watch"]));
	grant.root = Some("canonical".into());
	grant.tier = Some("gateway".into());
	let decider = tokio::spawn(crate::task::boxed(async move {
		let admission = admissions.next().await.expect("gateway asks to connect");
		assert_eq!(admission.request.transport, Transport::Rtmp);
		let (producer, consumer) = lease::Producer::new(grant);
		admission.grant(consumer);
		producer
	}));

	let mut request = auth.request(Transport::Rtmp, "/legacy");
	request.role = Some(Role::Publisher);
	let admitted = cluster.admit(&auth, request).await.unwrap();
	assert_eq!(admitted.lease.granted().root.as_str(), "canonical");
	assert_eq!(admitted.publisher.as_ref().unwrap().allowed(), prefixes(&["media"]));
	assert!(
		admitted.subscriber.is_none(),
		"publisher-only gateway must not subscribe"
	);

	let producer = decider.await.unwrap();
	producer.revoke(lease::Reason::Refused);
	assert_eq!(
		auth::hold(admitted.lease, std::future::pending::<()>()).await,
		Err(lease::Reason::Refused)
	);
}

#[tokio::test]
async fn a_gateway_role_without_scope_is_forbidden() {
	let cluster = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	tokio::spawn(crate::task::boxed(async move {
		let admission = admissions.next().await.unwrap();
		admission.grant(lease::Consumer::fixed(Grant::new(
			prefixes(&["media"]),
			Prefixes::new(),
		)));
	}));
	let mut request = auth.request(Transport::WebRtc, "/room");
	request.role = Some(Role::Subscriber);
	assert!(matches!(
		cluster.admit(&auth, request).await,
		Err(auth::Error::Forbidden(_))
	));
}

#[tokio::test]
async fn completed_gateway_work_closes_its_lease() {
	let cluster = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	let decider = tokio::spawn(crate::task::boxed(async move {
		let admission = admissions.next().await.unwrap();
		let (producer, consumer) = lease::Producer::new(Grant::new(prefixes(&["media"]), Prefixes::new()));
		admission.grant(consumer);
		producer
	}));
	let admitted = cluster
		.admit(&auth, auth.request(Transport::Srt, "/room"))
		.await
		.unwrap();
	let producer = decider.await.unwrap();
	assert_eq!(auth::hold(admitted.lease, async { 7 }).await, Ok(7));
	assert_eq!(producer.closed().await.0, lease::Reason::Session("done".into()));
}

#[tokio::test]
async fn a_narrowed_gateway_grant_stops_work() {
	let cluster = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	let decider = tokio::spawn(crate::task::boxed(async move {
		let admission = admissions.next().await.unwrap();
		let (producer, consumer) = lease::Producer::new(Grant::new(prefixes(&["media"]), Prefixes::new()));
		admission.grant(consumer);
		producer
	}));
	let mut request = auth.request(Transport::Rtmp, "/room");
	request.role = Some(Role::Publisher);
	let admitted = cluster.admit(&auth, request).await.unwrap();
	let producer = decider.await.unwrap();
	producer.update(Grant::new(prefixes(&["media/video"]), Prefixes::new()));
	assert_eq!(
		auth::hold(admitted.lease, std::future::pending::<()>()).await,
		Err(lease::Reason::Narrowed)
	);
}

#[tokio::test]
async fn a_moved_gateway_tier_retags_its_stats() {
	use moq_net::stats;

	let mut cluster = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
	cluster.stats = stats::Registry::new(stats::Config::new());
	let registry = cluster.stats.clone();
	let active = |tier: &'static str| {
		registry
			.snapshot()
			.sessions()
			.into_iter()
			.find(|(t, _)| *t == stats::Tier::new(moq_net::Path::from_static(tier)))
			.map_or(0, |(_, presence)| presence.active())
	};

	let (auth, mut admissions) = auth::Auth::embedded("edge");
	let mut grant = Grant::new(prefixes(&["media"]), Prefixes::new());
	grant.tier = Some("gateway".into());
	let decider = tokio::spawn(crate::task::boxed({
		let grant = grant.clone();
		async move {
			let admission = admissions.next().await.unwrap();
			let (producer, consumer) = lease::Producer::new(grant);
			admission.grant(consumer);
			producer
		}
	}));
	let admitted = cluster
		.admit(&auth, auth.request(Transport::Srt, "/room"))
		.await
		.unwrap();
	let producer = decider.await.unwrap();
	assert_eq!(active("gateway"), 1);

	let work = tokio::spawn(crate::task::boxed(auth::hold(
		admitted.lease,
		std::future::pending::<()>(),
	)));
	grant.tier = Some("moved".into());
	producer.update(grant);
	kio::clock::timeout(std::time::Duration::from_secs(5), async {
		while active("moved") != 1 {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("the held lease retags the admitted stats");
	assert_eq!(active("gateway"), 0);
	work.abort();
}

#[tokio::test(start_paused = true)]
async fn new_tiers_over_the_limit_fail_admission_and_end_a_gateway_lease() {
	let mut config = crate::stats::Config {
		mode: Some(crate::stats::Mode::Full),
		..Default::default()
	};
	config.registry.max_tiers = 1;
	let cluster = cluster::Cluster::spawn(cluster::Options::default().with_stats(config)).unwrap();
	let (auth, mut admissions) = auth::Auth::embedded("test");
	let grant = |tier: &str| {
		let mut grant = Grant::new(prefixes(&["media"]), Prefixes::new());
		grant.tier = Some(tier.into());
		grant
	};
	let (owner, consumer) = lease::Producer::new(grant("edge"));
	let (admitted, ()) = tokio::join!(cluster.admit(&auth, auth.request(Transport::Srt, "/room")), async {
		admissions.next().await.unwrap().grant(consumer)
	});
	let mut admitted = admitted.unwrap();
	owner.update(grant("other"));
	assert_eq!(admitted.lease.ended().await, super::TIER_LIMIT.into());
	assert_eq!(admitted.lease.tier.get().as_str(), "edge");
	drop(admitted);
	cluster.stats.report(&mut Default::default(), kio::clock::now());

	for tier in ["other", "edge", ""] {
		let (result, ()) = tokio::join!(
			cluster.admit_session(&auth, auth.request(Transport::Quic, "/room"), None),
			async {
				admissions
					.next()
					.await
					.unwrap()
					.grant(lease::Consumer::fixed(grant(tier)))
			}
		);
		if tier == "other" {
			assert!(matches!(result, Err(auth::Error::Forbidden(reason)) if reason == super::TIER_LIMIT));
		} else {
			assert_eq!(result.unwrap().lease.granted().tier.as_str(), tier);
		}
	}
	let rows = cluster.stats.snapshot().sessions();
	assert_eq!(rows.len(), 2);
	assert_eq!(rows[0].0.as_str(), "");
	assert_eq!(rows[0].1.sessions_refused.forbidden, 1);
	assert_eq!(rows[0].1.sessions_started, 1);
	assert_eq!(rows[1].0.as_str(), "edge");
	assert_eq!(rows[1].1.sessions_started, 2);
}

#[tokio::test(start_paused = true)]
async fn gateway_admission_refuses_once_in_the_shared_stats_registry() {
	let cluster = cluster::Cluster::spawn(cluster::Options::default().with_stats(crate::stats::Config {
		mode: Some(crate::stats::Mode::Full),
		..Default::default()
	}))
	.unwrap();
	let registry = cluster.stats.clone();
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	let (result, ()) = tokio::join!(
		cluster.admit(&auth, auth.request(Transport::Srt, "/unattributed")),
		async {
			admissions
				.next()
				.await
				.unwrap()
				.refuse(auth::Error::Refused(Default::default()));
		}
	);
	assert!(matches!(result, Err(auth::Error::Refused(_))));
	let values = registry.snapshot().sessions();
	assert_eq!(values.len(), 1);
	assert_eq!(values[0].0, moq_net::stats::Tier::default());
	assert_eq!(values[0].1.sessions_refused.refused, 1);
	assert_eq!(values[0].1.sessions_started, 0);
	let mut report = moq_net::stats::Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	assert_eq!(
		report.sessions[0].label.as_str(),
		"",
		"a refused admission counts under the empty label"
	);
}

#[tokio::test]
async fn embedded_expired_refusals_keep_verified_root_and_tier() {
	tokio::time::pause();
	let cluster = cluster::Cluster::spawn(cluster::Options::default().with_stats(crate::stats::Config {
		mode: Some(crate::stats::Mode::Full),
		..Default::default()
	}))
	.unwrap();
	let registry = cluster.stats.clone();
	registry
		.try_tier(moq_net::stats::Tier::new(moq_net::Path::from_static("edge")))
		.unwrap();
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	for tier in [None, Some("edge")] {
		let mut refusal = moq_auth::Refusal::default();
		refusal.reason = moq_auth::refusal::Reason::Expired;
		refusal.root = Some("verified/tenant".into());
		refusal.tier = tier.map(str::to_owned);
		let expected = refusal.clone();
		let (result, ()) = tokio::join!(
			cluster.admit(&auth, auth.request(Transport::Rtmp, "/attacker/path")),
			async {
				admissions.next().await.unwrap().refuse(auth::Error::Refused(refusal));
			}
		);
		let Err(auth::Error::Refused(actual)) = result else {
			panic!("expected typed refusal")
		};
		assert_eq!(actual, expected);
	}
	let mut report = moq_net::stats::Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	assert_eq!(report.sessions.len(), 2);
	for entry in report.sessions {
		assert!(["", "edge"].contains(&entry.tier.as_str()));
		assert_eq!(entry.label.as_str(), "verified/tenant");
		let presence = entry.presence;
		assert_eq!(presence.sessions_started, 0);
		assert_eq!(presence.sessions_refused.expired, 1);
	}
}

/// A capped credential refused on a transport that cannot pace it reports, and counts
/// under, the grant's own label and an already admitted tier. A revalidated cap on a live session ends its
/// lease instead, as a session termination rather than an admission refusal.
#[tokio::test]
async fn unenforced_cap_refusals_keep_the_grants_label_and_tier() {
	use moq_net::stats::{Registry, Report};
	let rate = moq_auth::Rate::from_bps(8000).unwrap();
	let mut grant = Grant::new(prefixes(&["media"]), prefixes(&["watch"]));
	grant.subscribe.rate = Some(rate);
	grant.label = Some("tenant/key".into());
	grant.tier = Some("edge".into());
	let unenforced = |err: auth::Error| match err {
		auth::Error::Unenforced {
			label, tier, reason, ..
		} => {
			assert_eq!(label.as_deref(), Some("tenant/key"));
			assert_eq!(tier.as_deref(), Some("edge"));
			assert_eq!(reason, auth::caps::UNENFORCED);
		}
		err => panic!("expected an unenforced refusal, got {err:?}"),
	};

	let registry = Registry::new(Default::default());
	registry
		.try_tier(moq_net::stats::Tier::new(moq_net::Path::from_static("edge")))
		.unwrap();
	let mut cluster = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
	cluster.shared_mut().refusals = crate::refusals::Refusals::new(&registry);
	let (auth, mut admissions) = auth::Auth::embedded("edge");
	let decided = grant.clone();
	let decider = tokio::spawn(crate::task::boxed(async move {
		let admission = admissions.next().await.unwrap();
		assert_eq!(admission.request.transport, Transport::WebSocket);
		admission.grant(lease::Consumer::fixed(decided));
	}));
	let request = auth.request(Transport::WebSocket, "/room");
	let Err(err) = cluster.admit_session(&auth, request, None).await else {
		panic!("a session admitted a cap without a pacer");
	};
	decider.await.unwrap();
	assert_eq!(http::StatusCode::from(&err), http::StatusCode::FORBIDDEN);
	assert_eq!(moq_net::SessionError::from(&err), moq_net::SessionError::Unauthorized);
	unenforced(err);

	let mut report = Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	let [entry] = report.sessions.as_slice() else {
		panic!("expected one attributed entry: {:?}", report.sessions);
	};
	assert_eq!(entry.label.as_str(), "tenant/key");
	assert_eq!(entry.tier.as_str(), "edge");
	assert_eq!(entry.presence.sessions_refused.forbidden, 1);

	// A gateway that paces only publishing refuses a subscribe cap the same way.
	let limits = auth::Limits {
		publish: Some(moq_net::bandwidth::Limit::default()),
		..auth::Limits::default()
	};
	let Err(err) = auth::Lease::gateway("/room", lease::Consumer::fixed(grant), limits) else {
		panic!("an uncapped gateway admitted a subscribe cap");
	};
	unenforced(err);
}

fn tunnel(dial: &[&str], accept: &[&str]) -> Grant {
	let mut grant = Grant::default();
	grant.dial = prefixes(dial);
	grant.accept = prefixes(accept);
	grant
}

/// Tunnel rights alone admit a session, as do push rights on a relay whose links carry pushes, with
/// no origin to read or publish. A SETUP role asks for a MoQ direction, which they do not grant, and a mount the
/// origin refuses still admits nothing.
#[tokio::test]
async fn a_tunnel_or_push_grant_admits_without_an_origin() {
	let mut options = cluster::Options::default();
	options.kixel.enabled = true;
	let cluster = cluster::Cluster::spawn(options).unwrap();
	let plain = cluster::Cluster::spawn(cluster::Options::default()).unwrap();
	let mut push = Grant::default();
	push.push = prefixes(&["logs"]);
	let mut listen = Grant::default();
	listen.listen = prefixes(&["logs"]);
	for grant in [tunnel(&["svc"], &[]), tunnel(&[], &["svc"]), push, listen] {
		let admit_to = |cluster, grant: Grant, role: Option<Role>| {
			let cluster: &cluster::Cluster = cluster;
			async move {
				let (auth, mut admissions) = auth::Auth::embedded("edge");
				let mut request = auth.request(Transport::Quic, "/room");
				request.role = role;
				let (admitted, ()) = tokio::join!(cluster.admit(&auth, request), async {
					admissions.next().await.unwrap().grant(lease::Consumer::fixed(grant));
				});
				admitted
			}
		};
		let admit = |grant, role| admit_to(&cluster, grant, role);
		let tunnels = !grant.dial.is_empty() || !grant.accept.is_empty();
		assert_eq!(admit_to(&plain, grant.clone(), None).await.is_ok(), tunnels);
		let admitted = admit(grant.clone(), None).await.unwrap();
		assert!(admitted.publisher.is_none() && admitted.subscriber.is_none());
		assert_eq!(admitted.lease.granted().dial, grant.dial);
		assert_eq!(admitted.lease.granted().accept, grant.accept);
		assert_eq!(admitted.lease.granted().push, grant.push);
		assert_eq!(admitted.lease.granted().listen, grant.listen);

		for role in [Role::Publisher, Role::Subscriber] {
			assert!(matches!(
				admit(grant.clone(), Some(role)).await,
				Err(auth::Error::Forbidden(_))
			));
		}
		let mut chained = grant;
		chained.mounts.insert(".svc".into(), "a".into());
		chained.mounts.insert(".svc/x".into(), "b".into());
		assert!(matches!(admit(chained, None).await, Err(auth::Error::Forbidden(_))));
	}
}

/// Without a session to re-authorize, narrower tunnel rights end a lease as narrower media
/// rights do, and wider ones do not.
#[tokio::test]
async fn a_sessionless_lease_ends_on_narrower_tunnels() {
	use futures_util::FutureExt;
	for (narrow, wide) in [
		(tunnel(&["svc/one"], &[]), tunnel(&["svc"], &[])),
		(tunnel(&["svc"], &[]), tunnel(&["svc"], &["shell"])),
	] {
		let (producer, consumer) = lease::Producer::new(wide);
		let mut lease = auth::Lease::new("/room", consumer).unwrap();
		producer.update(tunnel(&["svc", "job"], &["shell"]));
		assert!(lease.ended().now_or_never().is_none(), "wider rights ended the lease");
		producer.update(narrow);
		assert_eq!(lease.ended().await, lease::Reason::Narrowed);
	}
}
