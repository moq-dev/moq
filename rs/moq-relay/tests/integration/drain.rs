//! The shutdown drain over moq-net's in-memory transport, on kio's simulator.
//!
//! The deadline closes every established session the drain still holds, however
//! its GOAWAY is faring, and the drain returns only once each has recorded its end.
//! How long that end takes to reach an auth server is `auth_lifetime`'s to test.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::Poll,
	time::Duration,
};

use futures::FutureExt;
use moq_auth::lease;
use moq_net::transport::memory;
use moq_relay::{Accepted, Connection, auth, shutdown};

const WINDOW: Duration = Duration::from_secs(10);

/// One session admitted through an embedded decider and served by a relay
/// [`Connection`] draining with `observer`.
struct Admitted {
	client: moq_net::Session,
	/// The decider's half of the lease, which learns how the session ended.
	lease: lease::Producer,
}

/// Admit a client speaking `version`. Once the relay supervises it, a `stalled`
/// client stops reading but keeps its transport open, so nothing the relay sends
/// afterwards leaves its stream.
async fn admit(observer: &shutdown::Observer, version: moq_net::Version, stalled: bool) -> Admitted {
	let (auth, mut admissions) = auth::Auth::embedded("test-relay");
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (client_link, relay_link) = memory::pair(config);

	let observer = observer.clone();
	drop(kio::clock::sim::spawn(async move {
		let server = moq_net::Server::new().with_versions(version.into());
		let handshake = server
			.handshake(moq_net::clock::Instant::now(), relay_link)
			.await
			.expect("relay handshake");
		let request = Accepted::new(handshake, moq_auth::Transport::Quic);
		Connection::accepted(request, crate::memory::cluster(), auth)
			.with_shutdown(observer)
			.run()
			.await;
	}));

	let all = moq_auth::Prefix::all;
	let (lease, consumer) = lease::Producer::new(moq_auth::Grant::new(all(), all()));
	drop(kio::clock::sim::spawn(async move {
		admissions.next().await.expect("an admission").grant(consumer);
	}));
	let (client, driver) = moq_net::Client::new()
		.with_versions(version.into())
		.connect(moq_net::clock::Instant::now(), client_link)
		.await
		.expect("client handshake");

	// Polled only while `reading`, and never dropped: a dropped driver would close
	// the transport rather than leave it open and unread.
	let reading = Arc::new(AtomicBool::new(true));
	drop(kio::clock::sim::spawn({
		let reading = reading.clone();
		async move {
			let mut driver = std::pin::pin!(moq_net::clock::run(driver));
			std::future::poll_fn(|cx| match reading.load(Ordering::Relaxed) {
				true => driver.as_mut().poll(cx),
				false => Poll::Pending,
			})
			.await
		}
	}));

	// Simulated time advances only once every task is idle, so the relay is
	// supervising the session by the time this returns.
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert!(
		lease.closed().now_or_never().is_none(),
		"the session ended before the drain"
	);
	reading.store(!stalled, Ordering::Relaxed);
	Admitted { client, lease }
}

/// Start the drain and return its end, which [`shutdown::Observer::drained`] reports.
fn drain(trigger: &shutdown::Trigger, observer: &shutdown::Observer) -> kio::clock::sim::JoinHandle<shutdown::Drained> {
	trigger.start();
	let observer = observer.clone();
	kio::clock::sim::spawn(async move { observer.drained().await })
}

/// A peer that ignores the GOAWAY is closed at the deadline, and the drain returns
/// only after its lease recorded the shutdown.
#[kio::test]
async fn a_session_ignoring_the_goaway_is_closed_at_the_deadline() {
	for alpn in ["moq-lite-06", "moq-lite-03", "moq-transport-18"] {
		let (trigger, observer) = shutdown::Observer::new(WINDOW);
		let session = admit(&observer, alpn.parse().unwrap(), false).await;
		let started = kio::clock::now();
		let drained = drain(&trigger, &observer);

		kio::clock::timeout(WINDOW + Duration::from_secs(1), drained)
			.await
			.unwrap_or_else(|_| panic!("{alpn}: the drain outlived its deadline"))
			.unwrap();
		assert!(started.elapsed() >= WINDOW, "{alpn}: drained before the deadline");
		let (reason, _) = session
			.lease
			.closed()
			.now_or_never()
			.unwrap_or_else(|| panic!("{alpn}: the drain returned before the lease recorded its end"));
		assert_eq!(reason, lease::Reason::Shutdown, "{alpn}");
		assert!(
			matches!(
				session.client.closed().await,
				moq_net::Error::Session(moq_net::SessionError::GoawayTimeout)
			),
			"{alpn}: closed for the deadline"
		);
	}
}

/// A peer that stops reading leaves the relay's GOAWAY stuck on its stream, so the
/// driver never arms its own timer. The drain deadline still closes the session and
/// waits for its end.
#[kio::test]
async fn a_stalled_goaway_write_is_still_closed_at_the_deadline() {
	let (trigger, observer) = shutdown::Observer::new(WINDOW);
	let session = admit(&observer, "moq-lite-06".parse().unwrap(), true).await;
	let drained = drain(&trigger, &observer);

	kio::clock::timeout(WINDOW + Duration::from_secs(1), drained)
		.await
		.expect("a stalled GOAWAY held the drain past its deadline")
		.unwrap();
	let (reason, _) = session
		.lease
		.closed()
		.now_or_never()
		.expect("the drain returned before the lease recorded its end");
	assert_eq!(reason, lease::Reason::Shutdown);
}

const PAUSE: Duration = Duration::from_secs(3);

/// The GOAWAY `client` received, or `None` once it closes without one.
async fn goaway(client: &moq_net::Session) -> Option<moq_net::goaway::Goaway> {
	kio::wait(|waiter| client.draining().poll(waiter)).await.ok()
}

/// Resolve once `observer`'s sessions a pause waits on have left.
fn paused_drained(observer: &shutdown::Observer) -> kio::clock::sim::JoinHandle<()> {
	let observer = observer.clone();
	kio::clock::sim::spawn(async move { observer.paused_drained().await })
}

/// A pause sends an untimed GOAWAY and closes a peer that ignores it at the pause's own
/// deadline, without starting the relay's shutdown.
#[kio::test]
async fn a_pause_closes_a_session_ignoring_its_goaway_at_its_deadline() {
	let (trigger, observer) = shutdown::Observer::new(WINDOW);
	let session = admit(&observer, "moq-lite-06".parse().unwrap(), false).await;
	let started = kio::clock::now();
	assert!(trigger.pause(PAUSE));
	let drained = paused_drained(&observer);

	let goaway = goaway(&session.client).await.expect("a GOAWAY");
	assert_eq!(
		goaway.timeout(),
		None,
		"the pause's GOAWAY carries no timer a resume cannot cancel"
	);
	kio::clock::timeout(PAUSE + Duration::from_secs(1), drained)
		.await
		.expect("the pause drain outlived its deadline")
		.unwrap();
	assert!(started.elapsed() >= PAUSE, "drained before the pause deadline");
	let (reason, _) = session
		.lease
		.closed()
		.now_or_never()
		.expect("the pause drain resolved before the lease recorded its end");
	assert_eq!(reason, lease::Reason::Shutdown);
	assert!(matches!(
		session.client.closed().await,
		moq_net::Error::Session(moq_net::SessionError::GoawayTimeout)
	));
	assert!(
		observer.clone().started().now_or_never().is_none(),
		"a pause started the shutdown"
	);
}

/// A resume cancels the pause deadline for a session already sent its GOAWAY, and a later
/// pause or shutdown still enforces its own deadline on it without a second GOAWAY.
#[kio::test]
async fn a_resume_keeps_a_drained_session_past_the_cancelled_deadline() {
	for terminal in [false, true] {
		let (trigger, observer) = shutdown::Observer::new(WINDOW);
		let session = admit(&observer, "moq-lite-06".parse().unwrap(), false).await;
		assert!(trigger.pause(PAUSE));
		goaway(&session.client).await.expect("a GOAWAY");
		assert!(trigger.resume());

		kio::clock::sleep(PAUSE * 2).await;
		assert!(
			session.lease.closed().now_or_never().is_none(),
			"terminal={terminal}: closed at a cancelled pause deadline"
		);

		let started = kio::clock::now();
		let (closed, deadline) = match terminal {
			true => (drain(&trigger, &observer).map(|_| ()).boxed_local(), WINDOW),
			false => {
				assert!(trigger.pause(PAUSE));
				(paused_drained(&observer).map(|_| ()).boxed_local(), PAUSE)
			}
		};
		kio::clock::timeout(deadline + Duration::from_secs(1), closed)
			.await
			.unwrap_or_else(|_| panic!("terminal={terminal}: outlived the new deadline"));
		assert!(started.elapsed() >= deadline, "terminal={terminal}: closed early");
		let (reason, _) = session
			.lease
			.closed()
			.now_or_never()
			.expect("the lease recorded its end");
		assert_eq!(reason, lease::Reason::Shutdown, "terminal={terminal}");
	}
}

/// A session served through an exempt observer ignores a pause, which neither sends it a
/// GOAWAY nor waits on it, while terminal shutdown still drains it.
#[kio::test]
async fn an_exempt_session_ignores_a_pause() {
	let (trigger, observer) = shutdown::Observer::new(WINDOW);
	let exempt = observer.exempt_from_pause();
	let session = admit(&exempt, "moq-lite-06".parse().unwrap(), false).await;
	assert!(trigger.pause(PAUSE));
	kio::clock::timeout(Duration::from_millis(1), observer.paused_drained())
		.await
		.expect("a pause waited on an exempt session");
	assert!(
		exempt.admission().enter().is_some(),
		"a pause refused an exempt arrival"
	);
	assert!(
		observer.admission().enter().is_none(),
		"a pause admitted a public arrival"
	);

	kio::clock::sleep(PAUSE * 2).await;
	assert!(
		kio::wait(|waiter| session.client.draining().poll(waiter))
			.now_or_never()
			.is_none(),
		"a pause sent an exempt session a GOAWAY"
	);
	assert!(
		session.lease.closed().now_or_never().is_none(),
		"a pause closed an exempt session"
	);

	let drained = drain(&trigger, &observer);
	kio::clock::timeout(WINDOW + Duration::from_secs(1), drained)
		.await
		.expect("shutdown outlived its deadline")
		.unwrap();
	let (reason, _) = session
		.lease
		.closed()
		.now_or_never()
		.expect("the lease recorded its end");
	assert_eq!(reason, lease::Reason::Shutdown);
}

/// A transport admitted before a pause, still awaiting its auth decision, holds the pause
/// drain until it leaves, and a decision still pending at the pause deadline is cut there.
#[kio::test]
async fn a_pause_waits_for_a_pending_admission_until_its_deadline() {
	let (trigger, observer) = shutdown::Observer::new(WINDOW);
	let active = observer.admission().enter().expect("open");
	assert!(trigger.pause(PAUSE));
	let drained = paused_drained(&observer);
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert!(!drained.is_finished(), "a pause ignored an admitted transport");
	// Served after the pause, the transport's own admission keeps counting it.
	let serving = observer.serve();
	drop(active);
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert!(!drained.is_finished(), "a pause ignored a session served after it");
	drop(serving);
	kio::clock::timeout(Duration::from_millis(1), drained)
		.await
		.expect("the pause drain outlived its last session")
		.unwrap();

	let started = kio::clock::now();
	let decided = observer.until_deadline(std::future::pending::<()>()).await;
	assert!(decided.is_none());
	assert!(
		started.elapsed() >= PAUSE - Duration::from_millis(2),
		"cut before the pause deadline"
	);
	assert!(started.elapsed() <= PAUSE, "cut after the pause deadline");

	// A resume lets a pending decision finish instead.
	assert!(trigger.resume());
	assert!(trigger.pause(PAUSE));
	let pending = {
		let observer = observer.clone();
		kio::clock::sim::spawn(async move { observer.until_deadline(kio::clock::sleep(PAUSE * 2)).await })
	};
	kio::clock::sleep(Duration::from_millis(1)).await;
	assert!(trigger.resume());
	assert!(
		pending.await.unwrap().is_some(),
		"a resumed pause cut a pending decision"
	);
}
