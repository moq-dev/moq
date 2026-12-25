//! Which grant tiers [`Observer::forced_by_tier`] charges for the sessions a drain deadline cut.

use std::collections::HashMap;
use std::time::Duration;

use moq_auth::lease;
use moq_net::{stats::Tier, transport::memory};

use super::{Drained, Observer};
use crate::auth::Lease;

const WINDOW: Duration = Duration::from_secs(10);
/// Well over what a step takes to settle, and short of the window.
const STEP: Duration = Duration::from_secs(1);

fn grant(tier: Option<&str>) -> moq_auth::Grant {
	let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
	grant.tier = tier.map(Into::into);
	grant
}

fn tiers<const N: usize>(counts: [(&'static str, usize); N]) -> HashMap<Tier, usize> {
	counts
		.into_iter()
		.map(|(tier, count)| (Tier::new(moq_net::Path::from_static(tier)), count))
		.collect()
}

/// A session the relay supervises, whose client ignores GOAWAY until it closes.
struct Served {
	client: moq_net::Session,
	decider: lease::Producer,
}

/// Admit a session on `grant` and supervise it under `observer`'s drain, answering its AUTH
/// requests if `in_band`, as every transport but a gateway's does. Its stats are disabled.
async fn serve(observer: &Observer, grant: moq_auth::Grant, in_band: bool) -> Served {
	let version: moq_net::Version = "moq-lite-07".parse().unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (dialing, accepting) = memory::pair(config);
	let now = moq_net::clock::Instant::now();
	let spawn = |driver| drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));

	let (decider, consumer) = lease::Producer::new(grant);
	let lease = Lease::new("/", consumer).unwrap();
	let (client, (session, lease)) = tokio::join!(
		async {
			let client = moq_net::Client::new().with_versions(version.into());
			let (session, driver) = client.connect(now, dialing).await.unwrap();
			spawn(driver);
			session
		},
		async {
			let server = moq_net::Server::new().with_versions(version.into());
			let mut request = server.handshake(now, accepting).await.unwrap();
			let lease = match in_band {
				true => lease
					.preparing(request.auth(), request.requests(), request.role())
					.unwrap(),
				false => lease,
			};
			let (session, driver) = request.ok().await.unwrap();
			spawn(driver);
			(session, lease)
		},
	);
	let supervised = crate::connection::supervise(session, lease, observer.serve(), None);
	drop(kio::clock::sim::spawn(async move {
		// The peer closing first is an error here, and what one test does.
		let _ = supervised.await;
	}));
	Served { client, decider }
}

/// Every accepted session counts under its own tier, the default one and accepted links
/// included. A dialed link holds no grant, so only the summary counts it.
#[kio::test]
async fn forced_sessions_count_under_their_grant_tier() {
	let (trigger, observer) = Observer::new(WINDOW);
	let mut link = grant(Some("cluster"));
	link.link = Some(moq_auth::Link::Peer);
	let mut held = Vec::new();
	for grant in [grant(None), grant(Some("paid")), grant(Some("paid")), link] {
		held.push(serve(&observer, grant, true).await);
	}
	let dialed = observer.serve_link();
	let (deadline, draining) = dialed.start_drain();
	assert!(deadline > kio::clock::now());

	trigger.start();
	kio::clock::sleep(STEP).await;
	assert_eq!(observer.forced_by_tier(), HashMap::new(), "counted before the deadline");
	kio::clock::sleep(WINDOW).await;
	drop(draining);
	drop(dialed);

	let drained = observer.drained().await;
	assert_eq!((drained.forced, drained.forced_links), (5, 2));
	assert_eq!(observer.forced_by_tier(), tiers([("", 1), ("paid", 2), ("cluster", 1)]));
}

/// A re-check that moves a session's tier, before the drain or during it, moves which tier
/// the cut counts under, whether or not the session answers in-band AUTH.
#[kio::test]
async fn a_forced_session_counts_under_its_rechecked_tier() {
	for in_band in [true, false] {
		for draining in [true, false] {
			let (trigger, observer) = Observer::new(WINDOW);
			let served = serve(&observer, grant(Some("trial")), in_band).await;
			if draining {
				trigger.start();
				kio::clock::sleep(STEP).await;
			}
			served.decider.update(grant(Some("paid")));
			kio::clock::sleep(STEP).await;
			trigger.start();

			assert_eq!(observer.drained().await.forced, 1);
			assert_eq!(
				observer.forced_by_tier(),
				tiers([("paid", 1)]),
				"in_band={in_band} draining={draining}"
			);
		}
	}
}

/// A session that leaves before the deadline was not cut, so no tier counts it.
#[kio::test]
async fn a_session_leaving_before_the_deadline_is_not_counted() {
	let (trigger, observer) = Observer::new(WINDOW);
	let leaving = serve(&observer, grant(Some("trial")), true).await;
	let staying = serve(&observer, grant(Some("paid")), true).await;
	trigger.start();
	kio::clock::sleep(STEP).await;
	leaving
		.client
		.abort(moq_net::Error::Session(moq_net::SessionError::Cancel));

	assert_eq!(observer.drained().await.forced, 1);
	assert_eq!(observer.forced_by_tier(), tiers([("paid", 1)]));
	drop(staying);
}

/// The per-tier counts live on the observer so the summary stays `Copy`.
#[test]
fn the_drain_summary_is_copy() {
	fn copy<T: Copy>() {}
	copy::<Drained>();
}
