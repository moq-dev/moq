use super::*;
use futures_util::FutureExt;
use std::time::Duration;

/// Present `token` on `handle` and wait for its first verdict.
pub(super) async fn added(
	handle: &moq_net::auth::Handle,
	token: impl Into<bytes::Bytes>,
) -> moq_net::Result<moq_net::auth::Credential> {
	let credential = handle.add(token)?;
	credential.answered().await?;
	Ok(credential)
}

fn grant(prefix: &str, seconds: u64) -> Grant {
	let mut grant = Grant::new(prefix.parse::<moq_auth::Prefix>().unwrap(), moq_auth::Prefixes::new());
	grant.expires = Some(kio::clock::wall() + Duration::from_secs(seconds));
	grant
}

/// Make the test runtime's clock one that only the test moves, wall time included,
/// so a grant's life is measured exactly. Call it before anything reads the clock.
fn manual() -> kio::clock::Installed {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current())
}

/// A lease for a session at `/room`, and the owner of its grant.
fn leased(grant: Grant) -> (lease::Producer, super::super::Lease) {
	let (owner, consumer) = lease::Producer::new(grant);
	(owner, super::super::Lease::new("/room", consumer).unwrap())
}

/// A registry, and the stats of one session in it.
fn recorded() -> (moq_net::stats::Registry, moq_net::stats::Session) {
	let mut config = moq_net::stats::Config::new();
	config.max_tiers = 0;
	let registry = moq_net::stats::Registry::new(config);
	let stats = registry
		.tier(moq_net::stats::Tier::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room")));
	(registry, stats)
}

/// Present `token` in band and have the decider answer it with `verdict`.
async fn attach(
	client: &moq_net::Session,
	admissions: &mut super::super::Admissions,
	token: impl Into<bytes::Bytes>,
	verdict: lease::Consumer,
) -> moq_net::Result<moq_net::auth::Credential> {
	let auth = client.auth();
	let answer = async { admissions.next().await.unwrap().grant(verdict) };
	tokio::join!(added(&auth, token), answer).0
}

/// Serve `session` as a connection does.
fn supervise(
	session: moq_net::Session,
	lease: super::super::Lease,
	serving: crate::shutdown::Serving,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
	tokio::spawn(crate::task::boxed(crate::connection::supervise(
		session, lease, serving, None,
	)))
}

/// Wait for a GOAWAY, which always points back at this relay.
async fn goaway(client: &moq_net::Session) {
	let draining = client.draining();
	let goaway = kio::wait(|waiter| draining.poll(waiter)).await;
	assert_eq!(goaway.expect("a GOAWAY before the close").uri(), "");
}

/// Whether `future` is still pending once every task has settled. Paused tokio
/// only fires the watchdog when nothing else can run, and never moves the manual clock.
async fn settles_pending(future: impl std::future::Future) -> bool {
	#[expect(
		clippy::disallowed_methods,
		reason = "the watchdog runs on paused tokio, beside the installed manual clock"
	)]
	tokio::time::timeout(Duration::from_secs(1), future).await.is_err()
}

async fn transports() -> (qmux::Session, qmux::Session) {
	let config = || {
		let mut config = qmux::Config::new(qmux::Version::QMux01);
		config.protocol = qmux::Protocol::Negotiate(
			moq_net::Versions::from("moq-lite-07".parse::<moq_net::Version>().unwrap())
				.alpns()
				.iter()
				.map(|alpn| alpn.to_string())
				.collect(),
		);
		config
	};
	let stream = |io| qmux::transport::Stream::new(io);
	let (client, server) = tokio::io::duplex(64 * 1024);
	let ((client, client_driver), (server, server_driver)) = tokio::try_join!(
		qmux::Session::connect(stream(client), config()),
		qmux::Session::accept(stream(server), config())
	)
	.unwrap();
	tokio::spawn(crate::task::boxed(client_driver));
	tokio::spawn(crate::task::boxed(server_driver));
	(client, server)
}

/// A client session and the server session `lease` was prepared for, before supervision.
pub(super) async fn connect(lease: super::super::Lease) -> (moq_net::Session, moq_net::Session, super::super::Lease) {
	connect_origins(lease, moq_tokio::origin::spawn(), moq_tokio::origin::spawn()).await
}

/// [`connect`] with the client publishing `published` and the server subscribing into `received`.
async fn connect_origins(
	lease: super::super::Lease,
	published: moq_net::origin::Producer,
	received: moq_net::origin::Producer,
) -> (moq_net::Session, moq_net::Session, super::super::Lease) {
	let client = moq_net::Client::new().with_publisher(published.consume());
	let (client, session, lease, _driving) = connect_with(lease, client, received, true).await;
	(client, session, lease)
}

/// [`connect`] with a client that declares no SETUP role, wired in both directions.
pub(super) async fn connect_both(
	lease: super::super::Lease,
) -> (moq_net::Session, moq_net::Session, super::super::Lease) {
	let origin = moq_tokio::origin::spawn();
	let client = moq_net::Client::new()
		.with_publisher(origin.consume())
		.with_subscriber(origin);
	let (client, session, lease, _driving) = connect_with(lease, client, moq_tokio::origin::spawn(), true).await;
	(client, session, lease)
}

/// [`connect_origins`], preparing the lease for in-band AUTH only if `prepare`, as a
/// gateway's is not. Setting the returned handle to `false` pauses the server's driver.
async fn connect_with(
	lease: super::super::Lease,
	client: moq_net::Client,
	received: moq_net::origin::Producer,
	prepare: bool,
) -> (
	moq_net::Session,
	moq_net::Session,
	super::super::Lease,
	kio::Producer<bool>,
) {
	let (transport, server) = transports().await;
	let driving = kio::Producer::new(true);
	let now = moq_net::clock::Instant::now();
	let client = async {
		let (session, driver) = client
			.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
			.connect(now, transport)
			.await
			.unwrap();
		tokio::spawn(crate::task::boxed(moq_net::clock::run(driver)));
		session
	};
	let server = async {
		let mut request = moq_net::Server::new()
			.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
			.with_subscriber(received)
			.with_stats(lease.stats.clone())
			.handshake(now, server)
			.await
			.unwrap();
		let lease = match prepare {
			true => lease
				.preparing(request.auth(), request.requests(), request.role())
				.unwrap(),
			false => lease,
		};
		let (session, driver) = request.ok().await.unwrap();
		let gate = driving.consume();
		tokio::spawn(crate::task::boxed(async move {
			let mut driver = std::pin::pin!(moq_net::clock::run(driver));
			kio::wait(|waiter| {
				// A dropped handle leaves the driver running.
				std::task::ready!(gate.poll(waiter, |running| match **running {
					true => std::task::Poll::Ready(()),
					false => std::task::Poll::Pending,
				}))
				.unwrap_or(());
				waiter.poll_future(driver.as_mut())
			})
			.await
		}));
		(session, lease)
	};
	let (client, (session, lease)) = tokio::join!(client, server);
	(client, session, lease, driving)
}

async fn sessions(lease: super::super::Lease) -> (moq_net::Session, tokio::task::JoinHandle<lease::Reason>) {
	let (client, session, mut lease) = connect(lease).await;
	let server = tokio::spawn(crate::task::boxed(async move {
		let verdict = match lease.outcome().await {
			Ended::Close(verdict) => verdict,
			Ended::Drain => lease::Reason::Reconnect.into(),
		};
		session.abort(verdict.error());
		let reason = verdict.reason.clone();
		lease.conclude(verdict, Default::default());
		reason
	}));
	(client, server)
}

/// What the connection dialed, with an expired credential an attachment must not touch.
const DIALED: &str = "a=1&jwt=expired";

/// The credential an attachment carries, asserting the dialed query rode through untouched.
fn presented(admission: &super::super::Admission) -> &[u8] {
	assert_eq!(admission.request.query.as_deref(), Some(DIALED));
	let token = admission.request.token.as_ref().expect("an attachment carries a token");
	assert_eq!(token.kind, moq_auth::Token::OUT_OF_BAND);
	&token.value
}

async fn admission(initial: Grant) -> (super::super::Lease, super::super::Admissions) {
	admission_with(initial, super::super::VERIFICATIONS).await
}

/// A session admitted on `initial` whose in-band tokens verify `verifications` at a time.
async fn admission_with(initial: Grant, verifications: usize) -> (super::super::Lease, super::super::Admissions) {
	let (auth, mut admissions) = super::super::Auth::embedded("test");
	let auth = auth.with_verifications(verifications);
	let mut request = auth.request(moq_auth::Transport::Quic, "/room");
	request.query = Some(DIALED.into());
	let (lease, ()) = tokio::join!(auth.admit(request), async {
		let admission = admissions.next().await.unwrap();
		assert!(!admission.attached(), "a new session arrived as an attachment");
		admission.grant(lease::Consumer::fixed(initial));
	});
	(lease.unwrap(), admissions)
}

/// A token at its limit is undecided, so the client presents it again after a backoff and is
/// admitted once a session frees its place. Any other refusal ends the token.
#[tokio::test(start_paused = true)]
async fn an_in_band_token_at_its_limit_is_presented_again() {
	use moq_auth::refusal::Reason;
	let (lease, mut admissions) = admission(grant("a", 3000)).await;
	let (client, _supervising) = sessions(lease).await;
	let mut refuse = async |reason| {
		let admission = admissions.next().await.unwrap();
		assert_eq!(presented(&admission), b"token");
		let mut refusal = moq_auth::Refusal::default();
		refusal.reason = reason;
		admission.refuse(super::super::Error::Refused(refusal));
	};

	let refused = client.auth().add("token").unwrap();
	refuse(Reason::Refused).await;
	assert!(matches!(
		refused.answered().await,
		Err(moq_net::Error::Session(SessionError::Unauthorized))
	));

	let limited = client.auth().add("token").unwrap();
	refuse(Reason::Limit).await;
	let start = kio::clock::now();
	let again = admissions.next().await.unwrap();
	assert_eq!(presented(&again), b"token");
	assert!(kio::clock::now() > start, "presented again without a backoff");
	again.grant(lease::Consumer::fixed(grant("b", 3000)));
	limited.answered().await.unwrap();
	client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
}

/// A re-check this session cannot apply ends it rather than dropping what it asked for: a label
/// stats cannot carry, or a cap without a pacer.
#[tokio::test(start_paused = true)]
async fn a_recheck_the_session_cannot_apply_ends_it() {
	let mut label = grant("a", 3000);
	label.label = Some("project/*".into());
	for (recheck, reason) in [
		(label, "invalid stats label"),
		(capped("a", Some(8_000), None), caps::UNENFORCED),
	] {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let (lease, _admissions) = paced(consumer, None).await;
		let (_client, supervising) = sessions(lease).await;
		producer.update(recheck);
		let ended = supervising.await.unwrap().to_string();
		assert!(ended.contains(reason), "{ended}");
	}
}

/// A session finds the stats of whatever any of its credentials reads, for as long as one does:
/// a re-check, an attachment, and its withdrawal each move them.
#[tokio::test(start_paused = true)]
async fn stats_levels_follow_what_the_credentials_read() {
	let reads = |prefixes: &[&str]| {
		let mut grant = grant("a", 3000);
		let prefixes = prefixes
			.iter()
			.map(|prefix| prefix.parse::<moq_auth::Prefix>().unwrap());
		grant.subscribe = prefixes.collect::<moq_auth::Prefixes>().into();
		grant
	};
	for in_band in [false, true] {
		let (registry, stats) = recorded();
		let levels = async || {
			for _ in 0..64 {
				tokio::task::yield_now().await;
			}
			let mut report = moq_net::stats::Report::default();
			registry.report(&mut report, kio::clock::now());
			report.levels.sort();
			report.levels.iter().map(ToString::to_string).collect::<Vec<_>>()
		};
		let (producer, consumer) = lease::Producer::new(reads(&["one", "two"]));
		let (lease, mut admissions) = paced(consumer, None).await;
		let lease = lease.with_stats(stats);
		let (client, session, lease, _driving) = connect_with(
			lease,
			moq_net::Client::new().with_publisher(moq_tokio::origin::spawn().consume()),
			moq_tokio::origin::spawn(),
			in_band,
		)
		.await;
		let mut lease = lease.authorizing(session.auth().into());
		let supervising = tokio::spawn(async move {
			lease.ended().await;
			drop(lease);
		});
		assert_eq!(levels().await, ["room/one", "room/two"]);
		producer.update(reads(&["two", "three/four"]));
		assert_eq!(levels().await, ["room/three/four", "room/two"]);

		if in_band {
			let attached = lease::Consumer::fixed(reads(&["two", "five"]));
			let attached = attach(&client, &mut admissions, "extra", attached).await.unwrap();
			assert_eq!(levels().await, ["room/five", "room/three/four", "room/two"]);
			drop(attached);
			assert_eq!(levels().await, ["room/three/four", "room/two"]);
		}
		drop(producer);
		supervising.abort();
		assert!(supervising.await.unwrap_err().is_cancelled());
		drop((client, session));
		assert_eq!(levels().await, [""; 0], "in_band={in_band}");
	}
}

#[tokio::test(start_paused = true)]
async fn a_connection_retag_over_the_limit_ends_even_a_session_with_other_credentials() {
	let (registry, stats) = recorded();
	let (producer, consumer) = lease::Producer::new(grant("a", 3000));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, supervising) = sessions(lease.with_stats(stats)).await;
	let _held = attach(
		&client,
		&mut admissions,
		"extra",
		lease::Consumer::fixed(grant("b", 3000)),
	)
	.await
	.unwrap();
	let mut changed = grant("a", 3000);
	changed.tier = Some("new".into());
	producer.update(changed);
	assert_eq!(supervising.await.unwrap(), super::super::TIER_LIMIT.into());
	let rows = registry.snapshot().sessions();
	assert_eq!(rows.len(), 1);
	assert_eq!(rows[0].0, moq_net::stats::Tier::default());
}

/// Setup checks the grant it reads, which can postdate admission's checks, and holds it to the
/// root, mounts, and link admission bound the session to.
#[tokio::test(start_paused = true)]
async fn a_grant_changed_before_protocol_setup_is_refused() {
	let clock = manual();
	type Change = fn(&mut moq_auth::Grant);
	let changes: [Change; 6] = [
		|grant| grant.label = Some("project/*".into()),
		|grant| grant.tier = Some("new".into()),
		|grant| grant.root = Some("elsewhere".into()),
		|grant| {
			grant.mounts.insert("m".into(), "other".into());
		},
		|grant| grant.link = Some(moq_auth::Link::Peer),
		|grant| {
			grant.metadata.insert(String::new(), "alice".into());
		},
	];
	for change in changes {
		refused_before_setup(change, SessionError::Unauthorized).await;
	}
	// Expire the grant before the client's independent SETUP deadline.
	refused_before_setup(
		|_| {
			clock.advance(Duration::from_secs(2));
		},
		SessionError::Expired,
	)
	.await;
}

/// Admit a session, apply `change` to its grant before protocol setup, and check
/// that setup refuses it as a failure.
async fn refused_before_setup(change: impl FnOnce(&mut moq_auth::Grant), expected: SessionError) {
	let initial = grant("a", 1);
	let (producer, consumer) = lease::Producer::new(initial.clone());
	let (registry, stats) = recorded();
	let lease = super::super::Lease::new("/room", consumer)
		.unwrap()
		.with_stats(stats.clone());
	let (client_transport, server) = transports().await;
	let now = moq_net::clock::Instant::now();
	let origin = moq_tokio::origin::spawn();
	let client = moq_net::Client::new()
		.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
		.with_publisher(origin.consume());
	let connecting = async {
		let (session, driver) = client.connect(now, client_transport).await.unwrap();
		(session, tokio::spawn(crate::task::boxed(moq_net::clock::run(driver))))
	};
	let refusing = async {
		let mut request = moq_net::Server::new()
			.with_versions("moq-lite-07".parse::<moq_net::Version>().unwrap().into())
			.with_subscriber(origin)
			.with_stats(stats.clone())
			.handshake(now, server)
			.await
			.unwrap();
		let mut changed = initial;
		change(&mut changed);
		producer.update(changed);
		let error = lease
			.preparing(request.auth(), request.requests(), request.role())
			.err()
			.expect("setup must refuse the grant");
		assert_eq!(SessionError::from(&error), expected);
		request.close(error);
	};
	let ((session, driver), ()) = tokio::join!(connecting, refusing);
	let error = driver.await.unwrap();
	assert_eq!(error.session(), Some(&expected), "{error:?}");
	drop(session);
	drop(stats);
	let presence = registry.snapshot().sessions()[0].1;
	assert_eq!(presence.sessions_ended, 1);
	let failure = match expected {
		SessionError::Expired => moq_net::stats::Failure::Expired,
		SessionError::Unauthorized => moq_net::stats::Failure::Unauthorized,
		_ => moq_net::stats::Failure::Application,
	};
	assert_eq!(
		presence.sessions_failed.count(failure),
		1,
		"an admitted session refused before SETUP is a failure"
	);
}

/// A token refused, or granted what this session cannot hold, is refused for good and costs the
/// session nothing: a label stats cannot carry, a cap without a pacer, another root, or only what
/// the client's SETUP role rules out.
#[tokio::test(start_paused = true)]
async fn a_refused_attachment_leaves_the_session_grant() {
	let (lease, mut admissions) = admission(grant("a", 3000)).await;
	let (client, supervising) = sessions(lease).await;
	let auth = client.auth();
	let (refused, ()) = tokio::join!(added(&auth, "refused"), async {
		let refusal = super::super::Error::Refused(Default::default());
		admissions.next().await.unwrap().refuse(refusal);
	});
	let mut results = vec![refused];
	let [mut label, mut root, mut role] = std::array::from_fn(|_| grant("b", 3000));
	label.label = Some("project/*".into());
	root.root = Some("other".into());
	role.subscribe = role.publish.access();
	role.publish = Default::default();
	for unusable in [label, capped("a", None, Some(8_000)), root, role] {
		results.push(attach(&client, &mut admissions, "unusable", lease::Consumer::fixed(unusable)).await);
	}
	for (at, result) in results.into_iter().enumerate() {
		let result = result.map(drop);
		assert!(
			matches!(result, Err(moq_net::Error::Session(SessionError::Unauthorized))),
			"{at}: {result:?}"
		);
	}
	assert!(!supervising.is_finished(), "a refused attachment ended the session");
	let valid = lease::Consumer::fixed(grant("a", 3000));
	attach(&client, &mut admissions, "valid", valid).await.unwrap();
}

fn capped(prefix: &str, publish: Option<u64>, subscribe: Option<u64>) -> Grant {
	let mut grant = grant(prefix, 3000);
	grant.publish.rate = publish.map(|bps| moq_auth::Rate::from_bps(bps).unwrap());
	grant.subscribe.rate = subscribe.map(|bps| moq_auth::Rate::from_bps(bps).unwrap());
	grant
}

fn rate(bps: u64) -> Option<moq_auth::Rate> {
	Some(moq_auth::Rate::from_bps(bps).unwrap())
}

/// A pacer that records every set of caps it applies.
fn recorder() -> (Pacer, std::sync::Arc<std::sync::Mutex<Vec<Caps>>>) {
	let applied = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let record = applied.clone();
	(Pacer::new(move |caps| record.lock().unwrap().push(caps)), applied)
}

/// A session admitted on `initial`, held to its caps by `pacer`.
pub(super) async fn paced(
	initial: lease::Consumer,
	pacer: Option<Pacer>,
) -> (super::super::Lease, super::super::Admissions) {
	let (auth, mut admissions) = super::super::Auth::embedded("test");
	let request = auth.request(moq_auth::Transport::Quic, "/room");
	let (lease, ()) = tokio::join!(auth.admit_paced(request, pacer), async {
		admissions.next().await.unwrap().grant(initial);
	});
	(lease.unwrap(), admissions)
}

/// A gateway lease whose grant changed its caps after the lease applied them, while
/// the session's SETUP was pending, holds the transport to the new caps from the start.
#[tokio::test(start_paused = true)]
async fn a_gateway_cap_changed_before_setup_reaches_its_transport() {
	use moq_net::bandwidth::{Cap, Limit, Rate};
	let mut publish = Limit::default();
	let limits = super::super::Limits {
		publish: Some(publish.clone()),
		..Default::default()
	};
	let (producer, consumer) = lease::Producer::new(capped("a", Some(8_000), None));
	let lease = super::super::Lease::gateway("/room", consumer, limits).unwrap();
	assert_eq!(publish.get(), Some(Cap::new(Rate::from_bps(8_000))));

	producer.update(capped("a", Some(4_000), None));
	let (_client, _session, lease) = connect(lease).await;
	assert_eq!(publish.get(), Some(Cap::new(Rate::from_bps(4_000))));
	assert_eq!(lease.caps(), Caps::of(&capped("a", Some(4_000), None)));
}

/// In-band tokens join the caps: the highest holds, an uncapped grant lifts it, and a
/// re-check that caps that grant restores the highest. Each change reaches the
/// live connection.
#[tokio::test(start_paused = true)]
async fn the_union_of_credentials_paces_the_connection() {
	let (pacer, applied) = recorder();
	let initial = lease::Consumer::fixed(capped("a", Some(1_000), None));
	let (lease, mut admissions) = paced(initial, Some(pacer)).await;
	assert_eq!(
		lease.caps(),
		Caps {
			publish: rate(1_000),
			subscribe: None
		}
	);
	let (client, _supervising) = sessions(lease).await;
	let auth = client.auth();

	let (higher, ()) = tokio::join!(added(&auth, "higher"), async {
		let higher = capped("a", Some(4_000), None);
		admissions.next().await.unwrap().grant(lease::Consumer::fixed(higher));
	});
	// Held, since dropping a token withdraws its credential.
	let _higher = higher.unwrap();
	let (producer, uncapped) = lease::Producer::new(capped("a", None, None));
	let lifted = attach(&client, &mut admissions, "uncapped", uncapped).await;
	let _lifted = lifted.unwrap();
	// The auth server caps the grant it had left uncapped.
	producer.update(capped("a", Some(2_000), None));
	while applied.lock().unwrap().len() < 3 {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}
	let highest = Caps {
		publish: rate(4_000),
		subscribe: None,
	};
	assert_eq!(*applied.lock().unwrap(), [highest, Caps::default(), highest]);
}

/// How a lease ends decides how its session's stats count the end: an expired grant as
/// `expired`, a shutdown as clean, and a refusal as `unauthorized`.
#[tokio::test(start_paused = true)]
async fn a_lease_end_counts_by_its_reason() {
	use moq_net::stats::Failure;
	for (reason, failed) in [
		(lease::Reason::Expired, Some(Failure::Expired)),
		(lease::Reason::Shutdown, None),
		(lease::Reason::Refused, Some(Failure::Unauthorized)),
	] {
		let (producer, consumer) = lease::Producer::new(grant("a", 3000));
		let (registry, stats) = recorded();
		let lease = super::super::Lease::new("/room", consumer).unwrap().with_stats(stats);
		let (client, supervising) = sessions(lease).await;
		producer.revoke(reason.clone());
		supervising.await.unwrap();
		client.closed().await;
		drop(client);
		// The server's driver releases the stats once its transport has closed.
		kio::clock::sleep(Duration::from_secs(1)).await;
		let presence = registry.snapshot().sessions()[0].1;
		assert_eq!(presence.sessions_ended, 1, "{reason}");
		for kind in Failure::ALL {
			let expected = u64::from(failed == Some(*kind));
			assert_eq!(presence.sessions_failed.count(*kind), expected, "{reason}: {kind:?}");
		}
	}
}

#[tokio::test(start_paused = true)]
async fn an_outage_refuses_transiently_and_never_extends_the_expiry() {
	let clock = manual();
	let (lease, mut admissions) = admission(grant("a", 30)).await;
	let (client, mut supervising) = sessions(lease).await;
	let mut adding = present(&client, "replacement");
	for attempt in 0..3 {
		let admission = admissions.next().await.unwrap();
		assert_eq!(presented(&admission), b"replacement", "attempt {attempt}");
		admission.refuse(super::super::Error::Unavailable("auth server down".into()));
		// The refusal may pass, so the client presents the token again after a backoff
		// shorter than each step below, rather than ending it.
		assert!(
			settles_pending(&mut adding).await,
			"a transient refusal ended the token"
		);
		clock.advance(Duration::from_secs(5));
	}
	clock.advance(Duration::from_secs(15) - Duration::from_nanos(1));
	assert!(
		settles_pending(&mut supervising).await,
		"the session ended before its only accepted grant expired"
	);
	clock.advance(Duration::from_nanos(1));
	assert_eq!(supervising.await.unwrap(), lease::Reason::Expired);
	// Not asserted as `Expired`: moq-net's own AUTH deadline lapses at this same
	// instant, and the client's transport can break before the close code lands.
	client.closed().await;
	client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	adding.abort();
}

/// Present `token` in the background, as a peer whose credit allows it.
fn present(client: &moq_net::Session, token: &'static str) -> tokio::task::JoinHandle<Result<(), moq_net::Error>> {
	let auth = client.auth();
	tokio::spawn(crate::task::boxed(async move { added(&auth, token).await.map(drop) }))
}

/// A token past the verification limit waits for a slot rather than being refused,
/// and reaches the decider once one frees.
#[tokio::test(start_paused = true)]
async fn a_token_over_the_limit_waits_for_a_slot() {
	let (lease, mut admissions) = admission_with(grant("a", 3000), 2).await;
	let (client, _supervising) = sessions(lease).await;
	let first = present(&client, "first");
	let mut held = vec![admissions.next().await.unwrap()];
	let _second = present(&client, "second");
	held.push(admissions.next().await.unwrap());

	let third = present(&client, "third");
	assert!(
		kio::clock::timeout(Duration::from_secs(5), admissions.next())
			.await
			.is_err(),
		"a token past the limit reached the decider"
	);
	assert!(
		!third.is_finished(),
		"a token past the limit was answered without a slot"
	);

	held.remove(0).grant(lease::Consumer::fixed(grant("a", 3000)));
	first.await.unwrap().unwrap();
	let admission = admissions.next().await.unwrap();
	assert_eq!(presented(&admission), b"third");
	admission.grant(lease::Consumer::fixed(grant("a", 3000)));
	third.await.unwrap().unwrap();
}

/// A waiting token whose admission times out is refused without reaching the
/// decider, while the check it waited behind keeps its slot past the timeout. The
/// refusal may pass, so the client keeps presenting both tokens.
#[tokio::test(start_paused = true)]
async fn a_waiting_token_times_out_without_reaching_the_decider() {
	let (lease, mut admissions) = admission_with(grant("a", 3000), 1).await;
	let (client, _supervising) = sessions(lease).await;
	let slow = present(&client, "slow");
	let held = admissions.next().await.unwrap();
	let waiting = present(&client, "waiting");
	// Past the ten-second admission timeout, and the retries that follow it.
	kio::clock::sleep(Duration::from_secs(30)).await;
	assert!(
		!waiting.is_finished() && !slow.is_finished(),
		"a transient refusal ended a token"
	);
	assert!(
		admissions.next().now_or_never().is_none(),
		"a timed-out check released its slot"
	);

	// Withdrawn, the retried tokens leave the queue. The decider giving up frees the
	// slot for the next token, not the expired one.
	slow.abort();
	waiting.abort();
	let _ = slow.await;
	let _ = waiting.await;
	drop(held);
	let _next = present(&client, "next");
	let admission = admissions.next().await.unwrap();
	assert_eq!(presented(&admission), b"next");
}

#[tokio::test(start_paused = true)]
async fn renewal_outlives_the_initial_credential_and_withdrawal_ends_only_its_grant() {
	let clock = manual();
	let (lease, mut admissions) = admission(grant("a", 3)).await;
	let (client, mut supervising) = sessions(lease).await;
	let auth = client.auth();
	let (token, ()) = tokio::join!(added(&auth, "replacement"), async {
		let admission = admissions.next().await.unwrap();
		assert_eq!(presented(&admission), b"replacement");
		admission.grant(lease::Consumer::fixed(grant("a", 20)));
	});
	let token = token.unwrap();
	clock.advance(Duration::from_secs(4));
	assert!(
		settles_pending(&mut supervising).await,
		"renewed connection ended with its first credential"
	);
	assert!(token.closed().now_or_never().is_none());
	drop(token);
	assert_eq!(supervising.await.unwrap(), lease::Reason::Dropped);
}

/// A session whose owner lease expires in three seconds, recording its stats, with a
/// replacement token granted on `replacement` and its owner's grant expired, so only
/// the in-band credential holds it. Returns the owner, which hears how the lease ended.
async fn renewed(
	clock: &kio::clock::Installed,
	replacement: lease::Consumer,
) -> (
	lease::Producer,
	moq_net::stats::Registry,
	moq_net::Session,
	moq_net::Session,
	super::super::Lease,
	moq_net::auth::Credential,
) {
	let (auth, mut admissions) = super::super::Auth::embedded("test");
	let (owner, consumer) = lease::Producer::new(grant("a", 3));
	let request = auth.request(moq_auth::Transport::Quic, "/room");
	let (lease, ()) = tokio::join!(auth.admit(request), async {
		admissions.next().await.unwrap().grant(consumer);
	});
	let (registry, stats) = recorded();
	let (client, session, mut lease) = connect(lease.unwrap().with_stats(stats)).await;
	let auth = client.auth();
	let (token, ()) = tokio::join!(
		async {
			tokio::select! {
				reason = lease.ended() => panic!("the lease ended while renewing: {reason}"),
				token = added(&auth, "replacement") => token.unwrap(),
			}
		},
		async { admissions.next().await.unwrap().grant(replacement) },
	);
	clock.advance(Duration::from_secs(4));
	assert!(
		settles_pending(lease.ended()).await,
		"the replacement did not outlive the owner's grant"
	);
	(owner, registry, client, session, lease, token)
}

/// A lease that asks its session to reconnect drains it as a shutdown would while the
/// relay keeps running: the client hears a GOAWAY back to this relay and stays served
/// until the drain deadline closes it.
#[tokio::test(start_paused = true)]
async fn a_reconnect_drains_the_session_with_a_goaway() {
	let (producer, lease) = leased(grant("a", 3000));
	let (published, received) = (moq_tokio::origin::spawn(), moq_tokio::origin::spawn());
	let mut routes = received.consume().routes();
	let (client, session, lease) = connect_origins(lease, published.clone(), received).await;
	let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let supervising = supervise(session, lease, shutdown.serve());
	let _route = published.route("a/cam", Default::default()).unwrap();
	let announced = routes.next().await.expect("the broadcast is announced");
	assert_eq!(announced.kind, moq_net::origin::RouteKind::Start);

	assert_eq!(producer.revoke(lease::Reason::Reconnect), lease::Reason::Reconnect);
	goaway(&client).await;
	// The client's route ranks last here, so readers prefer the session replacing this one,
	// but it stays: the session keeps its grant while draining.
	let reranked = routes.next().await.expect("the route is reranked");
	assert_eq!(
		reranked.kind,
		moq_net::origin::RouteKind::Update,
		"the session lost its grant while draining"
	);
	assert!(
		reranked.announce.route.draining(),
		"the route does not drain: {reranked:?}"
	);
	assert!(
		settles_pending(routes.next()).await,
		"the session lost its grant while draining"
	);
	kio::clock::sleep(Duration::from_secs(3)).await;
	assert!(
		!supervising.is_finished(),
		"the session is served until the drain deadline"
	);
	supervising.await.unwrap().expect("a drained session is no failure");
	client.closed().await;
}

/// Only the connection lease asks the session to reconnect: an in-band credential
/// outliving it does not hold the drain back.
#[tokio::test(start_paused = true)]
async fn a_connection_reconnect_drains_past_an_attachment() {
	let (producer, consumer) = lease::Producer::new(grant("a", 3000));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, session, lease) = connect(lease).await;
	let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let supervising = supervise(session, lease, shutdown.serve());
	let token = attach(
		&client,
		&mut admissions,
		"attached",
		lease::Consumer::fixed(grant("a", 3000)),
	)
	.await;
	let _token = token.unwrap();

	producer.revoke(lease::Reason::Reconnect);
	let draining = client.draining();
	assert!(
		!settles_pending(kio::wait(|waiter| draining.poll(waiter))).await,
		"the attachment held back the GOAWAY"
	);
	supervising.await.unwrap().expect("a drained session is no failure");
}

/// An in-band credential revoked with a reconnect while others still cover the
/// session is withdrawn like any other: the session stays, with no GOAWAY.
#[tokio::test(start_paused = true)]
async fn an_attachment_reconnect_withdraws_only_it() {
	let (_producer, consumer) = lease::Producer::new(grant("a", 3000));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, session, lease) = connect(lease).await;
	let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let mut supervising = supervise(session, lease, shutdown.serve());
	let (attached, consumer) = lease::Producer::new(grant("a", 3000));
	let token = attach(&client, &mut admissions, "attached", consumer).await;
	let _token = token.unwrap();

	attached.revoke(lease::Reason::Reconnect);
	assert!(
		settles_pending(&mut supervising).await,
		"the attachment's reconnect ended the session"
	);
	assert!(
		!matches!(
			client.draining().poll(&kio::Waiter::noop()),
			std::task::Poll::Ready(Ok(_))
		),
		"a GOAWAY was sent"
	);
}

/// Keep both ends open despite GOAWAY. An accepted peer, like a client, must
/// hold the dialed link open until the deadline.
#[tokio::test(start_paused = true)]
async fn forced_drain_distinguishes_clients_and_links() {
	let clock = manual();
	let window = Duration::from_secs(5);
	for (accepted, dialed, expected) in [
		(None, false, (1, 0)),
		(None, true, (2, 1)),
		(Some(moq_auth::Link::Peer), true, (2, 2)),
	] {
		let mut grant = grant("a", 3000);
		grant.link = accepted;
		let (_producer, lease) = leased(grant);
		let (client, session, lease) = connect(lease).await;
		let (trigger, shutdown) = crate::shutdown::Observer::new(window);
		let serving = shutdown.serve();
		let link = dialed.then(|| shutdown.serve_link());
		let supervising = supervise(session, lease, serving);
		let draining = client.draining();
		trigger.start();
		kio::wait(|waiter| draining.poll(waiter)).await.expect("GOAWAY");
		let mut drain = tokio::spawn(async move {
			if let Some(link) = link {
				link.drain_dialed(Some(&client.clone().into()), None).await;
			} else {
				client.closed().await;
			}
		});
		assert!(settles_pending(&mut drain).await);
		clock.advance(window);
		drain.await.unwrap();
		supervising.await.unwrap().unwrap();
		let summary = shutdown.drained().await;
		assert_eq!((summary.forced, summary.forced_links), expected);
	}
}

/// A reconnect drain is no shutdown's on its own, but a shutdown starting during it
/// waits on the session and counts it among those its deadline force-closed.
#[tokio::test(start_paused = true)]
async fn a_shutdown_counts_the_reconnect_drain_it_finds() {
	let (producer, lease) = leased(grant("a", 3000));
	let (client, session, lease) = connect(lease).await;
	let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let mut supervising = supervise(session, lease, shutdown.serve());
	producer.revoke(lease::Reason::Reconnect);
	goaway(&client).await;
	assert_eq!(shutdown.draining_count(), 0, "a reconnect alone is no shutdown's drain");

	trigger.start();
	assert!(settles_pending(&mut supervising).await, "the drain ended early");
	assert_eq!(shutdown.draining_count(), 1, "the shutdown does not wait on the drain");
	supervising.await.unwrap().expect("a drained session is no failure");
	assert_eq!(shutdown.drained().await.forced, 1);
}

/// A zero final timeout leaves a peer's reconnect grace intact until shutdown.
#[tokio::test(start_paused = true)]
async fn final_shutdown_caps_a_peer_reconnect() {
	let (producer, lease) = leased(grant("a", 3000));
	let (client, session, lease) = connect(lease).await;
	let (_, external) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let (finish, peers) = crate::shutdown::Observer::new(Duration::ZERO);
	let serving = peers.with_external(&external).serve();
	let supervising = supervise(session, lease, serving);
	producer.revoke(lease::Reason::Reconnect);
	goaway(&client).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!supervising.is_finished());
	finish.start();
	kio::clock::timeout(Duration::from_secs(1), supervising)
		.await
		.expect("final drain waited for reconnect grace")
		.unwrap()
		.unwrap();
}

/// The session's last credential revoked with a reconnect drains the session, as the
/// connection lease does, rather than closing it with no GOAWAY. A connection lease
/// revoked after its grant expired has already left the session and drains nothing.
#[tokio::test(start_paused = true)]
async fn a_last_attachment_reconnect_drains_the_session() {
	let clock = manual();
	let (replacement, consumer) = lease::Producer::new(grant("a", 3000));
	let (owner, _registry, client, session, lease, _token) = renewed(&clock, consumer).await;
	let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let mut supervising = supervise(session, lease, shutdown.serve());
	assert_eq!(owner.revoke(lease::Reason::Reconnect), lease::Reason::Reconnect);
	let draining = client.draining();
	assert!(
		settles_pending(kio::wait(|waiter| draining.poll(waiter))).await,
		"the expired connection lease drained the session"
	);

	replacement.revoke(lease::Reason::Reconnect);
	let goaway = kio::wait(|waiter| draining.poll(waiter))
		.await
		.expect("a GOAWAY before the close");
	assert_eq!(goaway.uri(), "", "the GOAWAY points back at this relay");
	assert!(
		settles_pending(&mut supervising).await,
		"the session is served until the drain deadline"
	);
	clock.advance(Duration::from_secs(5));
	supervising.await.unwrap().expect("a drained session is no failure");
	client.closed().await;
}

/// A shutdown drain keeps enforcing the lease: a revocation mid-drain closes the
/// session at once instead of serving it until the deadline, and is no forced close.
#[tokio::test(start_paused = true)]
async fn a_revocation_closes_a_shutdown_draining_session() {
	let (producer, consumer) = lease::Producer::new(grant("a", 3000));
	let (lease, _admissions) = paced(consumer, None).await;
	let (client, session, lease) = connect(lease).await;
	let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let supervising = supervise(session, lease, shutdown.serve());
	trigger.start();
	goaway(&client).await;

	producer.revoke(lease::Reason::Refused);
	kio::clock::timeout(Duration::from_secs(1), supervising)
		.await
		.expect("the revoked session was served until the drain deadline")
		.unwrap()
		.expect("a revoked session is no failure");
	assert_eq!(shutdown.drained().await.forced, 0, "a revocation is no forced close");
}

/// A gateway lease, with no in-band credentials, still expires its session during a
/// shutdown drain, and drains past its grant once it asks for a reconnect.
#[tokio::test(start_paused = true)]
async fn a_gateway_lease_is_enforced_while_draining() {
	let clock = manual();
	let lease = super::super::Lease::new("/room", lease::Consumer::fixed(grant("a", 3))).unwrap();
	let publisher = || moq_net::Client::new().with_publisher(moq_tokio::origin::spawn().consume());
	let (client, session, lease, _driving) = connect_with(lease, publisher(), moq_tokio::origin::spawn(), false).await;
	let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
	let mut supervising = supervise(session, lease, shutdown.serve());
	trigger.start();
	goaway(&client).await;
	assert!(settles_pending(&mut supervising).await, "the drain ended early");
	clock.advance(Duration::from_secs(4));
	supervising.await.unwrap().expect("an expired session is no failure");
	assert_eq!(shutdown.drained().await.forced, 0, "an expiry is no forced close");

	let (producer, lease) = leased(grant("a", 3));
	let (client, session, lease, _driving) = connect_with(lease, publisher(), moq_tokio::origin::spawn(), false).await;
	let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
	let mut supervising = supervise(session, lease, shutdown.serve());
	producer.revoke(lease::Reason::Reconnect);
	goaway(&client).await;
	clock.advance(Duration::from_secs(4));
	assert!(
		settles_pending(&mut supervising).await,
		"the reconnecting grant's expiry cut the drain short"
	);
	clock.advance(Duration::from_secs(10));
	supervising.await.unwrap().expect("a drained session is no failure");
}

/// A reconnect drain keeps the reconnecting credential's grant while still enforcing
/// every other one: an attachment expiring mid-drain is withdrawn at once, and a token
/// whose verdict arrives mid-drain is attached. (A client stops presenting tokens once
/// it hears the GOAWAY, so the token is presented before it.)
#[tokio::test(start_paused = true)]
async fn a_reconnect_drain_still_expires_and_attaches_in_band() {
	let clock = manual();
	let (owner, consumer) = lease::Producer::new(grant("a", 3000));
	let (lease, mut admissions) = paced(consumer, None).await;
	let (client, session, lease) = connect(lease).await;
	let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
	let mut supervising = supervise(session, lease, shutdown.serve());
	let auth = client.auth();
	let expiring = attach(
		&client,
		&mut admissions,
		"expiring",
		lease::Consumer::fixed(grant("a", 3)),
	)
	.await;
	let expiring = expiring.unwrap();
	let late = auth.add("late").unwrap();
	let admission = admissions.next().await.unwrap();
	assert_eq!(admission.request.token.as_ref().unwrap().value, b"late"[..]);

	owner.revoke(lease::Reason::Reconnect);
	goaway(&client).await;
	admission.grant(lease::Consumer::fixed(grant("a", 3000)));
	late.answered()
		.await
		.expect("a verdict given mid-drain was not attached");

	clock.advance(Duration::from_secs(4));
	assert!(
		!settles_pending(expiring.closed()).await,
		"an attachment outlived its expiry during the drain"
	);
	assert!(
		settles_pending(&mut supervising).await,
		"the drain ended before its deadline"
	);
	assert!(
		late.closed().now_or_never().is_none(),
		"the drain withdrew a live attachment"
	);
	clock.advance(Duration::from_secs(10));
	supervising.await.unwrap().expect("a drained session is no failure");
}

/// A connection lease that asks for a reconnect before the client's setup AUTH was
/// read still answers it with the grant the drain keeps, rather than refusing it.
#[tokio::test(start_paused = true)]
async fn a_reconnect_before_the_setup_auth_still_grants_it() {
	let (owner, consumer) = lease::Producer::new(grant("a", 3000));
	let (lease, _admissions) = paced(consumer, None).await;
	let (client, session, lease) = connect(lease).await;
	owner.revoke(lease::Reason::Reconnect);
	let (_trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let _supervising = supervise(session, lease, shutdown.serve());
	let mut granted = client.auth().grant();
	let grant = kio::wait(|waiter| granted.poll_changed(waiter))
		.await
		.expect("the setup AUTH was never answered")
		.expect("the setup AUTH was refused");
	assert!(!grant.publish.is_empty(), "the setup AUTH was refused");
}

/// A shutdown starting while a reconnect drain's deadline close is still in flight
/// waits on that session and counts it forced.
#[tokio::test(start_paused = true)]
async fn a_shutdown_counts_a_reconnect_drain_still_closing() {
	let clock = manual();
	let (producer, lease) = leased(grant("a", 3000));
	let publisher = || moq_net::Client::new().with_publisher(moq_tokio::origin::spawn().consume());
	let (client, session, lease, driving) = connect_with(lease, publisher(), moq_tokio::origin::spawn(), true).await;
	let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(5));
	let mut supervising = supervise(session, lease, shutdown.serve());
	producer.revoke(lease::Reason::Reconnect);
	goaway(&client).await;

	// The server driver stalls, so the deadline's close stays in flight.
	*driving.write().unwrap_or_else(|_| panic!("driver gate closed")) = false;
	clock.advance(Duration::from_secs(5));
	assert!(settles_pending(&mut supervising).await, "the close did not stall");
	trigger.start();
	assert!(settles_pending(&mut supervising).await, "the close did not stall");
	assert_eq!(
		shutdown.draining_count(),
		1,
		"the shutdown does not wait on the closing drain"
	);

	*driving.write().unwrap_or_else(|_| panic!("driver gate closed")) = true;
	supervising.await.unwrap().expect("a drained session is no failure");
	assert_eq!(shutdown.drained().await.forced, 1);
}

/// A peer that closes a session held only by in-band credentials closes it cleanly:
/// the close withdraws those credentials, which is its effect, not a verdict.
#[tokio::test(start_paused = true)]
async fn a_clean_close_is_not_a_revocation() {
	let clock = manual();
	// The close and the withdrawals it causes wake the supervisor together, and an
	// unbiased select picks between them at random, so repeat until the order is hit.
	for _ in 0..16 {
		let (owner, registry, client, session, lease, _token) =
			renewed(&clock, lease::Consumer::fixed(grant("a", 3000))).await;
		let supervising = supervise(session, lease, crate::shutdown::Observer::disabled().serve());
		tokio::task::yield_now().await;
		client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		assert!(
			supervising.await.unwrap().is_err(),
			"the supervisor ended the session as a revocation"
		);
		assert_eq!(owner.closed().await.0, lease::Reason::from("closed"));
		drop(client);
		// The server's driver releases the stats once its transport has closed.
		#[expect(
			clippy::disallowed_methods,
			reason = "paused tokio settles the driver, beside the installed manual clock"
		)]
		tokio::time::sleep(Duration::from_secs(1)).await;
		let presence = registry.snapshot().sessions()[0].1;
		assert_eq!(presence.sessions_ended, 1);
		assert_eq!(presence.sessions_failed, Default::default());
	}
}

/// A peer that withdraws its last credential without closing is closed by the relay.
#[tokio::test(start_paused = true)]
async fn a_withdrawn_last_credential_closes_the_session_as_dropped() {
	let clock = manual();
	let (owner, _registry, client, session, lease, token) =
		renewed(&clock, lease::Consumer::fixed(grant("a", 3000))).await;
	drop(token);
	crate::connection::supervise(session, lease, crate::shutdown::Observer::disabled().serve(), None)
		.await
		.expect("the relay closed the session");
	assert_eq!(owner.closed().await.0, lease::Reason::Dropped);
	let closed = client.closed().await;
	assert!(
		matches!(closed, moq_net::Error::Session(SessionError::Unauthorized)),
		"{closed:?}"
	);
}

/// A verdict the decider gave before the transport closed outranks the close that
/// withdrew its credential.
#[tokio::test(start_paused = true)]
async fn a_revocation_pending_at_the_close_is_still_reported() {
	let clock = manual();
	let (replacement, consumer) = lease::Producer::new(grant("a", 3000));
	let (owner, _registry, client, session, lease, _token) = renewed(&clock, consumer).await;
	replacement.revoke(lease::Reason::Refused);
	client.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	session.closed().await;
	let supervised =
		crate::connection::supervise(session, lease, crate::shutdown::Observer::disabled().serve(), None).await;
	assert!(supervised.is_err());
	assert_eq!(owner.closed().await.0, lease::Reason::Refused);
}

#[tokio::test(start_paused = true)]
async fn attached_grants_update_union_and_withdraw_without_widening_setup_role() {
	let (lease, mut admissions) = admission(grant("a", 30)).await;
	let (client, supervising) = sessions(lease).await;
	let auth = client.auth();
	let mut wider = grant("b", 30);
	wider.subscribe.path = ["".parse().unwrap()].into_iter().collect();
	let (producer, consumer) = lease::Producer::new(wider);
	let token = attach(&client, &mut admissions, "replacement", consumer).await;
	let token = token.unwrap();
	assert!(
		token.grant().peek().unwrap().subscribe.is_empty(),
		"publisher SETUP role widened"
	);
	let mut union = auth.grant();
	let current = union.peek().unwrap();
	assert!(current.publish.matches("a/cam"));
	assert!(current.publish.matches("b/cam"));
	producer.update(grant("c", 30));
	let updated = union.changed().await.unwrap().unwrap();
	assert!(updated.publish.matches("c/cam"));
	assert!(!updated.publish.matches("b/cam"));
	drop(token);
	let narrowed = union.changed().await.unwrap().unwrap();
	assert!(narrowed.publish.matches("a/cam"));
	assert!(!narrowed.publish.matches("c/cam"));
	assert!(!supervising.is_finished());
}

#[tokio::test(start_paused = true)]
async fn an_empty_token_is_refused_once_the_connection_credential_changes_root() {
	let (auth, mut admissions) = super::super::Auth::embedded("test");
	let request = auth.request(moq_auth::Transport::Quic, "/room");
	let (owner, consumer) = lease::Producer::new(grant("a", 3000));
	let (lease, ()) = tokio::join!(auth.admit(request), async {
		admissions.next().await.unwrap().grant(consumer);
	});
	let (client, supervising) = sessions(lease.unwrap()).await;
	let auth = client.auth();
	let token = attach(
		&client,
		&mut admissions,
		"replacement",
		lease::Consumer::fixed(grant("a", 3000)),
	)
	.await;
	let _token = token.unwrap();
	let mut moved = grant("a", 3000);
	moved.root = Some("other".into());
	owner.update(moved);
	tokio::task::yield_now().await;
	let result = added(&auth, "").await;
	assert!(
		matches!(result, Err(moq_net::Error::Session(SessionError::Unauthorized))),
		"an empty token reissued a credential the relay removed: {:?}",
		result.map(|token| token.grant().peek())
	);
	assert!(!supervising.is_finished());
}

/// A token the peer withdraws while it waits for a slot never reaches the decider,
/// while a sent check keeps its slot after its token is withdrawn.
#[tokio::test(start_paused = true)]
async fn a_withdrawn_waiting_token_never_reaches_the_decider() {
	let (lease, mut admissions) = admission_with(grant("a", 3000), 1).await;
	let (client, _supervising) = sessions(lease).await;
	let sent = present(&client, "sent");
	let held = admissions.next().await.unwrap();
	sent.abort();
	let _ = sent.await;

	let withdrawn = present(&client, "withdrawn");
	kio::clock::sleep(Duration::from_secs(1)).await;
	withdrawn.abort();
	let _ = withdrawn.await;
	let next = present(&client, "next");
	assert!(
		kio::clock::timeout(Duration::from_secs(1), admissions.next())
			.await
			.is_err(),
		"withdrawing a sent check released its slot"
	);

	held.grant(lease::Consumer::fixed(grant("a", 3000)));
	let admission = admissions.next().await.unwrap();
	assert_eq!(presented(&admission), b"next");
	admission.grant(lease::Consumer::fixed(grant("a", 3000)));
	next.await.unwrap().unwrap();
}

/// A credential that is not UTF-8 reaches the decider unchanged.
#[tokio::test(start_paused = true)]
async fn a_binary_token_is_attached_unchanged() {
	let (lease, mut admissions) = admission(grant("a", 3000)).await;
	let (client, _supervising) = sessions(lease).await;
	let auth = client.auth();
	let binary: &[u8] = &[0xff, 0x00, 0xfe, b'&', b'=', 0x80];
	let (token, ()) = tokio::join!(added(&auth, binary.to_vec()), async {
		let admission = admissions.next().await.unwrap();
		assert!(admission.attached());
		assert_eq!(presented(&admission), binary);
		admission.grant(lease::Consumer::fixed(grant("a", 3000)));
	});
	token.unwrap();
}

/// A session admitted by a public rule or by its certificate takes no tokens, and none reaches the
/// decider.
#[tokio::test(start_paused = true)]
async fn sessions_without_a_token_refuse_one_as_unsupported() {
	let public = super::super::Config {
		public_publish: vec!["".parse().unwrap()],
		..Default::default()
	}
	.init("test", &moq_tokio::tls::Connect::default(), false)
	.unwrap();
	let public = public.admit(public.request(moq_auth::Transport::Quic, "/room")).await;

	let (auth, mut admissions) = super::super::Auth::embedded("test");
	let mut request = auth.request(moq_auth::Transport::Quic, "/room");
	let mut peer = moq_auth::Peer::new("edge", "ab".repeat(32));
	peer.chain = vec!["ab".repeat(32)];
	peer.issuer = "test".into();
	request.tls = Some(peer);
	let (certificate, ()) = tokio::join!(auth.admit(request), async {
		let admission = admissions.next().await.unwrap();
		admission.grant(lease::Consumer::fixed(grant("a", 30)));
	});

	for lease in [public, certificate] {
		let (client, _supervising) = sessions(lease.unwrap()).await;
		assert!(matches!(
			added(&client.auth(), "token").await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotSupported))
		));
	}
	assert!(admissions.next().now_or_never().is_none());
}
