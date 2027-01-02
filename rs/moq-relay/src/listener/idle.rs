//! Bounds what a client can hold open without making progress for the listener's timeout,
//! regardless of PINGs:
//!
//! - a connection with no complete request in flight, or whose socket takes no more bytes, is
//!   closed,
//! - a handler reading a request body that sends nothing has the read fail, and
//! - an HTTP/2 stream whose response stops being taken is reset, leaving the connection's other
//!   streams alone.
//!
//! A handler that is still working, or a body it has not produced yet, is never the client's
//! fault and has no deadline here. The deadlines end when the stream is handed to another
//! protocol with [`Io::into_inner`].

use axum::{
	body::Body,
	http::{HeaderValue, Request, Response, StatusCode, Version, header},
};
use axum_server::accept::Accept;
use bytes::Bytes;
use futures_util::{future::BoxFuture, task::AtomicWaker};
use http_body::{Body as _, Frame, SizeHint};
use hyper_util::server::conn::auto;
use kio::clock::{Instant, Sleep};
use std::{
	io,
	pin::Pin,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	task::{Context, Poll, ready},
	time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tower_service::Service;

use crate::shutdown::{Observer, ServingHttp};

/// A connection's accept guard, handed off once to a WebSocket upgrade.
///
/// Until then the connection also counts as an HTTP response, so the final stats wait for a
/// first request still arriving: its own count starts before this ends.
#[derive(Clone)]
pub(crate) struct Admission(Arc<Mutex<Option<Arriving>>>);

struct Arriving {
	active: moq_tokio::server::Admitted,
	_serving: Option<ServingHttp>,
}

impl Admission {
	pub(crate) fn new(active: moq_tokio::server::Admitted, serving: Option<ServingHttp>) -> Self {
		Self(Arc::new(Mutex::new(Some(Arriving {
			active,
			_serving: serving,
		}))))
	}

	pub(crate) fn take(&self) -> Option<moq_tokio::server::Admitted> {
		let taken = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
		taken.map(|arriving| arriving.active)
	}
}

/// A response extension kept until the client has taken the whole response, which its body does
/// not outlive.
#[derive(Clone)]
pub(crate) struct UntilSent(#[expect(dead_code, reason = "held only to drop it")] Arc<dyn std::any::Any + Send + Sync>);

impl UntilSent {
	pub(crate) fn new(held: impl Send + Sync + 'static) -> Self {
		Self(Arc::new(held))
	}
}

#[derive(Clone)]
pub(crate) struct Acceptor<A> {
	pub inner: A,
	pub timeout: Option<Duration>,
	/// The drain that waits for each response.
	pub shutdown: Option<Observer>,
}

impl<I, S, A> Accept<I, S> for Acceptor<A>
where
	A: Accept<I, S>,
	A::Future: Send + 'static,
	A::Stream: Send + 'static,
	A::Service: Send + 'static,
{
	type Stream = Io<A::Stream>;
	type Service = Requests<A::Service>;
	type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;
	fn accept(&self, stream: I, service: S) -> Self::Future {
		let accepted = self.inner.accept(stream, service);
		let timeout = self.timeout;
		let shutdown = self.shutdown.clone();
		// The clock starts at accept, so a peer that stalls the inner (TLS) handshake
		// is bounded by the same deadline as one that stalls its first request.
		let since = Instant::now();
		Box::pin(async move {
			let (inner, service) = match timeout.and_then(|timeout| since.checked_add(timeout)) {
				Some(deadline) => kio::clock::timeout_at(deadline, accepted)
					.await
					.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "HTTP connection idle deadline"))??,
				None => accepted.await?,
			};
			// The connection is polled before shutdown. Only an actual HTTP byte
			// starts a request, even if TLS completed during the drain.
			let state = Arc::new(State {
				timeout,
				shutdown,
				activity: Mutex::new(Activity {
					active: 0,
					since,
					http1: false,
					http2_started: false,
					reading: false,
					buffered: false,
					body_left: Some(0),
					unflushed: None,
					unsent: Vec::new(),
				}),
				wake: AtomicWaker::new(),
				changed: Default::default(),
			});
			let timer = Box::pin(kio::clock::sleep(Duration::ZERO));
			Ok((
				Io {
					inner,
					state: state.clone(),
					timer,
					armed: None,
					blocked: None,
				},
				Requests { inner: service, state },
			))
		})
	}
}

struct Activity {
	/// Requests whose response is not finished.
	active: usize,
	/// When `active` last reached zero, or an HTTP/1 client last took bytes.
	since: Instant,
	/// Every byte written to an HTTP/1 connection belongs to a response, where HTTP/2 also
	/// writes PINGs, so only there does a write count as progress.
	http1: bool,
	/// Whether HTTP/2 has completed a request on this connection.
	http2_started: bool,
	/// An HTTP/1 request is still awaiting dispatch.
	reading: bool,
	/// Hyper read bytes and has not yet asked the socket for more. At body EOF
	/// this distinguishes a buffered pipelined head from an empty read buffer.
	buffered: bool,
	/// Bytes left to read from a fixed-length body. Hyper reports the end
	/// of a chunked body (None) through RequestBody instead.
	body_left: Option<u64>,
	/// Holds the drain for an HTTP/1 response hyper has taken all of, until the socket has too.
	unflushed: Option<ServingHttp>,
	/// What HTTP/1 responses hyper has taken all of keep until the socket has too, pipelined
	/// ones included.
	unsent: Vec<UntilSent>,
}
struct State {
	timeout: Option<Duration>,
	shutdown: Option<Observer>,
	activity: Mutex<Activity>,
	wake: AtomicWaker,
	/// A request started or finished.
	changed: tokio::sync::Notify,
}

impl State {
	fn lock(&self) -> MutexGuard<'_, Activity> {
		self.activity.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Register before the check so a final completion between checking
	/// activity and parking cannot strand the drain.
	async fn wait_until(&self, mut ready: impl FnMut() -> bool) {
		loop {
			let mut changed = std::pin::pin!(self.changed.notified());
			changed.as_mut().enable();
			if ready() {
				return;
			}
			changed.await;
		}
	}

	/// When the connection has gone the whole timeout without progress, given how long its
	/// socket has been `blocked`.
	fn deadline(&self, blocked: Option<Instant>) -> Option<Instant> {
		let timeout = self.timeout?;
		let activity = self.lock();
		let idle = (activity.active == 0).then_some(activity.since);
		drop(activity);
		[idle, blocked].into_iter().flatten().min()?.checked_add(timeout)
	}
}

struct Active {
	state: Arc<State>,
	serving: Option<ServingHttp>,
	/// What the response keeps until it is sent.
	held: Option<UntilSent>,
}
impl Active {
	fn new(state: Arc<State>, version: Version) -> Self {
		let mut activity = state.lock();
		activity.active += 1;
		activity.http1 = version < Version::HTTP_2;
		activity.http2_started |= version == Version::HTTP_2;
		activity.reading = false;
		activity.body_left = Some(0);
		drop(activity);
		state.wake.wake();
		state.changed.notify_waiters();
		let serving = state.shutdown.as_ref().map(Observer::serve_http);
		Self {
			state,
			serving,
			held: None,
		}
	}
}
impl Drop for Active {
	fn drop(&mut self) {
		let mut activity = self.state.lock();
		activity.active -= 1;
		if activity.active == 0 {
			activity.since = Instant::now();
		}
		if activity.http1 {
			// Hyper may still drain a rejected request body after sending the response.
			activity.unflushed = self.serving.take();
			activity.unsent.extend(self.held.take());
		}
		drop(activity);
		self.state.wake.wake();
		self.state.changed.notify_waiters();
	}
}

#[derive(Clone)]
pub(crate) struct Requests<S> {
	inner: S,
	state: Arc<State>,
}
impl<S, B> Service<Request<B>> for Requests<S>
where
	B: http_body::Body + Unpin,
	S: Service<Request<RequestBody<B>>, Response = Response<Body>>,
	S::Future: Send + 'static,
	S::Error: 'static,
{
	type Response = Response<Body>;
	type Error = S::Error;
	type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;
	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}
	fn call(&mut self, request: Request<B>) -> Self::Future {
		let version = request.version();
		let state = self.state.clone();
		let mut active = Active::new(state.clone(), version);
		let timeout = self.state.timeout;
		let reading = (version < Version::HTTP_2 && !request.body().is_end_stream()).then(|| {
			state.lock().body_left = request.body().size_hint().exact();
			state.clone()
		});
		let response = self.inner.call(request.map(|body| RequestBody {
			body,
			reading,
			timeout,
			timer: None,
		}));
		Box::pin(async move {
			let mut response = response.await?;
			active.held = response.extensions_mut().remove();
			// HTTP/2 has no such header: the listener sends a GOAWAY instead.
			if version < Version::HTTP_2
				&& response.status() != StatusCode::SWITCHING_PROTOCOLS
				&& state.shutdown.as_ref().is_some_and(Observer::is_draining)
				&& !state.lock().reading
			{
				let close = HeaderValue::from_static("close");
				response.headers_mut().insert(header::CONNECTION, close);
			}
			let sending = STREAM.try_with(Clone::clone).ok();
			Ok(response.map(|body| {
				if body.is_end_stream() {
					return body;
				}
				match sending {
					Some(sending) => Body::new(StreamBody {
						body,
						ended: false,
						rest: Bytes::new(),
						trailers: None,
						sending,
						active: Arc::new(active),
					}),
					// An HTTP/1 connection carries one response at a time, so its socket already
					// tells whether the client takes it.
					None => Body::new(ResponseBody {
						body,
						active: Some(active),
					}),
				}
			}))
		})
	}
}

/// A request body that fails once its reader has waited the whole timeout for the next frame.
pub(crate) struct RequestBody<B: http_body::Body + Unpin> {
	body: B,
	reading: Option<Arc<State>>,
	timeout: Option<Duration>,
	/// Runs while the reader waits on the client.
	timer: Option<Pin<Box<Sleep>>>,
}

impl<B: http_body::Body + Unpin> Drop for RequestBody<B> {
	fn drop(&mut self) {
		let Some(state) = &self.reading else { return };
		if self.body.size_hint().exact().is_none() {
			return;
		}
		// Hyper can queue a fixed-length frame alongside the head before the
		// handler rejects it. Account for that frame without waiting for data.
		// The HTTP/1 body channel holds only one frame ahead of its reader.
		let mut cx = Context::from_waker(std::task::Waker::noop());
		if Pin::new(&mut self.body).poll_frame(&mut cx).is_ready()
			&& let Some(left) = self.body.size_hint().exact()
		{
			let mut activity = state.lock();
			activity.body_left = activity.body_left.map(|remaining| remaining.min(left));
		}
	}
}

impl<B: http_body::Body<Error: Into<axum::BoxError>> + Unpin> http_body::Body for RequestBody<B> {
	type Data = B::Data;
	type Error = axum::BoxError;
	fn poll_frame(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
		let this = &mut *self;
		if let Poll::Ready(frame) = Pin::new(&mut this.body).poll_frame(cx) {
			if let Some(state) = &this.reading {
				if frame.is_none() || this.body.is_end_stream() {
					// Hyper probes for EOF while a response is in progress only if
					// it has no buffered input. Its final body poll has already
					// done that probe, unless it read ahead into another request.
					let mut activity = state.lock();
					activity.reading |= activity.buffered;
					activity.body_left = Some(0);
					drop(activity);
					this.reading = None;
				} else if let Some(left) = this.body.size_hint().exact() {
					// Some body bytes may have arrived with the head before dispatch.
					let mut activity = state.lock();
					activity.body_left = activity.body_left.map(|remaining| remaining.min(left));
				}
			}
			this.timer = None;
			return Poll::Ready(frame.map(|frame| frame.map_err(Into::into)));
		}
		let Some(timeout) = this.timeout else {
			return Poll::Pending;
		};
		let timer = this.timer.get_or_insert_with(|| Box::pin(kio::clock::sleep(timeout)));
		ready!(timer.as_mut().poll(cx));
		this.timer = None;
		let err = io::Error::new(io::ErrorKind::TimedOut, "HTTP request body deadline");
		Poll::Ready(Some(Err(err.into())))
	}
	fn is_end_stream(&self) -> bool {
		self.body.is_end_stream()
	}
	fn size_hint(&self) -> SizeHint {
		self.body.size_hint()
	}
}

/// A response body that keeps its connection active until hyper has taken all of it.
struct ResponseBody {
	body: Body,
	active: Option<Active>,
}
impl http_body::Body for ResponseBody {
	type Data = Bytes;
	type Error = axum::Error;
	fn poll_frame(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
		let frame = Pin::new(&mut self.body).poll_frame(cx);
		if matches!(frame, Poll::Ready(None | Some(Err(_)))) || self.body.is_end_stream() {
			// First, so whatever dropping it meters is recorded before the drain moves on.
			self.body = Body::empty();
			self.active = None;
		}
		frame
	}
	fn is_end_stream(&self) -> bool {
		self.body.is_end_stream()
	}
	fn size_hint(&self) -> SizeHint {
		self.body.size_hint()
	}
}

/// The most an HTTP/2 response hands over at once: the largest DATA frame every client takes
/// (RFC 9113 section 4.2). Taking one is progress, and h2 holds no more than one past the
/// client's window.
const CHUNK: usize = 16 * 1024;

tokio::task_local! {
	/// What the HTTP/2 stream running on this task has sent, for its response to report to.
	static STREAM: Arc<Sending>;
}

/// Runs each of hyper's HTTP/2 streams on its own task, dropped to reset the stream once its
/// client takes nothing for the timeout. hyper offers no other way to end a stream it has
/// blocked on the client's window.
#[derive(Clone)]
pub(crate) struct Executor {
	pub timeout: Option<Duration>,
}
impl<F> hyper::rt::Executor<F> for Executor
where
	F: Future<Output = ()> + Send + 'static,
{
	fn execute(&self, stream: F) {
		let stream: BoxFuture<'static, ()> = match self.timeout {
			None => Box::pin(STREAM.scope(Default::default(), stream)),
			Some(timeout) => {
				let sending = Arc::new(Sending::default());
				Box::pin(Stalling {
					stream: Box::pin(STREAM.scope(sending.clone(), stream)),
					sending,
					timeout,
					timer: None,
				})
			}
		};
		tokio::spawn(stream);
	}
}

/// An HTTP/2 stream that ends early once its client stalls.
struct Stalling<F> {
	stream: Pin<Box<F>>,
	sending: Arc<Sending>,
	timeout: Duration,
	/// Left armed as the deadline moves later, and re-armed when it fires early.
	timer: Option<Pin<Box<Sleep>>>,
}
impl<F: Future<Output = ()>> Future for Stalling<F> {
	type Output = ();
	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
		let this = &mut *self;
		if this.stream.as_mut().poll(cx).is_ready() {
			return Poll::Ready(());
		}
		// Only this task hands over chunks, so a wait never begins between polls.
		while let Some(at) = this.sending.waiting().and_then(|since| since.checked_add(this.timeout)) {
			let timer = this.timer.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(at)));
			ready!(timer.as_mut().poll(cx));
			if timer.deadline() >= at {
				tracing::debug!("reset an HTTP/2 stream whose client stopped reading");
				return Poll::Ready(());
			}
			timer.as_mut().reset(at);
		}
		Poll::Pending
	}
}

/// What an HTTP/2 response handed over that h2 has not written out. hyper takes a chunk before
/// the stream has the window for it, so a client granting none leaves one unsent too.
#[derive(Default)]
struct Sending {
	unsent: Mutex<Unsent>,
	/// The response waiting to end, once the last chunk is sent.
	wake: AtomicWaker,
}

#[derive(Default)]
struct Unsent {
	chunks: usize,
	/// When the client last took one, or the first was handed over.
	since: Option<Instant>,
}

impl Sending {
	fn lock(&self) -> MutexGuard<'_, Unsent> {
		self.unsent.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// How long the client has left every unsent chunk waiting, or `None` without one.
	fn waiting(&self) -> Option<Instant> {
		let unsent = self.lock();
		unsent.since.filter(|_| unsent.chunks > 0)
	}

	fn poll_sent(&self, cx: &mut Context<'_>) -> Poll<()> {
		self.wake.register(cx.waker());
		match self.lock().chunks {
			0 => Poll::Ready(()),
			_ => Poll::Pending,
		}
	}
}

/// An HTTP/2 response body that hands over [`Chunk`]s, and ends only once all are sent so the
/// stream's task outlives them.
struct StreamBody {
	body: Body,
	ended: bool,
	/// What is left of a data frame larger than a [`CHUNK`].
	rest: Bytes,
	trailers: Option<Frame<Bytes>>,
	sending: Arc<Sending>,
	active: Arc<Active>,
}
impl http_body::Body for StreamBody {
	type Data = Bytes;
	type Error = axum::Error;
	fn poll_frame(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
		while self.rest.is_empty() && !self.ended {
			match ready!(Pin::new(&mut self.body).poll_frame(cx)) {
				Some(Ok(frame)) => match frame.into_data() {
					Ok(data) => self.rest = data,
					Err(trailers) => {
						self.trailers = Some(trailers);
						self.ended = true;
					}
				},
				Some(Err(err)) => return Poll::Ready(Some(Err(err))),
				None => self.ended = true,
			}
		}
		if self.rest.is_empty() {
			ready!(self.sending.poll_sent(cx));
			return Poll::Ready(self.trailers.take().map(Ok));
		}
		let len = self.rest.len().min(CHUNK);
		let chunk = Chunk::new(self.rest.split_to(len), self.sending.clone(), self.active.clone());
		Poll::Ready(Some(Ok(Frame::data(Bytes::from_owner(chunk)))))
	}
	fn size_hint(&self) -> SizeHint {
		let rest = self.rest.len() as u64;
		let body = self.body.size_hint();
		let mut hint = SizeHint::new();
		hint.set_lower(body.lower().saturating_add(rest));
		if let Some(upper) = body.upper() {
			hint.set_upper(upper.saturating_add(rest));
		}
		hint
	}
}

/// Response bytes on their way to the client, dropped once h2 has written them out.
struct Chunk {
	bytes: Bytes,
	sending: Arc<Sending>,
	_active: Arc<Active>,
}
impl Chunk {
	fn new(bytes: Bytes, sending: Arc<Sending>, active: Arc<Active>) -> Self {
		let mut unsent = sending.lock();
		// Only the client taking a chunk is progress, not the handler adding another.
		if unsent.chunks == 0 {
			unsent.since = Some(Instant::now());
		}
		unsent.chunks += 1;
		drop(unsent);
		Self {
			bytes,
			sending,
			_active: active,
		}
	}
}
impl AsRef<[u8]> for Chunk {
	fn as_ref(&self) -> &[u8] {
		&self.bytes
	}
}
impl Drop for Chunk {
	fn drop(&mut self) {
		let mut unsent = self.sending.lock();
		unsent.chunks -= 1;
		unsent.since = Some(Instant::now());
		let sent = unsent.chunks == 0;
		drop(unsent);
		if sent {
			self.sending.wake.wake();
		}
	}
}

/// How hyper serves a connection under [`Io`] and [`Requests`], each bounded by `timeout`.
pub(crate) fn builder(timeout: Option<Duration>) -> auto::Builder<Executor> {
	let mut builder = auto::Builder::new(Executor { timeout });
	builder
		.http1()
		.timer(hyper_util::rt::TokioTimer::new())
		.header_read_timeout(timeout);
	builder
		.http2()
		.timer(hyper_util::rt::TokioTimer::new())
		.keep_alive_interval(timeout)
		.keep_alive_timeout(timeout.unwrap_or(Duration::from_secs(30)));
	builder
}

/// The stream under hyper, failing every operation once the connection misses its deadline.
pub(crate) struct Io<I> {
	inner: I,
	state: Arc<State>,
	timer: Pin<Box<Sleep>>,
	/// When `timer` fires, which may be sooner than a deadline that has since moved.
	armed: Option<Instant>,
	/// When the client last took bytes, while the socket holds more than it will.
	blocked: Option<Instant>,
}
impl<I> Io<I> {
	/// The stream underneath, once HTTP has handed it to another protocol, which owns its
	/// lifetime from here.
	pub(crate) fn into_inner(self) -> I {
		self.inner
	}

	/// HTTP/2 drains streams with GOAWAY. For HTTP/1 let hyper dispatch any
	/// arriving head (possibly an upgrade) and finish its response first.
	pub(crate) fn closable(&self) -> impl Future<Output = ()> + Send + use<I> {
		let state = self.state.clone();
		async move {
			state
				.wait_until(|| {
					let activity = state.lock();
					activity.http2_started || (activity.active == 0 && !activity.reading)
				})
				.await;
		}
	}

	fn poll_deadline(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
		self.state.wake.register(cx.waker());
		let Some(at) = self.state.deadline(self.blocked) else {
			return Ok(());
		};
		if self.armed.is_none_or(|armed| at < armed) {
			self.timer.as_mut().reset(at);
			self.armed = Some(at);
		}
		while self.timer.as_mut().poll(cx).is_ready() {
			if self.armed.take() == Some(at) {
				return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP connection idle deadline"));
			}
			self.timer.as_mut().reset(at);
			self.armed = Some(at);
		}
		Ok(())
	}

	/// Follow whether the client takes what the socket was given, arming the deadline of a
	/// socket that just blocked.
	fn track<T>(&mut self, cx: &mut Context<'_>, result: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
		if result.is_ready() {
			self.blocked = None;
		} else if self.blocked.is_none() {
			self.blocked = Some(Instant::now());
			self.poll_deadline(cx)?;
		}
		result
	}
}
impl<I: AsyncRead + Unpin> AsyncRead for Io<I> {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		self.poll_deadline(cx)?;
		let before = buf.filled().len();
		let result = Pin::new(&mut self.inner).poll_read(cx, buf);
		let mut activity = self.state.lock();
		activity.buffered = buf.filled().len() > before;
		if activity.buffered
			&& !activity.http2_started
			&& let Some(left) = activity.body_left
		{
			// A single read can end the body and start a pipelined head.
			let received = (buf.filled().len() - before) as u64;
			activity.body_left = Some(left.saturating_sub(received));
			activity.reading |= received > left;
		}
		result
	}
}
impl<I: AsyncWrite + Unpin> AsyncWrite for Io<I> {
	fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		self.poll_deadline(cx)?;
		let result = Pin::new(&mut self.inner).poll_write(cx, buf);
		if matches!(result, Poll::Ready(Ok(1..))) {
			let mut activity = self.state.lock();
			if activity.http1 {
				activity.since = Instant::now();
			}
		}
		self.track(cx, result)
	}
	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.poll_deadline(cx)?;
		let result = Pin::new(&mut self.inner).poll_flush(cx);
		if result.is_ready() {
			// Dropped once unlocked: it wakes the drain.
			let mut activity = self.state.lock();
			let _flushed = (activity.unflushed.take(), std::mem::take(&mut activity.unsent));
			drop(activity);
		}
		self.track(cx, result)
	}
	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.poll_deadline(cx)?;
		let result = Pin::new(&mut self.inner).poll_shutdown(cx);
		self.track(cx, result)
	}
}

#[cfg(test)]
mod test;
