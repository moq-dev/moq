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
		// scan:allow(reqwest-client): connect runs under its caller's deadline and every later request has its own deadline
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
	/// with `_test`. The simulator only supports in-process transports.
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
	/// Whether the session publishes, on the connection's own. Every credential's `end` reports
	/// it, however long ago its lease ended.
	publishing: Option<bool>,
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
		request.publishing = self.publishing();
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

	/// Tell the connection whether its session publishes.
	pub(crate) fn set_publishing(&self, publishing: bool) {
		self.connection.lifecycle.lock().publishing = Some(publishing);
	}

	/// Whether the connection's session publishes, absent until it first does.
	fn publishing(&self) -> Option<bool> {
		self.connection.lifecycle.read().publishing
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
	let (producer, mut consumer) = lease::Producer::admitted(grant, request.publishing);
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
	#[cfg(any(test, feature = "_test"))]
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
		// As the session stands now rather than when this ended: a re-check landed since may
		// have told the server otherwise, with no later one to correct it.
		request.publishing = self.context.publishing();
		request.event = Event::End {
			auth: self.context.auth(),
			reason: ended.reason,
			duration: ended.at.saturating_duration_since(self.started),
			bytes: ended.bytes,
			detail: ended.detail,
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
			// A session that starts or stops publishing is asked about only once the last answer
			// is applied, so one flapping has one request in flight, and the verdict that stands
			// is on what it did last. A failed re-check's retry carries the change instead, so
			// flapping never outruns the backoff.
			let idle = inflight.is_none() && !producer.failing();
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
					Due::Revalidate => inflight = Some(self.post_revalidate(&producer)),
				},
				() = kio::wait(|waiter| producer.poll_unheard(waiter)), if idle => {
					inflight = Some(self.post_revalidate(&producer));
				},
				result = reply => {
					inflight = None;
					match result {
						Ok(fresh) => {
							// A lease that ended first breaks the loop on `closed`.
							let _ = producer.update(fresh);
						},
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
						inflight = Some(self.post_revalidate(&producer));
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

	fn post_revalidate(
		&self,
		producer: &lease::Producer,
	) -> Pin<Box<dyn Future<Output = crate::Result<Grant>> + Send>> {
		let server = self.server.clone();
		let mut request = self.request.clone();
		request.publishing = producer.hear();
		request.event = Event::Revalidate {
			auth: self.context.auth(),
		};
		Box::pin(async move { bounded(ask(server.as_ref(), &request)).await })
	}
}

#[cfg(test)]
mod tests;
