//! What [`supervise`] reports when the lease hears of the session's close before the session does.

use super::*;
use moq_auth::lease;
use moq_net::transport::memory;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake};
use std::time::Duration;

/// How long the connection's own grant lasts, and well over what a step takes to settle.
const GAP: Duration = Duration::from_secs(1);

/// Polls a future the moment it is woken, inside whatever woke it: as early as another thread
/// could run it.
struct Eager<T> {
	future: Mutex<Pin<Box<dyn Future<Output = T> + Send>>>,
	/// Woken since it was last polled.
	woken: AtomicBool,
	output: Mutex<Option<T>>,
}

impl<T: Send + 'static> Eager<T> {
	fn start(future: impl Future<Output = T> + Send + 'static) -> Arc<Self> {
		let eager = Arc::new(Self {
			future: Mutex::new(Box::pin(future)),
			woken: AtomicBool::new(false),
			output: Mutex::new(None),
		});
		eager.clone().wake();
		eager
	}
}

impl<T: Send + 'static> Wake for Eager<T> {
	fn wake(self: Arc<Self>) {
		self.woken.store(true, Ordering::Relaxed);
		// Woken by its own poll, which goes around again.
		let Ok(mut future) = self.future.try_lock() else {
			return;
		};
		let waker = self.clone().into();
		while self.output.lock().unwrap().is_none() && self.woken.swap(false, Ordering::Relaxed) {
			if let Poll::Ready(output) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
				*self.output.lock().unwrap() = Some(output);
			}
		}
	}
}

/// Close a session held only by the token its client's requests carry with `err`, and return
/// the result and the reason reported.
async fn closed(err: moq_net::SessionError) -> (anyhow::Result<()>, lease::Reason) {
	let version: moq_net::Version = "moq-transport-23".parse().unwrap();
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (dialing, accepting) = memory::pair(config);
	let now = moq_net::clock::Instant::now();
	let spawn = |driver| drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));

	let grant = || moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
	let (auth, mut admissions) = auth::Auth::embedded("test");
	let mut expiring = grant();
	expiring.expires = Some(kio::clock::wall() + GAP);
	let (owner, consumer) = lease::Producer::new(expiring);
	let (lease, ()) = tokio::join!(auth.admit(auth.request(moq_auth::Transport::Quic, "/")), async {
		admissions.next().await.unwrap().grant(consumer);
	});

	let origin = || {
		let (origin, driver) = moq_net::origin::Producer::new(Default::default());
		drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
		origin
	};
	let (published, received) = (origin(), origin());
	// Discovery is the request that carries the token.
	let _routes = received.consume().routes();
	let (client, (session, lease)) = tokio::join!(
		async {
			let token = moq_net::setup::Token {
				kind: moq_net::setup::Token::OUT_OF_BAND,
				value: b"token".to_vec(),
			};
			let client = moq_net::Client::new()
				.with_versions(version.into())
				.with_token(token)
				.with_subscriber(received);
			let (session, driver) = client.connect(now, dialing).await.unwrap();
			spawn(driver);
			session
		},
		async {
			let server = moq_net::Server::new()
				.with_versions(version.into())
				.with_publisher(published.consume());
			let mut request = server.handshake(now, accepting).await.unwrap();
			let lease = lease
				.unwrap()
				.preparing(request.auth(), request.requests(), request.role())
				.unwrap();
			let (session, driver) = request.ok().await.unwrap();
			spawn(driver);
			(session, lease)
		},
	);
	let serving = crate::shutdown::Observer::disabled().serve();
	let supervised = Eager::start(supervise(session, lease, serving, None));
	let admission = kio::clock::timeout(GAP / 2, admissions.next()).await;
	(admission.expect("a request carried the token").unwrap()).grant(lease::Consumer::fixed(grant()));
	kio::clock::sleep(2 * GAP).await;
	assert!(
		supervised.output.lock().unwrap().is_none(),
		"the token did not outlive the connection's grant"
	);

	client.abort(err.into());
	let reason = owner.closed().await.0;
	kio::clock::sleep(GAP).await;
	let result = supervised.output.lock().unwrap().take().expect("the session ended");
	(result, reason)
}

/// Regression: an ordinary close reported `dropped`, because it withdrew the session's
/// credentials before the session reported it.
#[kio::test]
async fn a_close_heard_by_the_lease_first_reports_the_close() {
	use moq_net::{Error, SessionError};
	let (result, reason) = closed(SessionError::Cancel).await;
	assert_eq!(reason, lease::Reason::from("closed"));
	result.expect_err("the peer closed the session");

	let (result, reason) = closed(SessionError::ProtocolViolation).await;
	let expected = Error::from(SessionError::ProtocolViolation).to_string();
	assert_eq!(reason, lease::Reason::from(expected));
	result.expect_err("the peer closed the session");
}
