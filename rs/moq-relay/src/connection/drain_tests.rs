//! What [`draining`] reports when the lease hears of the session's end before the drain does.

use super::*;
use moq_auth::lease::{self, Reason};
use moq_net::transport::memory;
use std::time::Duration;

/// How long the drain hears of a close after the lease does: another thread's scheduling, or
/// the link under the session closing first.
const GAP: Duration = Duration::from_secs(1);

/// Drain a session with one credential, closed by `end`, and return the reason reported.
/// `end` returns the lease unless it revoked it, since dropping it revokes it too.
async fn drained(end: impl FnOnce(&moq_net::Session, lease::Producer) -> Option<lease::Producer>) -> Reason {
	let version: moq_net::Version = "moq-lite-07".parse().unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (dialing, accepting) = memory::pair(config);
	let now = moq_net::clock::Instant::now();

	let all = moq_auth::Prefix::all;
	let (decider, consumer) = lease::Producer::new(moq_auth::Grant::new(all(), all()));
	let lease = auth::Lease::new("/", consumer).unwrap();
	let (client, (session, mut lease)) = tokio::join!(
		async {
			let client = moq_net::Client::new().with_versions(version.into());
			let (session, driver) = client.connect(now, dialing).await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			session
		},
		async {
			let server = moq_net::Server::new().with_versions(version.into());
			let mut request = server.handshake(now, accepting).await.unwrap();
			let lease = lease
				.preparing(request.auth(), request.requests(), request.role())
				.unwrap();
			let (session, driver) = request.ok().await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			(session, lease)
		},
	);
	let session = Session::from(session);

	// Supervised first, so the relay has answered the credential the client presents.
	let ended = kio::clock::timeout(GAP, lease.outcome()).await;
	assert!(ended.is_err(), "the lease ended before the drain: {ended:?}");

	let _decider = end(&client, decider);
	let left = async {
		session.closed().await;
		kio::clock::sleep(GAP).await;
	};
	let mut publishing = Publishing::new(&lease);
	draining(&session, &mut lease, &None, &mut publishing, left, Reason::Shutdown)
		.await
		.reason
}

/// Regression: a session closed at the drain deadline reported `dropped`, because the close
/// withdrew its credentials before the drain heard of it.
#[kio::test]
async fn a_close_heard_by_the_lease_first_reports_the_drain() {
	let reason = drained(|client, decider| {
		client.abort(moq_net::Error::Session(moq_net::SessionError::Cancel));
		Some(decider)
	})
	.await;
	assert_eq!(reason, Reason::Shutdown);
}

/// The decider's own verdict still wins over the drain.
#[kio::test]
async fn a_revocation_while_draining_keeps_its_reason() {
	let reason = drained(|_, decider| {
		decider.revoke(Reason::Refused);
		None
	})
	.await;
	assert_eq!(reason, Reason::Refused);
}
