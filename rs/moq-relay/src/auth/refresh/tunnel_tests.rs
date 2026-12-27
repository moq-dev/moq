//! What a live session's `dial`, `accept`, `push`, and `listen` follow: every live credential's
//! tunnel and push rights.

use super::super::{
	Admissions, Lease,
	issue::{Handle, Requests},
};
use super::tests::{added, connect_both as connect, paced};
use super::{Grant, lease};
use crate::auth::Metadata;
use kixel_net::{
	link,
	transport::memory::{self, Session as Memory},
};
use moq_auth::{Prefix, Prefixes};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

fn prefixes(texts: &[&str]) -> Prefixes {
	texts.iter().map(|text| text.parse::<Prefix>().unwrap()).collect()
}

fn tunnel(dial: &[&str], accept: &[&str]) -> Grant {
	let mut grant = Grant::default();
	grant.dial = prefixes(dial);
	grant.accept = prefixes(accept);
	grant
}

/// The tunnel rights the session holds now.
fn held(lease: &Lease) -> Grant {
	let granted = lease.granted();
	let mut grant = Grant::default();
	grant.dial = granted.dial.clone();
	grant.accept = granted.accept.clone();
	grant.push = granted.push.clone();
	grant.listen = granted.listen.clone();
	grant
}

fn push(push: &[&str], listen: &[&str]) -> Grant {
	let mut grant = Grant::default();
	grant.push = prefixes(push);
	grant.listen = prefixes(listen);
	grant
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

/// Attach a credential the decider answers with `consumer`.
async fn attach(
	lease: &mut Lease,
	client: &moq_net::Session,
	admissions: &mut Admissions,
	consumer: lease::Consumer,
) -> moq_net::Result<moq_net::auth::Credential> {
	let auth = client.auth();
	during(lease, async {
		tokio::join!(added(&auth, "attached"), async {
			admissions.next().await.unwrap().grant(consumer);
		})
		.0
	})
	.await
}

/// A session of tunnel rights alone is admitted and re-checked in place, and allows no MoQ.
#[tokio::test(start_paused = true)]
async fn a_tunnel_only_session_is_admitted_and_rechecked_in_place() {
	let (producer, consumer) = lease::Producer::new(tunnel(&["svc"], &[]));
	let (lease, _admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	assert_eq!(held(&lease), tunnel(&["svc"], &[]));
	settle(&mut lease).await;
	let granted = client.auth().grant().peek().expect("the peer is told its grant");
	assert_eq!(granted, moq_net::auth::Grant::default(), "tunnel rights granted MoQ");

	for grant in [
		tunnel(&["svc", "job"], &["shell"]),
		tunnel(&["svc/one"], &[]),
		tunnel(&[], &["shell"]),
	] {
		producer.update(grant.clone());
		settle(&mut lease).await;
		assert_eq!(held(&lease), grant);
	}

	// Nothing left on any verb is no session.
	producer.update(tunnel(&[], &[]));
	assert_eq!(lease.ended().await, lease::Reason::Narrowed);
	assert_eq!(held(&lease), tunnel(&[], &[]), "an ended session kept tunnel rights");
}

/// Push rights are re-checked in place, joined by another credential's, and gone with it. Alone they
/// are no MoQ session, which carries no pushes.
#[tokio::test(start_paused = true)]
async fn push_rights_follow_their_credentials() {
	let beside = |mut grant: Grant| {
		grant.publish = prefixes(&["cam"]).into();
		grant
	};
	let (producer, consumer) = lease::Producer::new(beside(push(&["logs"], &[])));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	assert_eq!(held(&lease), push(&["logs"], &[]));

	producer.update(beside(push(&["logs/one"], &["jobs"])));
	settle(&mut lease).await;
	assert_eq!(held(&lease), push(&["logs/one"], &["jobs"]));
	let consumer = lease::Consumer::fixed(beside(push(&["extra"], &[])));
	let attached = attach(&mut lease, &client, &mut admissions, consumer).await.unwrap();
	assert_eq!(held(&lease), push(&["logs/one", "extra"], &["jobs"]));
	drop(attached);
	settle(&mut lease).await;
	assert_eq!(held(&lease), push(&["logs/one"], &["jobs"]));
	let alone = lease::Consumer::fixed(push(&["extra"], &[]));
	assert!(attach(&mut lease, &client, &mut admissions, alone).await.is_err());

	producer.update(push(&["logs/one"], &["jobs"]));
	assert_eq!(lease.ended().await, lease::Reason::Narrowed);
}

/// Media rights confer no tunnel rights, at admission or once widened.
#[tokio::test(start_paused = true)]
async fn media_grants_confer_no_tunnel() {
	let media = Grant::new(Prefix::all(), Prefix::all());
	let (producer, consumer) = lease::Producer::new(Grant::new(prefixes(&["a"]), Prefixes::new()));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	producer.update(media.clone());
	let attached = attach(&mut lease, &client, &mut admissions, lease::Consumer::fixed(media)).await;
	let _attached = attached.unwrap();
	assert_eq!(held(&lease), Grant::default());
}

/// An attached credential adds its tunnel rights to the session's, follows its own re-checks,
/// and takes them with it when it leaves.
#[tokio::test(start_paused = true)]
async fn an_attached_credential_joins_and_leaves_with_its_tunnel_rights() {
	let initial = tunnel(&["svc"], &[]);
	let (lease, mut admissions) = paced(lease::Consumer::fixed(initial.clone()), None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let (producer, consumer) = lease::Producer::new(tunnel(&["job"], &["shell"]));
	let attached = attach(&mut lease, &client, &mut admissions, consumer).await.unwrap();
	assert_eq!(held(&lease), tunnel(&["svc", "job"], &["shell"]));

	producer.update(tunnel(&["extra"], &[]));
	settle(&mut lease).await;
	assert_eq!(held(&lease), tunnel(&["svc", "extra"], &[]));

	drop(attached);
	settle(&mut lease).await;
	assert_eq!(held(&lease), initial);
}

/// The connection credential's tunnel rights leave while its lease names a grant this session
/// cannot use, and an empty token presenting it again brings back its current ones.
#[tokio::test(start_paused = true)]
async fn a_reissued_connection_credential_brings_back_its_tunnel_rights() {
	let (owner, consumer) = lease::Producer::new(tunnel(&["svc"], &[]));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let consumer = lease::Consumer::fixed(tunnel(&["job"], &[]));
	let _attached = attach(&mut lease, &client, &mut admissions, consumer).await.unwrap();
	assert_eq!(held(&lease), tunnel(&["svc", "job"], &[]));

	let mut moved = tunnel(&["svc"], &[]);
	moved.root = Some("elsewhere".into());
	owner.update(moved);
	settle(&mut lease).await;
	assert_eq!(held(&lease), tunnel(&["job"], &[]), "the attachment holds alone");

	owner.update(tunnel(&["svc"], &["shell"]));
	settle(&mut lease).await;
	assert_eq!(held(&lease), tunnel(&["job"], &[]), "rights returned before the token");
	let auth = client.auth();
	let _reissued = during(&mut lease, added(&auth, "")).await.unwrap();
	assert_eq!(held(&lease), tunnel(&["svc", "job"], &["shell"]));
}

/// A SETUP role trims the MoQ direction it lacks from what a credential grants, never its
/// tunnel or push rights.
#[test]
fn a_role_trims_no_tunnel_rights() {
	let mut grant = tunnel(&["svc"], &["shell"]);
	(grant.push, grant.listen) = (prefixes(&["logs"]), prefixes(&["jobs"]));
	grant.publish = prefixes(&["cam"]).into();
	grant.subscribe = prefixes(&["room"]).into();
	let credential = super::Credential::new(lease::Consumer::fixed(grant));

	let tunnels = moq_net::auth::Grant::default()
		.with_dial(prefixes(&["svc"]))
		.with_accept(prefixes(&["shell"]))
		.with_push(prefixes(&["logs"]))
		.with_listen(prefixes(&["jobs"]));
	let publisher = tunnels.clone().with_publish(prefixes(&["cam"]));
	let subscriber = tunnels.with_subscribe(prefixes(&["room"]));
	assert_eq!(credential.wire(Some(super::Role::Publisher)), publisher);
	assert_eq!(credential.wire(Some(super::Role::Subscriber)), subscriber);
	assert_eq!(credential.wire(None), publisher.with_subscribe(prefixes(&["room"])));
}

/// A grant to dial `dial`, whose metadata names `user`.
fn named(dial: &[&str], user: &str) -> Grant {
	let mut grant = tunnel(dial, &[]);
	grant.metadata = BTreeMap::from([("user".into(), user.into())]);
	grant
}

/// The user named by the metadata a tunnel to `path` would carry.
fn user(metadata: &Metadata, path: &str) -> Option<String> {
	Some(metadata.dialed(path)?.get("user").cloned().unwrap_or_default())
}

/// A renewal whose metadata differs is accepted beside the credential it replaces. A tunnel
/// carries the metadata of the last presented credential covering it, then of the next one.
#[tokio::test(start_paused = true)]
async fn a_tunnel_carries_the_last_presented_credentials_metadata() {
	let (owner, consumer) = lease::Producer::new(named(&["svc", "job"], "old"));
	let (lease, mut admissions) = paced(consumer, None).await;
	let metadata = lease.metadata();
	assert_eq!(
		user(&metadata, "svc/db").as_deref(),
		Some("old"),
		"before protocol setup"
	);
	let (client, _session, mut lease) = connect(lease).await;
	let renewed = lease::Consumer::fixed(named(&["svc"], "new"));
	let renewed = attach(&mut lease, &client, &mut admissions, renewed).await.unwrap();

	assert_eq!(user(&metadata, "svc/db").as_deref(), Some("new"));
	assert_eq!(
		user(&metadata, "job").as_deref(),
		Some("old"),
		"outside the renewal's dial"
	);
	assert_eq!(user(&metadata, "other"), None);

	// A re-check changes a credential's metadata without moving it ahead of a later one.
	owner.update(named(&["svc", "job"], "rechecked"));
	settle(&mut lease).await;
	assert_eq!(user(&metadata, "svc").as_deref(), Some("new"));
	assert_eq!(user(&metadata, "job").as_deref(), Some("rechecked"));

	drop(renewed);
	settle(&mut lease).await;
	assert_eq!(user(&metadata, "svc").as_deref(), Some("rechecked"));

	drop(lease);
	assert_eq!(user(&metadata, "svc"), None, "the lease is gone");
}

/// A push is named by the last presented credential whose `push` covers it, and a tunnel by one whose
/// `dial` does, though another came later.
#[tokio::test(start_paused = true)]
async fn each_right_is_named_by_its_own_credential() {
	let (lease, mut admissions) = paced(lease::Consumer::fixed(named(&["svc"], "dials")), None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let metadata = lease.metadata();
	let pushed = |path| Some(metadata.pushed(path)?["user"].clone());
	assert_eq!(pushed("svc"), None, "dialing is not pushing");
	// A MoQ session needs a right of its own beside `push`.
	let mut grant = push(&["svc"], &[]);
	grant.publish = prefixes(&["cam"]).into();
	grant.metadata = BTreeMap::from([("user".into(), "pushes".into())]);
	let pushes = lease::Consumer::fixed(grant);
	let attached = attach(&mut lease, &client, &mut admissions, pushes).await.unwrap();
	assert_eq!(pushed("svc/logs").as_deref(), Some("pushes"));
	assert_eq!(user(&metadata, "svc/logs").as_deref(), Some("dials"));
	drop(attached);
	settle(&mut lease).await;
	assert_eq!(pushed("svc"), None);
}

/// Credentials rank by when the client presented them, not by when the decider answered.
#[tokio::test(start_paused = true)]
async fn answers_out_of_order_keep_the_presented_order() {
	let (lease, mut admissions) = paced(lease::Consumer::fixed(named(&["svc"], "dialed")), None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let metadata = lease.metadata();
	let auth = client.auth();

	let first = auth.add("first").unwrap();
	let slow = during(&mut lease, admissions.next()).await.unwrap();
	let second = auth.add("second").unwrap();
	let fast = during(&mut lease, admissions.next()).await.unwrap();

	fast.grant(lease::Consumer::fixed(named(&["svc"], "second")));
	during(&mut lease, second.answered()).await.unwrap();
	assert_eq!(user(&metadata, "svc").as_deref(), Some("second"));
	slow.grant(lease::Consumer::fixed(named(&["svc"], "first")));
	during(&mut lease, first.answered()).await.unwrap();
	assert_eq!(user(&metadata, "svc").as_deref(), Some("second"), "a late answer won");

	drop(second);
	settle(&mut lease).await;
	assert_eq!(user(&metadata, "svc").as_deref(), Some("first"));
	drop(first);
	settle(&mut lease).await;
	assert_eq!(user(&metadata, "svc").as_deref(), Some("dialed"));
}

/// A re-check into metadata over the limit ends that credential, and the session with its last.
#[tokio::test(start_paused = true)]
async fn metadata_over_the_limit_ends_its_credential() {
	let (owner, consumer) = lease::Producer::new(named(&["svc"], "dialed"));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, _session, mut lease) = connect(lease).await;
	let metadata = lease.metadata();
	let (producer, consumer) = lease::Producer::new(named(&["svc"], "attached"));
	let _attached = attach(&mut lease, &client, &mut admissions, consumer).await.unwrap();

	let long = "secret".repeat(1000);
	producer.update(named(&["svc"], &long));
	settle(&mut lease).await;
	assert_eq!(user(&metadata, "svc").as_deref(), Some("dialed"));

	owner.update(named(&["svc"], &long));
	let reason = lease.ended().await.to_string();
	assert!(reason.contains("metadata") && !reason.contains("secret"), "{reason}");
	assert_eq!(user(&metadata, "svc"), None);
}

/// What a client says of itself, and what its transport proved, reach the auth server and never
/// the metadata: only the grant sets that.
#[tokio::test(start_paused = true)]
async fn a_clients_own_claims_never_become_metadata() {
	let (auth, mut admissions) = crate::auth::Auth::embedded("test");
	let mut request = auth.request(moq_auth::Transport::Quic, "/room");
	request.query = Some("user=root&metadata=root".into());
	request.identity = Some("root".into());
	request.implementation = Some("root".into());
	let (lease, ()) = tokio::join!(auth.admit(request), async {
		let admission = admissions.next().await.unwrap();
		assert_eq!(admission.request.identity.as_deref(), Some("root"));
		admission.grant(lease::Consumer::fixed(tunnel(&["svc"], &[])));
	});
	let (client, _session, mut lease) = connect(lease.unwrap()).await;
	let metadata = lease.metadata();
	assert!(metadata.dialed("svc").unwrap().is_empty());

	let unnamed = lease::Consumer::fixed(tunnel(&["svc"], &[]));
	let _attached = attach(&mut lease, &client, &mut admissions, unnamed).await.unwrap();
	assert!(metadata.dialed("svc").unwrap().is_empty());
}

/// A gateway's lease has one credential: a re-check updates its metadata in place, and its end
/// leaves none.
#[tokio::test(start_paused = true)]
async fn a_gateway_lease_follows_its_only_credential() {
	let (producer, consumer) = lease::Producer::new(named(&["svc"], "old"));
	let mut lease = Lease::gateway("/room", consumer, Default::default()).unwrap();
	let metadata = lease.metadata();
	assert_eq!(user(&metadata, "svc").as_deref(), Some("old"));
	producer.update(named(&["svc"], "new"));
	settle(&mut lease).await;
	assert_eq!(user(&metadata, "svc").as_deref(), Some("new"));
	producer.revoke(lease::Reason::Refused);
	assert_eq!(lease.ended().await, lease::Reason::Refused);
	assert_eq!(user(&metadata, "svc"), None);
}

/// Looks at `metadata` the moment a link lets its peer dial more, as a tunnel's driver on another
/// thread may.
struct Watching {
	link: link::Link<Memory>,
	metadata: Metadata,
	seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
	issued: kixel_net::auth::Grant,
	/// Each path once it may be dialed, with whom the metadata then named.
	dialed: Vec<(&'static str, Option<String>)>,
	/// Kept, or the link forgets who waits.
	waiter: Option<kio::Waiter>,
}

impl Watching {
	fn look(self: &Arc<Self>) {
		let mut seen = self.seen.lock().unwrap();
		let waiter = kio::Waiter::new(self.clone().into());
		while let Poll::Ready(Ok(issued)) = self.link.poll_issued_changed(&waiter, &seen.issued) {
			for path in ["svc", "job", "extra"] {
				if issued.dial.matches(path) && !seen.issued.dial.matches(path) {
					let user = user(&self.metadata, path);
					seen.dialed.push((path, user));
				}
			}
			seen.issued = issued;
		}
		seen.waiter = Some(waiter);
	}
}

impl std::task::Wake for Watching {
	fn wake(self: Arc<Self>) {
		self.look();
	}
}

/// No path may be dialed before the metadata names who dials it, whether a credential brings it
/// or a re-check widens to it.
#[tokio::test(start_paused = true)]
async fn metadata_leads_every_grant() {
	let (lease, mut admissions) = paced(lease::Consumer::fixed(named(&["svc"], "dialed")), None).await;
	let metadata = lease.metadata();
	let (near, far) = memory::pair(Default::default());
	let (client, driver) = link::connect(near, link::Config::new(), kio::clock::now()).unwrap();
	tokio::spawn(driver.run());
	let request = link::Accept::new(far).request().await.unwrap();
	let (server, driver) = request.ok(link::Config::new(), kio::clock::now()).unwrap();
	tokio::spawn(driver.run());
	let watching = Arc::new(Watching {
		link: server.clone(),
		metadata,
		seen: Default::default(),
	});
	watching.look();

	let (handle, requests) = (Handle::Link(server.control()), Requests::Link(server.control()));
	let mut lease = lease.preparing(handle, requests, None).unwrap();
	let _presented = client.present(link::Credential::new("attached").unwrap());
	let (producer, consumer) = lease::Producer::new(named(&["job"], "attached"));
	let admission = during(&mut lease, admissions.next()).await.unwrap();
	admission.grant(consumer);
	settle(&mut lease).await;
	producer.update(named(&["job", "extra"], "widened"));
	settle(&mut lease).await;

	let seen = std::mem::take(&mut watching.seen.lock().unwrap().dialed);
	let expected = [("svc", "dialed"), ("job", "attached"), ("extra", "widened")];
	assert_eq!(seen, expected.map(|(path, user)| (path, Some(user.to_owned()))));
}
