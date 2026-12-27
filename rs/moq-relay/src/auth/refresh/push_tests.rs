//! A push asks the decider about every credential a session holds or is presenting, and every
//! empty token names the one connection credential.

use super::super::{Lease, Watch};
use super::tests::{added, connect_both as connect, paced};
use super::{Grant, lease};
use crate::auth::Metadata;
use futures_util::FutureExt;
use moq_auth::Prefix;
use std::collections::BTreeMap;
use std::time::Duration;

/// A grant to publish and dial `prefix`, whose metadata names `user`.
fn grant(prefix: &str, user: &str) -> Grant {
	let prefix: Prefix = prefix.parse().unwrap();
	let mut grant = Grant::new(prefix.clone(), moq_auth::Prefixes::new());
	grant.dial = prefix.into();
	grant.metadata = BTreeMap::from([("user".into(), user.into())]);
	grant
}

/// The user a tunnel to `path` would carry.
fn user(metadata: &Metadata, path: &str) -> String {
	metadata.dialed(path).expect("a credential covers it")["user"].clone()
}

/// Run `work` while the lease watches its credentials, which must not end the session.
async fn during<T>(lease: &mut Lease, work: impl Future<Output = T>) -> T {
	tokio::select! {
		biased;
		reason = lease.ended() => panic!("the session ended: {reason}"),
		done = work => done,
	}
}

/// Let the lease take every update already made.
async fn settle(lease: &mut Lease) {
	during(lease, kio::clock::sleep(Duration::from_millis(1))).await;
}

/// Whether the decider was asked about `credential` since this last looked.
fn asked(credential: &lease::Producer) -> bool {
	credential.revalidate_requested().now_or_never().is_some()
}

/// How many credentials the lease holds.
fn credentials(lease: &Lease) -> usize {
	let Watch::Refresh(refresh) = &lease.watch else {
		unreachable!("prepared for in-band AUTH")
	};
	refresh.credentials.len()
}

#[tokio::test(start_paused = true)]
async fn a_token_verified_across_a_push_is_asked_about_again() {
	let (owner, consumer) = lease::Producer::new(grant("a", "owner"));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let auth = client.auth();

	let across = auth.add("across").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	lease.revalidate();
	assert!(asked(&owner));
	let (credential, consumer) = lease::Producer::new(grant("b", "across"));
	admission.grant(consumer);
	during(&mut lease, across.answered()).await.unwrap();
	assert!(asked(&credential), "the answer predates the push");

	let after = auth.add("after").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	let (credential, consumer) = lease::Producer::new(grant("c", "after"));
	admission.grant(consumer);
	during(&mut lease, after.answered()).await.unwrap();
	assert!(!asked(&credential), "the decider was asked after the push");

	lease.revalidate();
	assert!(asked(&credential));
}

/// The connection's own lease answers the next empty token even while the session holds no
/// credential of its own, so a push covers it then too.
#[tokio::test(start_paused = true)]
async fn a_push_asks_about_a_connection_credential_the_session_does_not_hold() {
	let (owner, consumer) = lease::Producer::new(grant("a", "owner"));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let auth = client.auth();
	let attached = auth.add("attached").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	admission.grant(lease::Consumer::fixed(grant("b", "attached")));
	during(&mut lease, attached.answered()).await.unwrap();

	let mut moved = grant("a", "owner");
	moved.root = Some("elsewhere".into());
	owner.update(moved);
	settle(&mut lease).await;
	assert_eq!(credentials(&lease), 1, "only the attachment is left");

	lease.revalidate();
	assert!(asked(&owner));
}

/// Every empty token shares one credential, whose re-check and end reach each stream. The session
/// presents one at setup and may hold one more; the rest wait for it to be withdrawn.
#[tokio::test(start_paused = true)]
async fn empty_tokens_share_the_connection_credential() {
	let (owner, consumer) = lease::Producer::new(grant("a", "owner"));
	let (lease, _admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let auth = client.auth();
	let reissued = during(&mut lease, added(&auth, "")).await.unwrap();
	assert_eq!(credentials(&lease), 1);
	let flood: Vec<_> = (0..8).map(|_| auth.add("").unwrap()).collect();
	during(&mut lease, kio::clock::sleep(Duration::from_secs(60))).await;
	for waiting in &flood {
		assert!(waiting.answered().now_or_never().is_none(), "issued past the cap");
	}
	drop(flood);

	owner.update(grant("b", "owner"));
	settle(&mut lease).await;
	assert!(reissued.grant().peek().unwrap().publish.matches("b/cam"));

	drop(reissued);
	settle(&mut lease).await;
	assert_eq!(credentials(&lease), 1, "another stream's end took it");
	let reissued = during(&mut lease, added(&auth, "")).await.unwrap();
	assert!(reissued.grant().peek().unwrap().publish.matches("b/cam"));

	owner.revoke(lease::Reason::Refused);
	assert_eq!(lease.ended().await, lease::Reason::Refused);
	reissued.closed().await;
}

/// Presenting a token the session already holds shares its credential: nobody verifies it again,
/// and it lasts until the last stream presenting it is withdrawn.
#[tokio::test(start_paused = true)]
async fn a_held_token_presented_again_is_not_verified_again() {
	let (lease, mut admissions) = paced(lease::Consumer::fixed(grant("a", "owner")), None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let auth = client.auth();
	let first = auth.add("token").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	let (credential, consumer) = lease::Producer::new(grant("b", "token"));
	admission.grant(consumer);
	during(&mut lease, first.answered()).await.unwrap();
	assert_eq!(credentials(&lease), 2);

	let again = during(&mut lease, added(&auth, "token")).await.unwrap();
	assert!(again.grant().peek().unwrap().publish.matches("b/cam"));
	assert_eq!(credentials(&lease), 2);
	assert!(admissions.next().now_or_never().is_none(), "verified twice");

	lease.revalidate();
	assert!(asked(&credential));
	credential.update(grant("c", "token"));
	settle(&mut lease).await;
	for stream in [&first, &again] {
		assert!(stream.grant().peek().unwrap().publish.matches("c/cam"));
	}

	drop(first);
	settle(&mut lease).await;
	assert_eq!(credentials(&lease), 2, "another stream still presents it");
	drop(again);
	settle(&mut lease).await;
	assert_eq!(credentials(&lease), 1);
}

/// A session holds a bounded number of credentials; one more is refused undecided, unverified,
/// and admitted once another is withdrawn.
#[tokio::test(start_paused = true)]
async fn a_credential_past_the_cap_waits_for_a_place() {
	let (lease, mut admissions) = paced(lease::Consumer::fixed(grant("a", "owner")), None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let auth = client.auth();
	let mut held = Vec::new();
	for index in 1..super::MAX_CREDENTIALS {
		let token = auth.add(format!("token{index}")).unwrap();
		let admission = during(&mut lease, admissions.next()).await.unwrap();
		admission.grant(lease::Consumer::fixed(grant("b", "token")));
		during(&mut lease, token.answered()).await.unwrap();
		held.push(token);
	}
	assert_eq!(credentials(&lease), super::MAX_CREDENTIALS);

	let over = auth.add("over").unwrap();
	during(&mut lease, kio::clock::sleep(Duration::from_secs(60))).await;
	assert!(over.answered().now_or_never().is_none());
	assert!(admissions.next().now_or_never().is_none(), "verified past the cap");

	held.pop();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	admission.grant(lease::Consumer::fixed(grant("c", "over")));
	during(&mut lease, over.answered()).await.unwrap();
	assert_eq!(credentials(&lease), super::MAX_CREDENTIALS);
}

/// Presenting the connection credential again ranks it last presented, until that stream leaves.
#[tokio::test(start_paused = true)]
async fn an_empty_token_ranks_the_connection_credential_while_it_is_presented() {
	let (_owner, consumer) = lease::Producer::new(grant("a", "owner"));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let metadata = lease.metadata();
	let auth = client.auth();
	let attached = auth.add("attached").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	admission.grant(lease::Consumer::fixed(grant("a", "attached")));
	during(&mut lease, attached.answered()).await.unwrap();
	assert_eq!(user(&metadata, "a"), "attached");

	let again = during(&mut lease, added(&auth, "")).await.unwrap();
	assert_eq!(user(&metadata, "a"), "owner");
	drop(again);
	settle(&mut lease).await;
	assert_eq!(user(&metadata, "a"), "attached");
}

/// Every credential's decider hears the session publish, since any of them may be what lets it:
/// one verified across the change once it is held, and one presented later from the start.
#[tokio::test(start_paused = true)]
async fn publishing_reaches_every_credential() {
	let (owner, consumer) = lease::Producer::new(grant("a", "owner"));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let auth = client.auth();
	let held = auth.add("held").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	assert_eq!(admission.request.publishing, None);
	let (credential, consumer) = lease::Producer::new(grant("b", "held"));
	admission.grant(consumer);
	during(&mut lease, held.answered()).await.unwrap();

	let across = auth.add("across").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	assert_eq!(admission.request.publishing, None);
	lease.set_publishing(true);
	for decider in [&owner, &credential] {
		assert_eq!(decider.publishing_changed().now_or_never(), Some(true));
	}
	let (credential, consumer) = lease::Producer::new(grant("c", "across"));
	admission.grant(consumer);
	during(&mut lease, across.answered()).await.unwrap();
	let heard = credential.publishing_changed().now_or_never();
	assert_eq!(heard, Some(true), "the answer predates the session publishing");

	let after = auth.add("after").unwrap();
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	assert_eq!(admission.request.publishing, Some(true));
	lease.set_publishing(false);
	let (credential, consumer) = lease::Producer::new(grant("d", "after"));
	admission.grant(consumer);
	during(&mut lease, after.answered()).await.unwrap();
	let heard = credential.publishing_changed().now_or_never();
	assert_eq!(heard, Some(false), "admitted as publishing, then it stopped");
}
