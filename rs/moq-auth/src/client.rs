use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use kio::clock::Instant;
use moq_net::loopback;
use url::Url;

use crate::lease::{self, Due, DueTimers, Reason};
use crate::{Bytes, Error, Event, Grant, Refusal, Request, Token};

mod trace;
pub use trace::TraceContext;

/// Every request is bounded so a hung server refuses rather than parks the session.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How long a pooled connection is reused, well under the 30 seconds after which
/// `moq auth serve` closes an idle one, so no request races that close.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// The largest reply read from the auth server. Each one is held whole before it is
/// parsed, once per admission in flight, so the size bounds that memory; a grant
/// with thousands of patterns still fits.
const MAX_REPLY: usize = 1 << 20;

/// Drives an authorization lease against an auth server.
///
/// `connect` admits a session and hands back the [`lease::Consumer`] it holds; a task
/// behind it sends `revalidate` on the grant's cadence, applies each reply, revokes
/// when the server refuses, answers a grant it cannot read or accept, or the grant
/// expires, and sends `end` when the session closes.
pub struct Client<T = Http> {
	identity: Arc<()>,
	transport: Arc<T>,
}

impl<T> Clone for Client<T> {
	fn clone(&self) -> Self {
		Self {
			identity: self.identity.clone(),
			transport: self.transport.clone(),
		}
	}
}

/// Sends the client's authorization requests as JSON over HTTP.
#[derive(Clone)]
pub struct Http {
	http: reqwest::Client,
	url: Url,
	trace: Option<trace::Trace>,
}

impl Client<Http> {
	/// A client for the server at `url`.
	///
	/// `http://` is accepted for a loopback host only; `https://` presents `tls`, the
	/// caller's client identity and roots, or without it rind's TLS and the platform's
	/// roots; `unix://` speaks HTTP over the socket at the URL's path. Anything else is
	/// refused here rather than at the first session.
	pub fn new(url: Url, tls: Option<rustls::ClientConfig>) -> crate::Result<Self> {
		// No client-wide timeout: `connect` runs under its caller's deadline, and the
		// requests that run after the handshake are bounded one by one. Every request carries
		// a credential in its body, which a followed 307 or 308 would resend to wherever it
		// points, so a redirect is refused rather than followed. Nor does a request take a detour
		// through `HTTP_PROXY` and friends: the auth server is configured explicitly, and a
		// proxy would see the credential in plaintext on `http://` and could answer for the server.
		// `localhost` is pinned to loopback instead of resolved, since DNS could name another host.
		let builder = reqwest::Client::builder()
			.pool_idle_timeout(IDLE_TIMEOUT)
			.no_proxy()
			.resolve_to_addrs(loopback::NAME, &loopback::ADDRS)
			.redirect(reqwest::redirect::Policy::none());

		let (builder, url) = match url.scheme() {
			"http" => {
				if !loopback::contains(&url) {
					return Err(Error::InsecureUrl(redact(&url)));
				}
				(builder, url)
			}
			"https" => (builder, url),
			#[cfg(unix)]
			"unix" => {
				let path = url.to_file_path().map_err(|()| Error::InvalidUrl(redact(&url)))?;
				// The socket is the transport; the request target is the server's root.
				let target = Url::parse("http://localhost/").expect("a constant URL parses");
				(builder.unix_socket(path), target)
			}
			_ => return Err(Error::InvalidUrl(redact(&url))),
		};

		let tls = match tls {
			Some(tls) => tls,
			None => crate::crypto::tls()?,
		};

		Ok(Self::with_transport(Http {
			http: builder.use_preconfigured_tls(tls).build()?,
			url,
			trace: None,
		}))
	}

	/// Set the W3C trace headers for subsequent leases on this client clone.
	///
	/// Each header is limited to 512 bytes. A missing, invalid or repeated
	/// `traceparent` clears both. Invalid `tracestate` is dropped independently. The headers
	/// accompany each POST for the lease, outside the authorization JSON.
	pub fn set_trace_context(&mut self, context: Option<TraceContext>) {
		let trace = context.map(trace::Trace::from_context);
		if trace.is_some() || self.transport.trace.is_some() {
			Arc::make_mut(&mut self.transport).trace = trace;
		}
	}
}

impl<T: Server> Client<T> {
	/// Drive leases over a custom transport, shared by the client and all its leases.
	pub fn with_transport(transport: T) -> Self {
		Self {
			identity: Arc::new(()),
			transport: Arc::new(transport),
		}
	}

	/// Admit a session: send `connect`, validate the reply, and return the lease the
	/// session holds. The session reports its end and totals through [`lease::Consumer::close`]
	/// or drop; credential expiry alone never reports that the connection ended.
	///
	/// Waits on the server for as long as the caller does: the connection's handshake
	/// deadline is the bound, and dropping the future drops the request. Every later
	/// request for the session ([`attach`](Self::attach), revalidate, end) is bounded
	/// on its own, since nothing else bounds it.
	///
	/// The driver runs on the current Tokio runtime or on the active simulator
	/// with `test-support`. The simulator only supports in-process transports.
	/// Take [`reported`](lease::Consumer::reported) before closing the lease and await it after the close.
	pub async fn connect(&self, request: Request) -> crate::Result<lease::Consumer> {
		let context = Context::new(request.clone(), self.identity.clone());
		admit(self.transport.clone(), request, context).await
	}

	/// Verify `token`, presented in band on the session `connection` admitted, and report
	/// its own end when it closes.
	///
	/// The `attach` carries the connection's request with `token` as its credential and the
	/// dialed query unchanged. Refused for a lease this client did not [`connect`](Self::connect),
	/// another attachment, a connection admitted by its client certificate, or one that ended.
	///
	/// Like [`connect`](Self::connect), the end report needs the runtime alive after the lease drops.
	pub async fn attach(&self, connection: &lease::Consumer, token: Token) -> crate::Result<lease::Consumer> {
		let context = connection.context().ok_or(Error::Refused(Default::default()))?;
		let (context, request) = context.attach(token, &self.identity)?;
		admit(self.transport.clone(), request, context).await
	}
}

/// A credential's ownership of the connection it belongs to.
#[derive(Clone)]
pub(crate) struct Context {
	connection: Arc<Connection>,
	owner: bool,
	attachment: Option<(String, kio::Shared<Lifecycle>)>,
}

struct Connection {
	request: Request,
	issuer: Arc<()>,
	lifecycle: kio::Shared<Lifecycle>,
}

#[derive(Default)]
struct Lifecycle {
	ended: Option<Ended>,
	pending: usize,
	/// The owner's driver stopped, so its `end` was posted or never will be.
	reported: bool,
}

/// How a credential, or the connection, ended: what its `end` reports.
#[derive(Clone)]
struct Ended {
	reason: Reason,
	bytes: Bytes,
	at: Instant,
	/// The detail of the refusal that ended it [`Reason::Forbidden`].
	detail: Option<crate::refusal::Detail>,
}

impl Ended {
	fn new(reason: Reason, bytes: Bytes, detail: Option<crate::refusal::Detail>) -> Self {
		Self {
			detail: detail.filter(|_| reason == Reason::Forbidden),
			reason,
			bytes,
			at: Instant::now(),
		}
	}
}

/// End must follow every request an attached credential has in flight for this
/// connection id: its Connect, and each Revalidate until its driver stops.
struct Admission(Arc<Connection>);

/// Dropping a credential's driver releases [`Context::reported`] even if its end report failed.
struct Reporting(Context);

impl Drop for Reporting {
	fn drop(&mut self) {
		self.0.lifecycle().lock().reported = true;
	}
}

impl Drop for Admission {
	fn drop(&mut self) {
		self.0.lifecycle.lock().pending -= 1;
	}
}

impl std::fmt::Debug for Context {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Context")
			.field("owner", &self.owner)
			.finish_non_exhaustive()
	}
}

impl Context {
	fn new(mut request: Request, issuer: Arc<()>) -> Self {
		request.event = Event::Connect;
		Self {
			connection: Arc::new(Connection {
				request,
				issuer,
				lifecycle: Default::default(),
			}),
			owner: true,
			attachment: None,
		}
	}

	/// An attachment of `token` to this connection, with the request its events carry.
	fn attach(&self, token: Token, issuer: &Arc<()>) -> crate::Result<(Self, Request)> {
		if !self.owner || !Arc::ptr_eq(issuer, &self.connection.issuer) || self.connection.request.tls.is_some() {
			return Err(Error::Refused(Default::default()));
		}
		if self.connection.lifecycle.read().ended.is_some() {
			return Err(Error::Refused(Default::default()));
		}
		let mut request = self.connection.request.clone();
		request.token = Some(token);
		let context = Self {
			connection: self.connection.clone(),
			owner: false,
			attachment: Some((crate::request::random_id(), Default::default())),
		};
		Ok((context, request))
	}

	/// The attached credential's identity, `None` for the connection itself.
	fn auth(&self) -> Option<String> {
		self.attachment.as_ref().map(|(auth, _)| auth.clone())
	}

	fn admitting(&self) -> crate::Result<Option<Admission>> {
		if self.owner {
			return Ok(None);
		}
		let mut lifecycle = self.connection.lifecycle.lock();
		if lifecycle.ended.is_some() {
			return Err(Error::Refused(Default::default()));
		}
		lifecycle.pending += 1;
		Ok(Some(Admission(self.connection.clone())))
	}

	fn lifecycle(&self) -> &kio::Shared<Lifecycle> {
		match &self.attachment {
			Some((_, lifecycle)) => lifecycle,
			None => &self.connection.lifecycle,
		}
	}

	pub(crate) fn close(&self, reason: Reason, bytes: Bytes, detail: Option<crate::refusal::Detail>) {
		if self.owner {
			self.lifecycle()
				.lock()
				.ended
				.get_or_insert_with(|| Ended::new(reason, bytes, detail));
		}
	}

	/// Ready once this credential's end was reported, or its driver stopped.
	pub(crate) fn poll_reported(&self, waiter: &kio::Waiter) -> std::task::Poll<()> {
		self.lifecycle()
			.poll(waiter, |lifecycle| match lifecycle.reported {
				true => std::task::Poll::Ready(()),
				false => std::task::Poll::Pending,
			})
			.map(drop)
	}

	/// Resolve with the connection's end reason, for an attached credential only.
	async fn connection_ended(&self) -> Reason {
		if self.owner {
			return std::future::pending().await;
		}
		kio::wait(|waiter| {
			let lifecycle = std::task::ready!(self.connection.lifecycle.poll(waiter, |lifecycle| {
				if lifecycle.ended.is_some() {
					std::task::Poll::Ready(())
				} else {
					std::task::Poll::Pending
				}
			}));
			std::task::Poll::Ready(
				lifecycle
					.ended
					.as_ref()
					.expect("waited for connection end")
					.reason
					.clone(),
			)
		})
		.await
	}

	async fn end(&self) -> Ended {
		kio::wait(|waiter| {
			let lifecycle = std::task::ready!(self.lifecycle().poll(waiter, |ended| {
				if ended.ended.is_some() && ended.pending == 0 {
					std::task::Poll::Ready(())
				} else {
					std::task::Poll::Pending
				}
			}));
			std::task::Poll::Ready(lifecycle.ended.clone().expect("waited for credential end"))
		})
		.await
	}
}

/// A failed authorization exchange, classified by the transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Failure {
	/// The authorization server denied the request.
	#[error(transparent)]
	Refused(#[from] Refusal),
	/// The transport received a grant it could not decode.
	#[error("auth server answered an unreadable grant: {0}")]
	InvalidGrant(String),
	/// The server could not return a verdict. A revalidation can be retried.
	#[error("auth server unavailable: {0}")]
	Unavailable(String),
}

impl From<Failure> for Error {
	fn from(failure: Failure) -> Self {
		match failure {
			Failure::Refused(refusal) => Self::Refused(refusal),
			Failure::InvalidGrant(message) => Self::InvalidGrant(message),
			Failure::Unavailable(message) => Self::Unavailable(message),
		}
	}
}

/// Exchanges authorization events with a server. The client validates grants and manages lease timing.
pub trait Server: Send + Sync + 'static {
	/// Send a `connect`, `attach`, or `revalidate` and return the grant or a classified failure.
	/// The client retries an unavailable server during revalidation while the old grant stands.
	fn request(&self, request: &Request) -> impl Future<Output = Result<Grant, Failure>> + Send;

	/// Send the `end`.
	fn end(&self, request: &Request) -> impl Future<Output = crate::Result<()>> + Send;
}

impl Http {
	fn post(&self, request: &Request) -> reqwest::RequestBuilder {
		let mut post = self.http.post(self.url.clone()).json(request);
		if let Some(trace) = &self.trace {
			post = post.header("traceparent", &trace.parent);
			if let Some(state) = &trace.state {
				post = post.header("tracestate", state);
			}
		}
		post
	}
}

impl Server for Http {
	/// A 2xx carries the grant, a 401 or 403 refuses, and everything else, a redirect
	/// included, is an outage the caller decides about. So is a 401 with a `Basic` challenge,
	/// which rejects this client's own secret rather than the session's credential. A JSON refusal carries its reason and
	/// verified attribution; other bodies refuse without attribution, as `forbidden` on a 403
	/// and `refused` on a 401.
	async fn request(&self, request: &Request) -> Result<Grant, Failure> {
		let response = self.post(request).send().await.map_err(http_unavailable)?;
		let status = response.status();
		if status == reqwest::StatusCode::UNAUTHORIZED && challenges_basic(response.headers()) {
			return Err(Failure::Unavailable(format!(
				"auth server answered {status} with a Basic challenge; check the secret in the auth URL"
			)));
		}
		if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
			let body = reply(response).await.ok().flatten().unwrap_or_default();
			return Err(Failure::Refused(refused(status, &body)));
		}
		check(status)?;
		// A reply over the bound is as unreadable as one that does not parse: asking again gets the same.
		let Some(body) = reply(response).await? else {
			return Err(Failure::InvalidGrant(format!("reply exceeds {MAX_REPLY} bytes")));
		};
		serde_json::from_slice(&body).map_err(|err| Failure::InvalidGrant(err.to_string()))
	}

	async fn end(&self, request: &Request) -> crate::Result<()> {
		let response = self.post(request).send().await?;
		check(response.status()).map_err(Into::into)
	}
}

/// Whether any `WWW-Authenticate` challenge names the `Basic` scheme. A header may list several
/// challenges, separated by commas that also separate and appear quoted within their parameters.
fn challenges_basic(headers: &reqwest::header::HeaderMap) -> bool {
	headers.get_all(reqwest::header::WWW_AUTHENTICATE).iter().any(|value| {
		let (mut quoted, mut escaped) = (false, false);
		value
			.as_bytes()
			.split(|&byte| {
				match byte {
					_ if escaped => escaped = false,
					b'\\' if quoted => escaped = true,
					b'"' => quoted = !quoted,
					_ => {}
				}
				byte == b',' && !quoted
			})
			.filter_map(|item| item.trim_ascii().split(u8::is_ascii_whitespace).next())
			.any(|scheme| scheme.eq_ignore_ascii_case(b"Basic"))
	})
}

/// Read a 401 or 403 body: the whole refusal, else its reason alone when its attribution
/// does not parse, else the status, where a 403 knows the caller and a 401 does not.
fn refused(status: reqwest::StatusCode, body: &[u8]) -> Refusal {
	#[derive(serde::Deserialize)]
	struct Reasoned {
		reason: crate::refusal::Reason,
	}
	if let Ok(refusal) = serde_json::from_slice(body) {
		return refusal;
	}
	let reason = match serde_json::from_slice::<Reasoned>(body) {
		Ok(reasoned) => reasoned.reason,
		Err(_) if status == reqwest::StatusCode::FORBIDDEN => crate::refusal::Reason::Forbidden,
		Err(_) => crate::refusal::Reason::Refused,
	};
	Refusal {
		reason,
		..Default::default()
	}
}

fn http_unavailable(err: reqwest::Error) -> Failure {
	Failure::Unavailable(crate::error::message(err.without_url()))
}

/// Refuse anything but a 2xx, naming a redirect as one, since it is not followed.
fn check(status: reqwest::StatusCode) -> Result<(), Failure> {
	if status.is_redirection() {
		return Err(Failure::Unavailable(format!(
			"auth server answered {status}; redirects are not followed"
		)));
	}
	if !status.is_success() {
		return Err(Failure::Unavailable(format!("auth server answered {status}")));
	}
	Ok(())
}

/// Read a reply body of at most [`MAX_REPLY`] bytes, or `None` for a longer one, refused as it
/// arrives. A body that cannot be read at all is an error: an outage, unlike an oversized reply.
async fn reply(mut response: reqwest::Response) -> Result<Option<Vec<u8>>, Failure> {
	let mut body = Vec::new();
	while let Some(chunk) = response.chunk().await.map_err(http_unavailable)? {
		if body.len() + chunk.len() > MAX_REPLY {
			return Ok(None);
		}
		body.extend_from_slice(&chunk);
	}
	Ok(Some(body))
}

/// Admit a session through `server` and spawn the driver behind its lease.
///
/// The connection's own `connect` runs under the caller's deadline; an attached
/// credential arrives after the handshake, so its request is bounded here.
async fn admit<S: Server>(server: Arc<S>, mut request: Request, context: Context) -> crate::Result<lease::Consumer> {
	request.event = match context.auth() {
		Some(auth) => Event::Attach { auth },
		None => Event::Connect,
	};
	let admission = context.admitting()?;

	let grant = match context.owner {
		true => ask(server.as_ref(), &request).await?,
		false => bounded(ask(server.as_ref(), &request)).await?,
	};
	if context.connection.lifecycle.read().ended.is_some() {
		return Err(Error::Refused(Default::default()));
	}
	let (producer, mut consumer) = lease::Producer::new(grant);
	consumer.set_context(context.clone());

	let driver = Driver {
		_reporting: Reporting(context.clone()),
		context,
		_admission: admission,
		server,
		request,
		producer: Some(producer),
		started: Instant::now(),
	};
	// The driver must outlive the session to report its end.
	#[cfg(any(test, feature = "test-support"))]
	if kio::clock::sim::is_running() {
		drop(kio::clock::sim::spawn(driver.run()));
		return Ok(consumer);
	}
	tokio::spawn(driver.run());

	Ok(consumer)
}

/// One `connect` or `revalidate`: a valid grant admits, and one that fails
/// validation is that error.
async fn ask<S: Server>(server: &S, request: &Request) -> crate::Result<Grant> {
	let grant = server.request(request).await.inspect_err(|err| {
		if let Failure::InvalidGrant(err) = err {
			tracing::warn!(id = %request.id, %err, "auth server answered a grant this relay cannot read; refusing");
		}
	})?;
	grant.validate().map_err(|err| match err {
		// An empty grant is a refusal, not a malformed answer: the credential reaches nothing.
		Error::UselessGrant => Error::Refused(Refusal {
			reason: crate::refusal::Reason::Forbidden,
			..Default::default()
		}),
		other => other,
	})?;
	Ok(grant)
}

/// Finish a request that nothing else bounds within [`TIMEOUT`], or report the
/// server as unavailable, so a stalled server cannot pile up requests.
async fn bounded<T>(request: impl Future<Output = crate::Result<T>>) -> crate::Result<T> {
	kio::clock::timeout(TIMEOUT, request).await.unwrap_or_else(|_| {
		Err(Error::Unavailable(format!(
			"the auth server did not answer within {TIMEOUT:?}"
		)))
	})
}

/// `url` without its userinfo, query, or fragment, any of which may carry a credential.
fn redact(url: &Url) -> String {
	let mut url = url.clone();
	let _ = url.set_username("");
	let _ = url.set_password(None);
	url.set_query(None);
	url.set_fragment(None);
	url.to_string()
}

/// The task behind a lease: re-checks on cadence and reports the end.
struct Driver<S> {
	/// Dropped after the end report returns, or with the task.
	_reporting: Reporting,
	context: Context,
	/// Held by an attached credential's driver, so the connection's End waits for it.
	_admission: Option<Admission>,
	server: Arc<S>,
	request: Request,
	producer: Option<lease::Producer>,
	started: Instant,
}

impl<S: Server> Driver<S> {
	async fn run(mut self) {
		self.drive().await;
		let ended = self.context.end().await;

		let mut request = self.request.clone();
		request.detail = ended.detail;
		request.event = Event::End {
			auth: self.context.auth(),
			reason: ended.reason,
			duration: ended.at.saturating_duration_since(self.started),
			bytes: ended.bytes,
		};
		// The session is already gone; nothing to do with a failure but say so.
		if let Err(err) = bounded(self.server.end(&request)).await {
			tracing::warn!(id = %request.id, %err, "failed to report the session end");
		}
	}

	/// Re-check until the lease ends.
	async fn drive(&mut self) {
		let producer = self
			.producer
			.take()
			.expect("the driver owns the producer until it ends");
		// Keep an in-flight request alive while expiry or a push is observed.
		let mut inflight: Option<Pin<Box<dyn Future<Output = crate::Result<Grant>> + Send>>> = None;
		let mut pending = false;
		let mut timers = DueTimers::default();

		let ended = loop {
			let reply = async {
				match inflight.as_mut() {
					Some(request) => request.await,
					None => std::future::pending().await,
				}
			};
			tokio::select! {
				biased;
				ended = producer.closed() => break ended,
				// An attached credential ends with its connection.
				reason = self.context.connection_ended() => break producer.finish(reason, Bytes::default()),
				due = kio::wait(|waiter| producer.poll_due(waiter, &mut timers)) => match due {
					Due::Expired => break producer.finish(Reason::Expired, Bytes::default()),
					Due::Revalidate if inflight.is_some() => pending = true,
					Due::Revalidate => inflight = Some(self.post_revalidate()),
				},
				result = reply => {
					inflight = None;
					match result {
						Ok(fresh) => producer.update(fresh),
						Err(Error::Refused(refusal)) => break producer.finish_refused(refusal),
						Err(err) if err.is_final_grant() => {
							break producer.finish(Reason::Invalid, Bytes::default());
						},
						Err(err) => {
							let delay = producer.failed();
							tracing::warn!(id = %self.request.id, %err, ?delay, "auth revalidation failed; retrying");
						},
					}
					if pending {
						pending = false;
						producer.immediate();
						inflight = Some(self.post_revalidate());
					}
				},
			}
		};
		// An attachment reports its lease's verdict, even if its consumer closes later
		// with another reason. The connection owner reports the connection's own close.
		if !self.context.owner {
			self.context
				.lifecycle()
				.lock()
				.ended
				.get_or_insert_with(|| Ended::new(ended.0, ended.1, producer.detail()));
		}
		// Land an in-flight Revalidate before releasing the connection's End, so
		// End is the last request for this id however the lease ended.
		if let Some(request) = inflight {
			let _ = request.await;
		}
	}

	fn post_revalidate(&self) -> Pin<Box<dyn Future<Output = crate::Result<Grant>> + Send>> {
		let server = self.server.clone();
		let mut request = self.request.clone();
		request.event = Event::Revalidate {
			auth: self.context.auth(),
		};
		Box::pin(async move { bounded(ask(server.as_ref(), &request)).await })
	}
}

#[cfg(test)]
mod tests {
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

	#[tokio::test]
	async fn connect_admits_and_end_follows_the_close() {
		let log = Log::default();
		let server = server(log.clone(), |_| Json(grant(None, None)).into_response()).await;

		let consumer = client(&server).connect(request()).await.unwrap();
		assert_eq!(consumer.grant().publish.path, prefixes(&[""]));
		assert_eq!(log.events(), [Event::Connect]);

		consumer.close("disconnected", Bytes { sent: 7, received: 11 });

		let end = log.end().await;
		assert_eq!(end.id, "0123");
		match end.event {
			Event::End { reason, bytes, .. } => {
				assert_eq!(reason, Reason::Session("disconnected".into()));
				assert_eq!(bytes, Bytes { sent: 7, received: 11 });
			}
			other => panic!("expected an end, got {other:?}"),
		}
	}

	/// A closed lease is reported only once its `end` POST returns, so a caller
	/// exiting on it never drops the decider's last word.
	#[tokio::test(start_paused = true)]
	async fn reported_waits_for_the_end_post() {
		struct HeldEnd {
			script: Script,
			release: Arc<tokio::sync::Semaphore>,
		}
		impl Server for HeldEnd {
			async fn request(&self, request: &Request) -> Result<Grant, Failure> {
				self.script.request(request).await
			}
			async fn end(&self, request: &Request) -> crate::Result<()> {
				self.script.end(request).await?;
				drop(self.release.acquire().await);
				Ok(())
			}
		}
		let log = Log::default();
		let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
		let release = Arc::new(tokio::sync::Semaphore::new(0));
		let client = Client::with_transport(HeldEnd {
			script,
			release: release.clone(),
		});
		let owner = client.clone().connect(request()).await.unwrap();
		let mut reported = std::pin::pin!(owner.reported());
		tokio::task::yield_now().await;
		assert!(pending(reported.as_mut()), "reported while still open");

		owner.close(Reason::Shutdown, Bytes::default());
		log.end().await;
		assert!(pending(reported.as_mut()), "reported before the end POST returned");
		release.add_permits(1);
		reported.await;
	}

	/// An `end` POST that fails still releases a caller waiting on the report.
	#[tokio::test(start_paused = true)]
	async fn a_failed_end_post_is_still_reported() {
		#[derive(Clone)]
		struct FailedEnd(Script);
		impl Server for FailedEnd {
			async fn request(&self, request: &Request) -> Result<Grant, Failure> {
				self.0.request(request).await
			}
			async fn end(&self, _: &Request) -> crate::Result<()> {
				Err(Error::Unavailable("down".into()))
			}
		}
		let script = Script::new(Log::default(), |_| Some(Ok(grant(None, None))));
		let owner = admit(
			Arc::new(FailedEnd(script.clone())),
			request(),
			Context::new(request(), script.identity.clone()),
		)
		.await
		.unwrap();
		let reported = owner.reported();
		owner.close("done", Bytes::default());
		reported.await;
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

	#[tokio::test(start_paused = true)]
	async fn session_duration_uses_the_lease_clock() {
		let log = Log::default();
		let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
		let consumer = script.connect().await.unwrap();
		tokio::time::advance(Duration::from_secs(60)).await;
		consumer.close("done", Bytes::default());
		match log.end().await.event {
			Event::End { duration, .. } => assert_eq!(duration, Duration::from_secs(60)),
			other => panic!("expected connection end, got {other:?}"),
		}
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

	/// `connect` waits as long as its caller does, so a server answering past the
	/// fixed bound still admits the session. An attached credential arrives after the
	/// handshake, which nothing else bounds, so it keeps the bound.
	#[tokio::test(start_paused = true)]
	async fn connect_waits_for_a_slow_server_but_attach_does_not() {
		#[derive(Clone)]
		struct Slow(Script);
		impl Server for Slow {
			async fn request(&self, request: &Request) -> Result<Grant, Failure> {
				kio::clock::sleep(TIMEOUT + Duration::from_secs(1)).await;
				self.0.request(request).await
			}
			async fn end(&self, request: &Request) -> crate::Result<()> {
				self.0.end(request).await
			}
		}
		let script = Script::new(Log::default(), |_| Some(Ok(grant(None, None))));
		let server = Arc::new(Slow(script.clone()));

		let start = kio::clock::now();
		let owner = match admit(
			server.clone(),
			request(),
			Context::new(request(), script.identity.clone()),
		)
		.await
		{
			Ok(owner) => owner,
			Err(err) => panic!("connect gave up on a slow server: {err}"),
		};
		assert_eq!(start.elapsed(), TIMEOUT + Duration::from_secs(1));

		let (context, attached) = owner
			.context()
			.unwrap()
			.attach(replacement(), &script.identity)
			.unwrap();
		let start = kio::clock::now();
		let Err(err) = admit(server, attached, context).await else {
			panic!("an attached credential waited past its bound");
		};
		assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
		assert_eq!(start.elapsed(), TIMEOUT);
	}

	#[tokio::test]
	async fn a_withdrawn_attachment_lands_its_revalidate_before_end() {
		#[derive(Clone)]
		struct HeldRevalidate {
			script: Script,
			arrived: Arc<tokio::sync::Notify>,
			release: Arc<tokio::sync::Notify>,
		}
		impl Server for HeldRevalidate {
			async fn request(&self, request: &Request) -> Result<Grant, Failure> {
				if matches!(request.event, Event::Revalidate { .. }) {
					self.arrived.notify_one();
					self.release.notified().await;
				}
				self.script.request(request).await
			}
			async fn end(&self, request: &Request) -> crate::Result<()> {
				self.script.end(request).await
			}
		}
		let log = Log::default();
		let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
		let owner = script.connect().await.unwrap();
		let server = Arc::new(HeldRevalidate {
			script: script.clone(),
			arrived: Arc::default(),
			release: Arc::default(),
		});
		let (context, request) = owner
			.context()
			.unwrap()
			.attach(replacement(), &script.identity)
			.unwrap();
		let attached = admit(server.clone(), request, context).await.unwrap();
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

	#[tokio::test]
	async fn connection_end_waits_for_an_attachment_already_being_verified() {
		#[derive(Clone)]
		struct HeldPost {
			script: Script,
			arrived: Arc<tokio::sync::Notify>,
			release: Arc<tokio::sync::Notify>,
		}
		impl Server for HeldPost {
			async fn request(&self, request: &Request) -> Result<Grant, Failure> {
				self.arrived.notify_one();
				self.release.notified().await;
				self.script.request(request).await
			}
			async fn end(&self, request: &Request) -> crate::Result<()> {
				self.script.end(request).await
			}
		}
		let log = Log::default();
		let script = Script::new(log.clone(), |_| Some(Ok(grant(None, None))));
		let owner = script.connect().await.unwrap();
		let server = Arc::new(HeldPost {
			script: script.clone(),
			arrived: Arc::default(),
			release: Arc::default(),
		});
		let (context, request) = owner
			.context()
			.unwrap()
			.attach(replacement(), &script.identity)
			.unwrap();
		let pending = tokio::spawn(admit(server.clone(), request, context));
		server.arrived.notified().await;
		owner.close(Reason::Shutdown, Bytes::default());
		tokio::task::yield_now().await;
		assert_eq!(
			log.events(),
			[Event::Connect],
			"end overtook an in-flight connect for the same id"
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
	async fn a_bare_drop_ends_as_dropped() {
		let log = Log::default();
		let server = server(log.clone(), |_| Json(grant(None, None)).into_response()).await;

		let consumer = client(&server).connect(request()).await.unwrap();
		drop(consumer);

		match log.end().await.event {
			Event::End {
				reason: Reason::Dropped,
				bytes,
				..
			} => assert_eq!(bytes, Bytes::default()),
			other => panic!("expected a dropped end, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn refusals_and_outages_refuse_at_connect() {
		for status in [401, 403, 400, 404, 408, 429, 500, 503] {
			let server = server(Log::default(), move |_| self::status(status)).await;
			let err = client(&server).connect(request()).await.unwrap_err();
			match status {
				401 => assert!(
					matches!(&err, Error::Refused(r) if r.reason == crate::refusal::Reason::Refused),
					"{status}: {err}"
				),
				403 => assert!(
					matches!(&err, Error::Refused(r) if r.reason == crate::refusal::Reason::Forbidden),
					"{status}: {err}"
				),
				_ => assert!(matches!(err, Error::Unavailable(_)), "{status}: {err}"),
			}
		}

		// A grant the relay cannot read is the server's fault and final, not an outage.
		for body in ["nope", r#"{"publish":[""],"publish_rate":8000}"#] {
			let unreadable = server(Log::default(), move |_| body.into_response()).await;
			let err = client(&unreadable).connect(request()).await.unwrap_err();
			assert!(matches!(err, Error::InvalidGrant(_)), "{body}: {err}");
		}

		let nothing = server(Log::default(), |_| Json(Grant::default()).into_response()).await;
		let err = client(&nothing).connect(request()).await.unwrap_err();
		assert!(
			matches!(&err, Error::Refused(r) if r.reason == crate::refusal::Reason::Forbidden),
			"{err}"
		);
	}

	/// A 401 rejects the relay's own secret only when it carries a `Basic` challenge.
	#[tokio::test]
	async fn only_a_basic_challenge_makes_a_401_an_outage() {
		for (challenges, outage) in [
			(&["Basic"][..], true),
			(&["basic"], true),
			(&[r#"Basic realm="auth""#], true),
			(
				&[r#"Bearer realm="a, b", error="invalid_token", BASIC realm="auth""#],
				true,
			),
			(&["Bearer", "Basic"], true),
			(&[], false),
			(&["Bearer"], false),
			(&["Basically"], false),
			(&[r#"Bearer realm="a, Basic b""#], false),
			(&[r#"Bearer realm="a\", Basic b""#], false),
		] {
			// A refusal in the body does not outweigh the challenge.
			let server = server(Log::default(), move |_| {
				let mut response = (StatusCode::UNAUTHORIZED, Json(Refusal::default())).into_response();
				for challenge in challenges {
					response
						.headers_mut()
						.append(header::WWW_AUTHENTICATE, HeaderValue::from_static(challenge));
				}
				response
			})
			.await;
			let err = client(&server).connect(request()).await.unwrap_err();
			match outage {
				true => assert!(matches!(err, Error::Unavailable(_)), "{challenges:?}: {err}"),
				false => assert!(matches!(err, Error::Refused(_)), "{challenges:?}: {err}"),
			}
		}
	}

	/// A reply of exactly `MAX_REPLY` bytes admits; one byte more is an unreadable grant, or a
	/// plain refusal on a 403, never read whole.
	#[tokio::test]
	async fn replies_are_bounded() {
		let padded = |status: StatusCode, body: &str, len: usize| {
			// JSON allows trailing whitespace, so the padded reply still parses.
			let body = format!("{body}{}", " ".repeat(len - body.len()));
			(status, body).into_response()
		};
		let grant = serde_json::to_string(&grant(None, None)).unwrap();
		let refusal = r#"{"reason":"expired","root":"tenant"}"#;

		let fits = server(Log::default(), {
			let grant = grant.clone();
			move |_| padded(StatusCode::OK, &grant, MAX_REPLY)
		})
		.await;
		client(&fits)
			.connect(request())
			.await
			.expect("a reply at the bound admits");

		let over = server(Log::default(), move |_| padded(StatusCode::OK, &grant, MAX_REPLY + 1)).await;
		let err = client(&over).connect(request()).await.unwrap_err();
		assert!(
			matches!(&err, Error::InvalidGrant(message) if message.contains("exceeds")),
			"{err}"
		);

		let refused = server(Log::default(), move |_| {
			padded(StatusCode::FORBIDDEN, refusal, MAX_REPLY + 1)
		})
		.await;
		let Error::Refused(actual) = client(&refused).connect(request()).await.unwrap_err() else {
			panic!("expected refusal")
		};
		let forbidden = crate::Refusal {
			reason: crate::refusal::Reason::Forbidden,
			..Default::default()
		};
		assert_eq!(actual, forbidden);
	}

	#[tokio::test]
	async fn typed_refusal_preserves_reason_root_tier_and_detail() {
		use crate::refusal::Reason;
		for reason in [
			Reason::Refused,
			Reason::Forbidden,
			Reason::Expired,
			Reason::Malformed,
			Reason::Limit,
		] {
			for root in [None, Some("tenant")] {
				for (tier, detail) in [(None, None), (Some("edge"), Some("plan-limit"))] {
					let expected = crate::Refusal {
						reason,
						root: root.map(str::to_owned),
						tier: tier.map(str::to_owned),
						detail: detail.map(|detail| crate::refusal::Detail::new(detail).unwrap()),
					};
					let body = expected.clone();
					let server = server(Log::default(), move |_| {
						(StatusCode::FORBIDDEN, Json(&body)).into_response()
					})
					.await;
					let Error::Refused(actual) = client(&server).connect(request()).await.unwrap_err() else {
						panic!("expected typed refusal")
					};
					assert_eq!(actual, expected);
				}
			}
		}
	}

	#[tokio::test]
	async fn legacy_and_future_refusals_are_bounded() {
		for (status, reason) in [
			(StatusCode::UNAUTHORIZED, crate::refusal::Reason::Refused),
			(StatusCode::FORBIDDEN, crate::refusal::Reason::Forbidden),
		] {
			let server = server(Log::default(), move |_| (status, "legacy refusal").into_response()).await;
			let Error::Refused(actual) = client(&server).connect(request()).await.unwrap_err() else {
				panic!("expected refusal")
			};
			let expected = crate::Refusal {
				reason,
				..Default::default()
			};
			assert_eq!(actual, expected, "{status}");
		}
		// Attribution that does not parse drops, keeping the explicit reason over the status.
		let unattributed = server(Log::default(), |_| {
			let refusal = serde_json::json!({"reason":"refused","tier":"a\"b"});
			(StatusCode::FORBIDDEN, Json(refusal)).into_response()
		})
		.await;
		let Error::Refused(actual) = client(&unattributed).connect(request()).await.unwrap_err() else {
			panic!("expected refusal")
		};
		assert_eq!(actual, crate::Refusal::default());
		let server = server(Log::default(), |_| {
			let refusal = serde_json::json!({"reason":"future","root":"tenant","tier":"edge"});
			(StatusCode::FORBIDDEN, Json(refusal)).into_response()
		})
		.await;
		let Error::Refused(actual) = client(&server).connect(request()).await.unwrap_err() else {
			panic!("expected refusal")
		};
		assert_eq!(actual.reason, crate::refusal::Reason::Refused);
		assert_eq!(actual.root.as_deref(), Some("tenant"));
		assert_eq!(actual.tier.as_deref(), Some("edge"));
	}

	#[tokio::test]
	async fn expired_refusal_ends_a_rechecked_lease_as_expired() {
		tokio::time::pause();
		let server = Script::new(Log::default(), |request| {
			Some(match request.event {
				Event::Connect | Event::Attach { .. } => {
					Ok(grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(1))))
				}
				_ => Err(crate::Refusal {
					reason: crate::refusal::Reason::Expired,
					..Default::default()
				}
				.into()),
			})
		});
		let lease = server.connect().await.unwrap();
		assert_eq!(lease.closed().await, Reason::Expired);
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
		let mut consumer = client.connect(request()).await.unwrap();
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

	/// A refusal ends the lease with its reason, and an empty grant is forbidden: the
	/// credential still verifies but reaches nothing.
	#[tokio::test(start_paused = true)]
	async fn a_refusal_on_recheck_revokes() {
		type Answer = fn() -> Result<Grant, Failure>;
		let forbidden = || {
			Err(Failure::Refused(Refusal {
				reason: crate::refusal::Reason::Forbidden,
				..Default::default()
			}))
		};
		let refusals: [(Answer, Reason); 3] = [
			(|| Err(Failure::Refused(Default::default())), Reason::Refused),
			(forbidden, Reason::Forbidden),
			(|| Ok(Grant::default()), Reason::Forbidden),
		];
		for (refuse, expected) in refusals {
			let script = Script::new(Log::default(), move |request| {
				Some(match request.event {
					Event::Connect | Event::Attach { .. } => {
						Ok(grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(1))))
					}
					_ => refuse(),
				})
			});

			let consumer = script.connect().await.unwrap();
			let reason = kio::clock::timeout(Duration::from_secs(3), consumer.closed())
				.await
				.expect("revoked within the cadence");
			assert_eq!(reason, expected);
		}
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
			assert_eq!(log.end().await.detail, expected, "{reason}");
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
		assert_eq!(end.detail, Some(detail));
	}

	#[tokio::test(start_paused = true)]
	async fn an_invalid_grant_on_recheck_revokes() {
		let replies: [fn() -> Result<Grant, Failure>; 2] = [
			|| Ok(grant(None, Some(Duration::from_secs(1)))),
			|| serde_json::from_str("{").map_err(|err| Failure::InvalidGrant(err.to_string())),
		];
		for revalidate in replies {
			let server = Script::new(Log::default(), move |request| {
				Some(match request.event {
					Event::Connect | Event::Attach { .. } => {
						Ok(grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(1))))
					}
					_ => revalidate(),
				})
			});
			let client = Client::with_transport(server);
			let consumer = client.connect(request()).await.unwrap();
			let reason = kio::clock::timeout(Duration::from_secs(3), consumer.closed())
				.await
				.expect("revoked within the cadence");
			assert_eq!(reason, Reason::Invalid);
		}
	}

	#[tokio::test]
	async fn an_expired_grant_is_refused() {
		tokio::time::pause();
		let mut grant = Grant::new(prefixes(&[""]), Prefixes::new());
		grant.expires = Some(kio::clock::wall() - Duration::from_secs(1));
		let script = Script::new(Log::default(), move |_| Some(Ok(grant.clone())));
		assert!(matches!(script.connect().await, Err(Error::GrantExpired)));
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

	#[tokio::test]
	async fn expiry_fires_while_a_recheck_is_stalled() {
		tokio::time::pause();
		let script = Script::new(Log::default(), |request| match request.event {
			Event::Connect | Event::Attach { .. } => {
				Some(Ok(grant(Some(Duration::from_secs(3)), Some(Duration::from_secs(1)))))
			}
			_ => None,
		});
		let consumer = script.connect().await.unwrap();

		let reason = kio::clock::timeout(Duration::from_secs(5), consumer.closed())
			.await
			.expect("expired while the re-check was in flight");
		assert_eq!(reason, Reason::Expired);
	}

	#[tokio::test(start_paused = true)]
	async fn a_close_is_reported_while_a_recheck_is_stalled() {
		let log = Log::default();
		let script = Script::new(log.clone(), |request| match request.event {
			Event::Connect | Event::Attach { .. } => {
				Some(Ok(grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(1)))))
			}
			_ => None,
		});

		let consumer = script.connect().await.unwrap();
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
		assert!(Client::new("http://127.0.0.1:4440/".parse().unwrap(), None).is_ok());
		assert!(Client::new("http://localhost:4440/".parse().unwrap(), None).is_ok());
		assert!(Client::new("http://[::1]:4440/".parse().unwrap(), None).is_ok());
		assert!(matches!(
			Client::new("http://auth.example/".parse().unwrap(), None),
			Err(Error::InsecureUrl(_))
		));
		assert!(Client::new("https://auth.example/".parse().unwrap(), None).is_ok());
		assert!(matches!(
			Client::new("ftp://auth.example/".parse().unwrap(), None),
			Err(Error::InvalidUrl(_))
		));
		#[cfg(unix)]
		assert!(Client::new("unix:///run/moq-auth.sock".parse().unwrap(), None).is_ok());

		// The refused URL is reported, minus anything that may carry a credential.
		for url in [
			"http://user:pass@auth.example/?jwt=secret#frag",
			"ftp://user:pass@auth.example/?jwt=secret#frag",
		] {
			let err = Client::new(url.parse().unwrap(), None).err().expect("refused");
			let printed = format!("{err} {err:?}");
			assert!(printed.contains("auth.example/"), "{printed}");
			for secret in ["jwt", "secret", "user", "pass", "frag"] {
				assert!(!printed.contains(secret), "error leaked {secret}: {printed}");
			}
		}
	}

	/// Backoff leaves the driver in this same state (nothing in flight, a timer armed),
	/// so this covers a nudge during backoff too.
	#[tokio::test]
	async fn a_nudge_while_idle_posts_at_once() {
		// A real HTTP server, so this runs on the wall clock.
		kio::clock::host_time();
		let log = Log::default();
		let server = server(log.clone(), |_| {
			Json(grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(3600)))).into_response()
		})
		.await;

		let consumer = client(&server).connect(request()).await.unwrap();
		assert_eq!(log.events(), [Event::Connect]);
		consumer.revalidate();
		kio::clock::timeout(
			Duration::from_secs(2),
			log.until(|log| log.iter().any(|r| matches!(r.event, Event::Revalidate { .. }))),
		)
		.await
		.expect("a nudge while idle POSTs at once");
	}

	#[tokio::test]
	async fn a_nudge_during_inflight_posts_once_more_when_the_reply_lands() {
		// A real HTTP server, so this runs on the wall clock.
		kio::clock::host_time();
		let log = Log::default();
		// Holds each re-check's reply until the test releases it.
		let release = Arc::new(tokio::sync::Semaphore::new(0));
		let handle = {
			let (log, release) = (log.clone(), release.clone());
			async move |Json(request): Json<Request>| {
				let revalidate = matches!(request.event, Event::Revalidate { .. });
				log.0.lock().push(request);
				if revalidate {
					release.acquire().await.unwrap().forget();
				}
				Json(grant(Some(Duration::from_secs(3600)), Some(Duration::from_secs(3600))))
			}
		};
		let server = serve(Router::new().route("/", post(handle))).await;

		let consumer = client(&server).connect(request()).await.unwrap();
		consumer.revalidate();
		kio::clock::timeout(
			Duration::from_secs(2),
			log.until(|log| log.iter().any(|r| matches!(r.event, Event::Revalidate { .. }))),
		)
		.await
		.expect("the first re-check is in flight");

		consumer.revalidate();
		consumer.revalidate();
		release.add_permits(2);
		// `changed` jumps to the latest grant epoch, so two replies can arrive as one
		// observation. The request log does not coalesce.
		kio::clock::timeout(
			Duration::from_secs(3),
			log.until(|log| {
				log.iter()
					.filter(|r| matches!(r.event, Event::Revalidate { .. }))
					.count() >= 2
			}),
		)
		.await
		.expect("the in-flight nudge POSTs once more when the reply lands");
		consumer.close("disconnected", Bytes::default());
		log.end().await;
		assert_eq!(
			log.revalidates(),
			2,
			"a burst during an in-flight re-check is one extra POST"
		);
	}
}
