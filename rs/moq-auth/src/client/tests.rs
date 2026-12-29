use super::*;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::post};
use moq_net::Prefixes;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

fn prefixes(texts: &[&str]) -> Prefixes {
	texts.iter().map(|text| text.parse().unwrap()).collect()
}

fn request() -> Request {
	let mut request = Request::new("relay-1", crate::Transport::Quic, "/demo/room");
	request.id = "0123".into();
	request
}

/// The credential a test attaches in band.
fn replacement() -> Token {
	Token {
		kind: Token::OUT_OF_BAND,
		value: b"replacement".to_vec(),
	}
}

/// Records every request body the server saw, in order.
#[derive(Clone, Default)]
struct Log(kio::Shared<Vec<Request>>);

impl Log {
	fn events(&self) -> Vec<Event> {
		self.0.read().iter().map(|r| r.event.clone()).collect()
	}

	fn revalidates(&self) -> usize {
		self.events()
			.iter()
			.filter(|event| matches!(event, Event::Revalidate { .. }))
			.count()
	}

	/// Wait until the requests seen so far satisfy `done`.
	async fn until(&self, mut done: impl FnMut(&[Request]) -> bool + Unpin) {
		self.0
			.wait(|log| if done(log) { Poll::Ready(()) } else { Poll::Pending })
			.await;
	}

	/// Wait for the background `end` POST and return it.
	async fn end(&self) -> Request {
		let is_end = |r: &Request| matches!(r.event, Event::End { auth: None, .. });
		self.until(|log| log.iter().any(is_end)).await;
		self.0.read().iter().find(|r| is_end(r)).cloned().unwrap()
	}
}

/// Serve `app` on a loopback port until the test's runtime ends.
async fn serve(app: Router) -> Url {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await });
	url
}

/// An HTTP auth server that logs each request and answers with `respond`.
async fn server(log: Log, respond: impl Fn(&Request) -> Response + Clone + Send + Sync + 'static) -> Url {
	let handle = async move |Json(request): Json<Request>| {
		let response = respond(&request);
		log.0.lock().push(request);
		response
	};
	serve(Router::new().route("/", post(handle))).await
}

/// An empty reply with `status`.
fn status(status: u16) -> Response {
	StatusCode::from_u16(status).unwrap().into_response()
}

/// An in-process auth server for controlled clocks. It logs each
/// request and answers with `respond`, never when that returns `None`. With no
/// socket, the clock only advances once every answer has landed.
#[derive(Clone)]
struct Script {
	identity: Arc<()>,
	log: Log,
	#[expect(
		clippy::type_complexity,
		reason = "a one-off test responder; an alias would only move the type"
	)]
	respond: std::sync::Arc<dyn Fn(&Request) -> Option<Result<Grant, Failure>> + Send + Sync>,
}

impl Script {
	fn new(log: Log, respond: impl Fn(&Request) -> Option<Result<Grant, Failure>> + Send + Sync + 'static) -> Self {
		Self {
			identity: Arc::new(()),
			log,
			respond: std::sync::Arc::new(respond),
		}
	}

	async fn connect(&self) -> crate::Result<lease::Consumer> {
		admit(
			Arc::new(self.clone()),
			request(),
			Context::new(request(), self.identity.clone()),
		)
		.await
	}
	async fn attach(&self, owner: &lease::Consumer, token: Token) -> crate::Result<lease::Consumer> {
		let (context, request) = owner
			.context()
			.ok_or(Error::Refused(Default::default()))?
			.attach(token, &self.identity)?;
		admit(Arc::new(self.clone()), request, context).await
	}
}

impl Server for Script {
	async fn request(&self, request: &Request) -> Result<Grant, Failure> {
		self.log.0.lock().push(request.clone());
		let answer = (self.respond)(request);
		match answer {
			Some(answer) => answer,
			None => std::future::pending().await,
		}
	}

	async fn end(&self, request: &Request) -> crate::Result<()> {
		self.log.0.lock().push(request.clone());
		Ok(())
	}
}

fn client(server: &Url) -> Client {
	Client::new(server.clone(), None).unwrap()
}

/// The wire carries whole seconds, so a cadence under one second would serialize
/// as zero and be refused; these tests run on a one-second cadence.
fn grant(expires_in: Option<Duration>, revalidate: Option<Duration>) -> Grant {
	let mut grant = Grant::new(prefixes(&[""]), Prefixes::new());
	grant.expires = expires_in.map(|d| kio::clock::wall() + d);
	grant.revalidate = revalidate;
	grant
}

/// A lease nobody drives has nobody to tell, so it is reported as it ends.
#[tokio::test]
async fn a_fixed_lease_is_reported_at_close() {
	let consumer = lease::Consumer::fixed(grant(None, None));
	let mut reported = std::pin::pin!(consumer.reported());
	assert!(pending(reported.as_mut()), "reported while still open");
	consumer.close("done", Bytes::default());
	assert!(!pending(reported), "a fixed lease waited on nobody");
}

/// Poll `future` once, reporting whether it is still pending.
fn pending(future: Pin<&mut impl Future>) -> bool {
	future
		.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
		.is_pending()
}

#[tokio::test]
async fn an_attached_lease_never_reports_the_connection_end() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	let owner = script.connect().await.unwrap();
	let retained = owner.clone();
	let attached = script.attach(&owner, replacement()).await.unwrap();
	let reported = attached.reported();
	drop(attached);
	reported.await;
	{
		let events = log.0.read();
		assert!(matches!(events.last().unwrap().event, Event::End { .. }));
		let attachment = events[1].event.auth().expect("attachment identity");
		assert_eq!(events[2].event.auth(), Some(attachment));
		// The attachment speaks for the connection: its request, with the new token.
		let mut expected = events[0].clone();
		expected.token = Some(replacement());
		expected.event = events[1].event.clone();
		assert_eq!(events[1], expected);
	}
	owner.close("done", Bytes { sent: 7, received: 11 });
	match log.end().await.event {
		Event::End { reason, bytes, .. } => {
			assert_eq!(reason, Reason::Session("done".into()));
			assert_eq!(bytes, Bytes { sent: 7, received: 11 });
		}
		other => panic!("expected connection end, got {other:?}"),
	}
	drop(retained);
}

#[tokio::test]
async fn an_attached_lease_ends_with_its_connection() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	let owner = script.connect().await.unwrap();
	let attached = script.attach(&owner, replacement()).await.unwrap();
	owner.close(Reason::Shutdown, Bytes::default());
	assert_eq!(attached.closed().await, Reason::Shutdown);
	log.end().await;
	attached.revalidate();
	tokio::task::yield_now().await;
	assert!(
		matches!(
			log.events().as_slice(),
			[
				Event::Connect,
				Event::Attach { .. },
				Event::End { .. },
				Event::End { .. }
			]
		),
		"an attached lease outlived its connection's End"
	);
}

#[tokio::test]
async fn initial_credential_expiry_does_not_end_a_renewed_connection() {
	tokio::time::pause();
	let log = Log::default();
	let script = Script::new(log.clone(), |request| {
		let seconds = if request.token == Some(replacement()) { 5 } else { 1 };
		Some(Ok(grant(Some(Duration::from_secs(seconds)), None)))
	});
	let owner = script.connect().await.unwrap();
	let attached = script.attach(&owner, replacement()).await.unwrap();
	assert_eq!(owner.closed().await, Reason::Expired);
	assert!(matches!(
		log.events().as_slice(),
		[Event::Connect, Event::Attach { .. }]
	));
	assert!(matches!(attached.poll_closed(&kio::Waiter::noop()), Poll::Pending));
	owner.close(Reason::Shutdown, Bytes::default());
	assert!(matches!(
		log.end().await.event,
		Event::End {
			reason: Reason::Shutdown,
			..
		}
	));
	drop(attached);
}

/// Only the connection's own client attaches to it, never to another attachment or
/// after it ended.
#[tokio::test]
async fn an_attachment_needs_a_live_connection_from_its_client() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	let owner = script.connect().await.unwrap();
	let other = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	assert!(matches!(
		other.attach(&owner, replacement()).await,
		Err(Error::Refused(_))
	));
	let attached = script.attach(&owner, replacement()).await.unwrap();
	assert!(matches!(
		script.attach(&attached, replacement()).await,
		Err(Error::Refused(_))
	));
	assert!(matches!(
		log.events().as_slice(),
		[Event::Connect, Event::Attach { .. }]
	));
	owner.clone().close("done", Bytes::default());
	assert!(matches!(
		script.attach(&owner, replacement()).await,
		Err(Error::Refused(_))
	));
	drop(attached);
}

#[tokio::test]
async fn http_error_redacts_url() {
	// A bound, unlistening socket keeps the port reserved while refusing dials with ECONNREFUSED,
	// so reqwest fails with the dialed URL attached without racing parallel tests.
	let socket = tokio::net::TcpSocket::new_v4().expect("socket");
	socket.bind("127.0.0.1:0".parse().expect("address")).expect("bind");
	let address = socket.local_addr().expect("local address");

	let url = format!("http://user:pass@{address}/?jwt=secret").parse().unwrap();
	let err = Client::new(url, None).unwrap().connect(request()).await.unwrap_err();
	drop(socket);

	assert!(matches!(err, Error::Unavailable(_)), "unexpected error: {err}");
	let printed = format!("{err} {err:?}");
	for secret in ["jwt", "secret", "user:pass"] {
		assert!(!printed.contains(secret), "error leaked {secret}: {printed}");
	}
}

/// A 307 or 308 from the auth server fails every credential-bearing request, and the body
/// never reaches the destination the redirect names.
#[tokio::test]
async fn redirects_are_refused_without_resending_the_credential() {
	// Counts every request, whatever its path, method, or body.
	let followed = Arc::new(AtomicUsize::new(0));
	let count = followed.clone();
	let foreign = serve(Router::new().fallback(async move || {
		count.fetch_add(1, Ordering::SeqCst);
	}))
	.await;
	let location = HeaderValue::try_from(foreign.join("foreign").unwrap().as_str()).unwrap();
	for status in [StatusCode::TEMPORARY_REDIRECT, StatusCode::PERMANENT_REDIRECT] {
		let log = Log::default();
		let location = location.clone();
		let auth = server(log.clone(), move |_| {
			(status, [(header::LOCATION, location.clone())]).into_response()
		})
		.await;
		let client = client(&auth);

		let refused = |err: Error| {
			assert!(
				matches!(&err, Error::Unavailable(message) if message.contains("redirects are not followed")),
				"{status}: {err}"
			);
		};
		refused(client.connect(request()).await.unwrap_err());
		refused(
			Server::request(client.transport.as_ref(), &request())
				.await
				.unwrap_err()
				.into(),
		);
		refused(Server::end(client.transport.as_ref(), &request()).await.unwrap_err());
		assert_eq!(log.0.read().len(), 3);
	}
	assert_eq!(followed.load(Ordering::SeqCst), 0, "a credential followed the redirect");
}

#[kio::test]
async fn revalidate_runs_on_cadence_and_applies_the_reply() {
	let log = Log::default();
	let script = Script::new(log.clone(), |request| {
		let mut grant = grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(1)));
		if matches!(request.event, Event::Revalidate { .. }) {
			grant.tier = Some("moved".into());
		}
		Some(Ok(grant))
	});

	let client = Client::with_transport(script);
	// A clone serves in the original's place.
	let mut consumer = client.clone().connect(request()).await.unwrap();
	let fresh = kio::clock::timeout(Duration::from_secs(3), consumer.changed())
		.await
		.expect("a re-check within the cadence")
		.unwrap();
	assert_eq!(fresh.tier.as_deref(), Some("moved"));
	assert_eq!(log.events(), [Event::Connect, Event::Revalidate { auth: None }]);
	let reported = consumer.reported();
	consumer.close(Reason::Shutdown, Bytes::default());
	reported.await;
	assert!(matches!(
		log.end().await.event,
		Event::End {
			reason: Reason::Shutdown,
			..
		}
	));
}

/// A forbidding re-check's detail reaches the session and the `end` report; another
/// reason's never does.
#[tokio::test(start_paused = true)]
async fn a_forbidding_recheck_carries_its_detail_to_the_end() {
	let detail = crate::refusal::Detail::new("plan-limit").unwrap();
	for (reason, expected) in [
		(crate::refusal::Reason::Forbidden, Some(detail.clone())),
		(crate::refusal::Reason::Refused, None),
	] {
		let refusal = Refusal {
			reason,
			detail: Some(detail.clone()),
			..Default::default()
		};
		let log = Log::default();
		let script = Script::new(log.clone(), move |request| {
			Some(match request.event {
				Event::Connect | Event::Attach { .. } => {
					Ok(grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(1))))
				}
				_ => Err(Failure::Refused(refusal.clone())),
			})
		});
		let consumer = script.connect().await.unwrap();
		let ended = consumer.closed().await;
		assert_eq!(consumer.detail(), expected, "{reason}");
		consumer.close(ended, Bytes::default());
		assert_eq!(
			match log.end().await.event {
				Event::End { detail, .. } => detail,
				_ => None,
			},
			expected,
			"{reason}"
		);
	}
}

/// A session forbidden by another of its credentials reports that verdict's detail,
/// not the lease's own.
#[tokio::test(start_paused = true)]
async fn forbid_reports_the_named_detail() {
	let detail = crate::refusal::Detail::new("plan-limit").unwrap();
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	let consumer = script.connect().await.unwrap();
	assert_eq!(
		consumer.forbid(Some(detail.clone()), Bytes::default()),
		Reason::Forbidden
	);
	let end = log.end().await;
	assert!(
		matches!(
			end.event,
			Event::End {
				reason: Reason::Forbidden,
				..
			}
		),
		"{end:?}"
	);
	assert!(matches!(end.event, Event::End { detail: Some(ref got), .. } if got == &detail));
}

/// Regression: a cadence past the clock's range overflowed `Instant` and panicked
/// the driver, at connect and on each reply. It never fires; the grant expires.
#[tokio::test]
async fn a_cadence_past_the_clock_never_rechecks() {
	tokio::time::pause();
	let log = Log::default();
	let script = Script::new(log.clone(), |_| {
		Some(Ok(grant(
			Some(Duration::from_secs(3)),
			Some(Duration::from_secs(u64::MAX)),
		)))
	});

	let consumer = script.connect().await.unwrap();
	// A nudge's reply schedules the next re-check the same way.
	consumer.revalidate();
	let reason = kio::clock::timeout(Duration::from_secs(4), consumer.closed())
		.await
		.expect("closed at expires");
	assert_eq!(reason, Reason::Expired);
	assert_eq!(log.revalidates(), 1, "only the nudge re-checked");
}

/// An outage is evidence of nothing: the grant stands through failed re-checks
/// until `expires`, and closes then, not later.
#[tokio::test]
async fn an_outage_keeps_the_grant_until_expires() {
	tokio::time::pause();
	let expires = kio::clock::wall() + Duration::from_secs(3);
	let log = Log::default();
	let script = Script::new(log.clone(), move |request| {
		Some(match request.event {
			Event::Connect | Event::Attach { .. } => {
				let mut grant = grant(None, Some(Duration::from_secs(1)));
				grant.expires = Some(expires);
				Ok(grant)
			}
			_ => {
				let failed = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
				Err(Failure::Unavailable(failed.to_string()))
			}
		})
	});

	// `expires` is wall-clock time, which the client maps onto Tokio's clock
	// somewhere inside `connect`, so bracket it: the bounds hold however long it takes.
	let (wall, tick) = (kio::clock::wall(), kio::clock::now());
	let consumer = script.connect().await.unwrap();
	let earliest = tick.saturating_add(expires.checked_duration_since(kio::clock::wall()).unwrap());
	let latest = kio::clock::now().saturating_add(expires.checked_duration_since(wall).unwrap());

	// A millisecond either side for Tokio's timer resolution.
	let tolerance = Duration::from_millis(1);
	assert!(
		kio::clock::timeout_at(earliest.saturating_sub(tolerance), consumer.closed())
			.await
			.is_err(),
		"an outage must not close before expires"
	);
	assert!(log.revalidates() >= 1, "the outage was answered before expires");
	assert_eq!(
		consumer.grant().publish.path,
		prefixes(&[""]),
		"the grant stands through the outage"
	);
	let reason = kio::clock::timeout_at(latest.saturating_add(tolerance), consumer.closed())
		.await
		.expect("closed at expires, not later");
	assert_eq!(reason, Reason::Expired);
	consumer.close(reason, Bytes::default());
	assert!(matches!(
		log.end().await.event,
		Event::End {
			reason: Reason::Expired,
			..
		}
	));
}

/// A grant re-checked every second.
fn rechecked() -> Grant {
	grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(1)))
}

/// Answers `connect` and `attach` with [`rechecked`], and every re-check with `recheck`.
fn rechecks(log: Log, recheck: impl Fn() -> Option<Result<Grant, Failure>> + Send + Sync + 'static) -> Script {
	Script::new(log, move |request| match request.event {
		Event::Revalidate { .. } => recheck(),
		_ => Some(Ok(rechecked())),
	})
}

/// A [`Script`] that holds each request `hold` picks, `end` included, until released.
struct Gate {
	script: Script,
	hold: fn(&Event) -> bool,
	arrived: tokio::sync::Notify,
	release: tokio::sync::Notify,
}

impl Gate {
	fn new(script: Script, hold: fn(&Event) -> bool) -> Arc<Self> {
		Arc::new(Self {
			script,
			hold,
			arrived: Default::default(),
			release: Default::default(),
		})
	}

	async fn pass(&self, request: &Request) {
		if (self.hold)(&request.event) {
			self.arrived.notify_one();
			self.release.notified().await;
		}
	}

	async fn connect(self: &Arc<Self>) -> crate::Result<lease::Consumer> {
		let context = Context::new(request(), self.script.identity.clone());
		admit(self.clone(), request(), context).await
	}

	fn attach(
		self: &Arc<Self>,
		owner: &lease::Consumer,
	) -> impl Future<Output = crate::Result<lease::Consumer>> + Send + use<> {
		let (context, request) = owner
			.context()
			.unwrap()
			.attach(replacement(), &self.script.identity)
			.unwrap();
		admit(self.clone(), request, context)
	}
}

impl Server for Gate {
	async fn request(&self, request: &Request) -> Result<Grant, Failure> {
		self.pass(request).await;
		self.script.request(request).await
	}

	async fn end(&self, request: &Request) -> crate::Result<()> {
		self.pass(request).await;
		self.script.end(request).await
	}
}

/// The `end` POST follows a close with its facts, or a bare drop with none.
#[tokio::test]
async fn connect_admits_and_end_follows_the_close() {
	for close in [true, false] {
		let log = Log::default();
		let server = server(log.clone(), |_| Json(grant(None, None)).into_response()).await;

		let consumer = client(&server).connect(request()).await.unwrap();
		assert_eq!(consumer.grant().publish.path, prefixes(&[""]));
		assert_eq!(log.events(), [Event::Connect]);

		let (expected, sent) = match close {
			true => {
				let bytes = Bytes { sent: 7, received: 11 };
				consumer.close("disconnected", bytes);
				(Reason::Session("disconnected".into()), bytes)
			}
			false => {
				drop(consumer);
				(Reason::Dropped, Bytes::default())
			}
		};
		let end = log.end().await;
		assert_eq!(end.id, "0123");
		let Event::End { reason, bytes, .. } = end.event else {
			panic!("expected an end");
		};
		assert_eq!((reason, bytes), (expected, sent));
	}
}

/// A closed lease is reported only once its `end` POST returns, so a caller
/// exiting on it never drops the decider's last word. The session's length is the lease's.
#[tokio::test(start_paused = true)]
async fn reported_waits_for_the_end_post() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	let server = Gate::new(script, |event| matches!(event, Event::End { .. }));
	let owner = server.connect().await.unwrap();
	let mut reported = std::pin::pin!(owner.reported());
	tokio::time::advance(Duration::from_secs(60)).await;
	assert!(pending(reported.as_mut()), "reported while still open");

	owner.close(Reason::Shutdown, Bytes::default());
	server.arrived.notified().await;
	assert!(pending(reported.as_mut()), "reported before the end POST returned");
	server.release.notify_one();
	reported.await;
	assert!(matches!(
		log.end().await.event,
		Event::End { duration, .. } if duration == Duration::from_secs(60)
	));
}

/// An `end` POST that fails still releases a caller waiting on the report.
#[tokio::test(start_paused = true)]
async fn a_failed_end_post_is_still_reported() {
	struct FailedEnd;
	impl Server for FailedEnd {
		async fn request(&self, _: &Request) -> Result<Grant, Failure> {
			Ok(grant(None, None))
		}
		async fn end(&self, _: &Request) -> crate::Result<()> {
			Err(Error::Unavailable("down".into()))
		}
	}
	let owner = Client::with_transport(FailedEnd).connect(request()).await.unwrap();
	let reported = owner.reported();
	owner.close("done", Bytes::default());
	reported.await;
}

/// `connect` waits as long as its caller does, so a server answering past the
/// fixed bound still admits the session. An attached credential arrives after the
/// handshake, which nothing else bounds, so it keeps the bound.
#[tokio::test(start_paused = true)]
async fn connect_waits_for_a_slow_server_but_attach_does_not() {
	let script = Script::new(Log::default(), |_| Some(Ok(grant(None, None))));
	let server = Gate::new(script, |_| true);
	let late = TIMEOUT + Duration::from_secs(1);

	let start = kio::clock::now();
	let release = async {
		kio::clock::sleep(late).await;
		server.release.notify_one();
	};
	let (owner, ()) = tokio::join!(server.connect(), release);
	let owner = owner.expect("connect gave up on a slow server");
	assert_eq!(start.elapsed(), late);

	let start = kio::clock::now();
	let Err(err) = server.attach(&owner).await else {
		panic!("an attached credential waited past its bound");
	};
	assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
	assert_eq!(start.elapsed(), TIMEOUT);
}

#[tokio::test]
async fn a_withdrawn_attachment_lands_its_revalidate_before_end() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	let server = Gate::new(script, |event| matches!(event, Event::Revalidate { .. }));
	let owner = server.connect().await.unwrap();
	let attached = server.attach(&owner).await.unwrap();
	attached.revalidate();
	server.arrived.notified().await;
	drop(attached);
	tokio::task::yield_now().await;
	owner.close(Reason::Shutdown, Bytes::default());
	tokio::task::yield_now().await;
	assert!(
		matches!(log.events().as_slice(), [Event::Connect, Event::Attach { .. }]),
		"end overtook a withdrawn attachment's in-flight revalidate"
	);
	server.release.notify_one();
	log.end().await;
	assert!(matches!(
		log.events().as_slice(),
		[
			Event::Connect,
			Event::Attach { .. },
			Event::Revalidate { auth: Some(_) },
			Event::End { auth: Some(_), .. },
			Event::End { auth: None, .. }
		]
	));
}

#[tokio::test]
async fn connection_end_waits_for_an_attachment_already_being_verified() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
	let server = Gate::new(script, |event| matches!(event, Event::Attach { .. }));
	let owner = server.connect().await.unwrap();
	let pending = tokio::spawn(server.attach(&owner));
	server.arrived.notified().await;
	owner.close(Reason::Shutdown, Bytes::default());
	tokio::task::yield_now().await;
	assert_eq!(
		log.events(),
		[Event::Connect],
		"end overtook an in-flight attach for the same id"
	);
	server.release.notify_one();
	assert!(matches!(pending.await.unwrap(), Err(Error::Refused(_))));
	assert!(matches!(
		log.end().await.event,
		Event::End {
			reason: Reason::Shutdown,
			..
		}
	));
	assert!(matches!(
		log.events().as_slice(),
		[Event::Connect, Event::Attach { .. }, Event::End { .. }]
	));
}

/// What a relay makes of the auth server's reply.
#[derive(Debug)]
enum Reply {
	Admitted,
	Refused(Refusal),
	Unavailable,
	/// The server's fault and final, not an outage.
	InvalidGrant,
}

#[tokio::test]
async fn refusals_and_outages_refuse_at_connect() {
	use crate::refusal::{Detail, Reason::*};
	let bare = |reason| {
		Reply::Refused(Refusal {
			reason,
			..Default::default()
		})
	};
	let plain = status;
	let text = |code, body: &str| (StatusCode::from_u16(code).unwrap(), body.to_owned()).into_response();
	// JSON allows trailing whitespace, so the padded reply still parses.
	let padded = |status: u16, body: &str, len: usize| text(status, &format!("{body}{}", " ".repeat(len - body.len())));
	let challenged = |challenges: &[&str]| {
		// A refusal in the body does not outweigh the challenge.
		let mut response = (StatusCode::UNAUTHORIZED, Json(Refusal::default())).into_response();
		for challenge in challenges {
			response
				.headers_mut()
				.append(header::WWW_AUTHENTICATE, HeaderValue::try_from(*challenge).unwrap());
		}
		response
	};
	let admits = serde_json::to_string(&grant(None, None)).unwrap();
	let expired = r#"{"reason":"expired","root":"tenant"}"#;
	let attributed = |reason| Refusal {
		reason,
		root: Some("tenant".into()),
		tier: Some("edge".into()),
		detail: None,
	};

	let mut cases = vec![
		(plain(401), bare(Refused)),
		(plain(403), bare(Forbidden)),
		(text(401, "legacy refusal"), bare(Refused)),
		(text(403, "legacy refusal"), bare(Forbidden)),
		(text(200, "nope"), Reply::InvalidGrant),
		(
			text(200, r#"{"publish":[""],"publish_rate":8000}"#),
			Reply::InvalidGrant,
		),
		// A grant that reaches nothing is forbidden.
		(Json(Grant::default()).into_response(), bare(Forbidden)),
		// A reply of exactly `MAX_REPLY` bytes is read; one byte more never is.
		(padded(200, &admits, MAX_REPLY), Reply::Admitted),
		(padded(200, &admits, MAX_REPLY + 1), Reply::InvalidGrant),
		(padded(403, expired, MAX_REPLY + 1), bare(Forbidden)),
		// Attribution that does not parse drops, keeping the explicit reason over the status.
		(text(403, r#"{"reason":"refused","tier":"a\"b"}"#), bare(Refused)),
		(
			text(403, r#"{"reason":"future","root":"tenant","tier":"edge"}"#),
			Reply::Refused(attributed(Refused)),
		),
		// A 401 rejects the relay's own secret only when it carries a `Basic` challenge.
		(challenged(&["Basic"]), Reply::Unavailable),
		(challenged(&["basic"]), Reply::Unavailable),
		(challenged(&[r#"Basic realm="auth""#]), Reply::Unavailable),
		(
			challenged(&[r#"Bearer realm="a, b", error="invalid_token", BASIC realm="auth""#]),
			Reply::Unavailable,
		),
		(challenged(&["Bearer", "Basic"]), Reply::Unavailable),
		(challenged(&[]), bare(Refused)),
		(challenged(&["Bearer"]), bare(Refused)),
		(challenged(&["Basically"]), bare(Refused)),
		(challenged(&[r#"Bearer realm="a, Basic b""#]), bare(Refused)),
		(challenged(&[r#"Bearer realm="a\", Basic b""#]), bare(Refused)),
	];
	for status in [400, 404, 408, 429, 500, 503] {
		cases.push((plain(status), Reply::Unavailable));
	}
	for reason in [Refused, Forbidden, Expired, Malformed, Limit] {
		let refusal = Refusal {
			detail: Some(Detail::new("plan-limit").unwrap()),
			..attributed(reason)
		};
		cases.push((
			(StatusCode::FORBIDDEN, Json(&refusal)).into_response(),
			Reply::Refused(refusal),
		));
	}

	for (index, (reply, expected)) in cases.into_iter().enumerate() {
		let reply = Arc::new(std::sync::Mutex::new(Some(reply)));
		let server = server(Log::default(), move |request| match request.event {
			Event::Connect => reply.lock().unwrap().take().unwrap(),
			Event::End { .. } => status(200),
			_ => panic!("unexpected request"),
		})
		.await;
		let client = client(&server);
		let request = request();
		let actual = client.connect(request).await.map(|lease| lease.grant());
		let matched = match (&actual, &expected) {
			(Ok(_), Reply::Admitted) => true,
			(Err(Error::Refused(actual)), Reply::Refused(expected)) => actual == expected,
			(Err(Error::Unavailable(_)), Reply::Unavailable) => true,
			(Err(Error::InvalidGrant(_)), Reply::InvalidGrant) => true,
			_ => false,
		};
		assert!(matched, "case {index}: {actual:?}, not {expected:?}");
	}
}

#[tokio::test(start_paused = true)]
async fn an_expired_grant_is_refused() {
	let mut grant = grant(None, None);
	grant.expires = Some(kio::clock::wall() - Duration::from_secs(1));
	let script = Script::new(Log::default(), move |_| Some(Ok(grant.clone())));
	assert!(matches!(script.connect().await, Err(Error::GrantExpired)));
}

/// A refused re-check ends the lease with its reason. An empty grant is forbidden: the
/// credential still verifies but reaches nothing. One the relay cannot apply is invalid.
#[tokio::test(start_paused = true)]
async fn a_failed_recheck_revokes() {
	type Answer = fn() -> Result<Grant, Failure>;
	fn refused(reason: crate::refusal::Reason) -> Result<Grant, Failure> {
		Err(Failure::Refused(Refusal {
			reason,
			..Default::default()
		}))
	}
	let answers: [(Answer, Reason); 6] = [
		(|| refused(crate::refusal::Reason::Refused), Reason::Refused),
		(|| refused(crate::refusal::Reason::Forbidden), Reason::Forbidden),
		(|| refused(crate::refusal::Reason::Expired), Reason::Expired),
		(|| Ok(Grant::default()), Reason::Forbidden),
		(|| Ok(grant(None, Some(Duration::from_secs(1)))), Reason::Invalid),
		(
			|| serde_json::from_str("{").map_err(|err| Failure::InvalidGrant(err.to_string())),
			Reason::Invalid,
		),
	];
	for (answer, expected) in answers {
		let consumer = rechecks(Log::default(), move || Some(answer()))
			.connect()
			.await
			.unwrap();
		let reason = kio::clock::timeout(Duration::from_secs(3), consumer.closed())
			.await
			.expect("revoked within the cadence");
		assert_eq!(reason, expected);
	}
}

/// A re-check nobody answers holds up neither the grant's expiry nor a close.
#[tokio::test(start_paused = true)]
async fn a_stalled_recheck_blocks_nothing() {
	let script = Script::new(Log::default(), |request| match request.event {
		Event::Revalidate { .. } => None,
		_ => Some(Ok(grant(Some(Duration::from_secs(3)), Some(Duration::from_secs(1))))),
	});
	let consumer = script.connect().await.unwrap();
	let reason = kio::clock::timeout(Duration::from_secs(5), consumer.closed())
		.await
		.expect("expired while the re-check was in flight");
	assert_eq!(reason, Reason::Expired);

	let log = Log::default();
	let consumer = rechecks(log.clone(), || None).connect().await.unwrap();
	log.until(|log| log.iter().any(|r| matches!(r.event, Event::Revalidate { .. })))
		.await;
	consumer.close("disconnected", Bytes::default());
	assert!(matches!(
		log.end().await.event,
		Event::End {
			reason: Reason::Session(_),
			..
		}
	));
}

#[test]
fn url_schemes_are_checked_at_construction() {
	let new = |url: &str| Client::new(url.parse().unwrap(), None).map(drop);
	for url in [
		"http://127.0.0.1:4440/",
		"http://localhost:4440/",
		"http://[::1]:4440/",
		"https://auth.example/",
		#[cfg(unix)]
		"unix:///run/moq-auth.sock",
	] {
		new(url).unwrap_or_else(|err| panic!("{url}: {err}"));
	}

	// The refused URL is reported, minus anything that may carry a credential.
	for scheme in ["http", "ftp"] {
		let err = new(&format!("{scheme}://user:pass@auth.example/?jwt=secret#frag")).unwrap_err();
		match scheme {
			"http" => assert!(matches!(err, Error::InsecureUrl(_)), "{err}"),
			_ => assert!(matches!(err, Error::InvalidUrl(_)), "{err}"),
		}
		let printed = format!("{err} {err:?}");
		assert!(printed.contains("auth.example/"), "{printed}");
		for secret in ["jwt", "secret", "user", "pass", "frag"] {
			assert!(!printed.contains(secret), "error leaked {secret}: {printed}");
		}
	}
}

/// A nudge while idle re-checks at once, as during a backoff, which leaves the driver in the
/// same state: nothing in flight, a timer armed. A burst while one is in flight re-checks once
/// more when its reply lands.
#[tokio::test(start_paused = true)]
async fn a_nudge_rechecks_once() {
	let hour = Some(Duration::from_secs(3600));
	let log = Log::default();
	let script = Script::new(log.clone(), move |_| Some(Ok(grant(hour, hour))));
	let server = Gate::new(script, |event| matches!(event, Event::Revalidate { .. }));
	let consumer = server.connect().await.unwrap();
	let start = kio::clock::now();

	consumer.revalidate();
	server.arrived.notified().await;
	consumer.revalidate();
	consumer.revalidate();
	tokio::task::yield_now().await;
	server.release.notify_one();
	server.arrived.notified().await;
	assert_eq!(log.revalidates(), 1, "the second waited for the first's reply");
	server.release.notify_one();
	log.until(|log| log.len() == 3).await;

	// Nothing else is due before the cadence.
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert_eq!(start.elapsed(), Duration::from_secs(60), "every nudge posted at once");
	assert_eq!(log.revalidates(), 2, "a burst is one extra POST");
}

/// What the server heard of `publishing` on each request.
fn heard(log: &Log) -> Vec<Option<bool>> {
	log.0.read().iter().map(|request| request.publishing).collect()
}

/// A grant that asks for re-checks, on a cadence no test reaches.
fn distantly_rechecked() -> Grant {
	let cadence = Duration::from_secs(1 << 20);
	grant(Some(cadence * 2), Some(cadence))
}

/// Starting and stopping each re-check once, repeating either says nothing, and `end` carries
/// what the session did last.
#[tokio::test(start_paused = true)]
async fn publishing_rechecks_on_each_change() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(distantly_rechecked())));
	let consumer = script.connect().await.unwrap();
	let settle = || kio::clock::sleep(Duration::from_secs(60));

	consumer.set_publishing(true);
	consumer.set_publishing(true);
	settle().await;
	assert_eq!(heard(&log), [None, Some(true)]);

	consumer.set_publishing(false);
	settle().await;
	consumer.set_publishing(true);
	consumer.set_publishing(false);
	settle().await;
	assert_eq!(heard(&log), [None, Some(true), Some(false)], "a flap nobody saw");

	consumer.set_publishing(true);
	settle().await;
	consumer.close("disconnected", Bytes::default());
	assert_eq!(log.end().await.publishing, Some(true));
	assert_eq!(log.revalidates(), 3);
}

/// Every other re-check carries it too, so one sent before the change is asked about counts.
#[tokio::test(start_paused = true)]
async fn a_nudge_carries_publishing() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(distantly_rechecked())));
	let consumer = script.connect().await.unwrap();
	consumer.set_publishing(true);
	consumer.revalidate();
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert_eq!(heard(&log), [None, Some(true)], "asked twice about one change");
}

/// One re-check is in flight however often a session flaps, and the last verdict applied
/// answers what it did last.
#[tokio::test(start_paused = true)]
async fn flapping_rechecks_once_per_answer() {
	let log = Log::default();
	let script = Script::new(log.clone(), |request| {
		let mut grant = distantly_rechecked();
		grant.label = Some(format!("{:?}", request.publishing));
		Some(Ok(grant))
	});
	let server = Gate::new(script, |event| matches!(event, Event::Revalidate { .. }));
	let consumer = server.connect().await.unwrap();

	consumer.set_publishing(true);
	server.arrived.notified().await;
	for _ in 0..100 {
		consumer.set_publishing(false);
		tokio::task::yield_now().await;
		consumer.set_publishing(true);
		tokio::task::yield_now().await;
	}
	consumer.set_publishing(false);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(log.revalidates(), 0, "the first is still unanswered");
	server.release.notify_one();
	server.arrived.notified().await;
	assert_eq!(consumer.grant().label.as_deref(), Some("Some(true)"));
	server.release.notify_one();
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert_eq!(heard(&log), [None, Some(true), Some(false)]);
	assert_eq!(consumer.grant().label.as_deref(), Some("Some(false)"));
}

/// During an outage the backoff's own retry carries the change, so flapping adds no requests,
/// and nothing is lost once the server answers.
#[tokio::test(start_paused = true)]
async fn flapping_waits_out_an_outage() {
	let run = async |flap: bool| {
		let log = Log::default();
		let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
		let script = Script::new(log.clone(), {
			let down = down.clone();
			move |request| match request.event {
				Event::Revalidate { .. } if down.load(Ordering::Relaxed) => {
					Some(Err(Failure::Unavailable("down".into())))
				}
				_ => Some(Ok(distantly_rechecked())),
			}
		});
		let consumer = script.connect().await.unwrap();
		consumer.set_publishing(true);
		for _ in 0..300 {
			kio::clock::sleep(Duration::from_millis(100)).await;
			if flap {
				consumer.set_publishing(false);
				kio::clock::sleep(Duration::from_millis(100)).await;
				consumer.set_publishing(true);
			}
		}
		let tries = log.revalidates();
		consumer.set_publishing(false);
		down.store(false, Ordering::Relaxed);
		kio::clock::sleep(Duration::from_secs(120)).await;
		assert_eq!(heard(&log).last(), Some(&Some(false)));
		tries
	};
	// 1 + 2 + 4 + 8 + 16 seconds of backoff, each up to a quarter off, cover either minute.
	let (steady, flapping) = (run(false).await, run(true).await);
	assert!((3..=8).contains(&steady), "{steady}");
	assert!((3..=8).contains(&flapping), "{flapping}");
}

/// A credential attached while the session publishes says so from its `attach`, which is not
/// asked again, and reports it on its own end.
#[tokio::test(start_paused = true)]
async fn an_attachment_carries_publishing() {
	let log = Log::default();
	let client = Client::with_transport(Script::new(log.clone(), |_| Some(Ok(distantly_rechecked()))));
	let owner = client.connect(request()).await.unwrap();
	owner.set_publishing(true);
	kio::clock::sleep(Duration::from_secs(1)).await;

	let attached = client.attach(&owner, replacement()).await.unwrap();
	attached.set_publishing(true);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(heard(&log), [None, Some(true), Some(true)]);
	assert!(matches!(log.events()[2], Event::Attach { .. }));

	let reported = attached.reported();
	drop(attached);
	reported.await;
	let end = log.0.read().last().cloned().unwrap();
	assert!(matches!(end.event, Event::End { auth: Some(_), .. }));
	assert_eq!(end.publishing, Some(true));
}

/// A server that never asked for re-checks may not answer one, as with a token good for one
/// connect, so only the `end` tells it.
#[tokio::test(start_paused = true)]
async fn publishing_leaves_a_grant_without_a_cadence_alone() {
	let log = Log::default();
	let script = Script::new(log.clone(), |request| match request.event {
		Event::Revalidate { .. } => Some(Err(Refusal::default().into())),
		_ => Some(Ok(grant(None, None))),
	});
	let consumer = script.connect().await.unwrap();
	consumer.set_publishing(true);
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert_eq!(log.revalidates(), 0);
	consumer.close("disconnected", Bytes::default());
	assert_eq!(log.end().await.publishing, Some(true));
}

/// A credential that ends with a re-check in flight reports the session as it stands once that
/// lands, so a server hearing `true` late still hears that the session stopped.
#[tokio::test(start_paused = true)]
async fn an_attachments_end_corrects_its_last_recheck() {
	let log = Log::default();
	let script = Script::new(log.clone(), |_| Some(Ok(distantly_rechecked())));
	let server = Gate::new(script, |event| matches!(event, Event::Revalidate { auth: Some(_) }));
	let owner = server.connect().await.unwrap();
	let attached = server.attach(&owner).await.unwrap();
	owner.set_publishing(true);
	attached.set_publishing(true);
	server.arrived.notified().await;

	let reported = attached.reported();
	attached.close("withdrawn", Bytes::default());
	kio::clock::sleep(Duration::from_secs(1)).await;
	owner.set_publishing(false);
	kio::clock::sleep(Duration::from_secs(1)).await;
	server.release.notify_one();
	reported.await;
	let requests = log.0.read();
	let [.., stopped, late, end] = requests.as_slice() else {
		unreachable!()
	};
	assert_eq!([stopped.publishing, late.publishing], [Some(false), Some(true)]);
	assert!(matches!(end.event, Event::End { auth: Some(_), .. }));
	assert_eq!(end.publishing, Some(false));
}
