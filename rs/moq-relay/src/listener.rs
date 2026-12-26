//! The HTTP listener under [`Web`](crate::web::Web) and [`Internal`](crate::internal::Internal),
//! for serving another router with the same deadlines: see [`Server`].
//!
//! hyper owns HTTP version negotiation and upgrades, and `axum_server` supplies the listener
//! and acceptor traits, but the serve loop is ours so a stalled HTTP/2 stream can be
//! reset. Each socket wraps its `accept(2)` in our own policy ([`moq_tokio::accept`]): a dead
//! connection retries at once, an exhausted process backs off and warns, and either way it is
//! counted where an embedder can read it back. That is not a side channel here: `:443` carries
//! WebSocket MoQ, WHIP/WHEP signalling, and the whole live HLS origin.

mod demux;
mod idle;
#[cfg(unix)]
mod unix;
pub(crate) use demux::{ACME_TLS_ALPN, Classified, Stream, Tls, classify};
pub(crate) use idle::Admission;
pub(crate) use idle::Io;
pub(crate) use idle::UntilSent;

use std::{
	convert::Infallible,
	io,
	net::SocketAddr,
	pin::Pin,
	sync::{Arc, Mutex, PoisonError},
	task::{Context, Poll},
	time::Duration,
};

use axum::{
	body::Body,
	http::{Request, Response},
};
use axum_server::{
	AddrListener, Address,
	accept::{Accept, DefaultAcceptor},
};
use futures_util::future::BoxFuture;
use hyper::body::Incoming;
use hyper_util::{rt::TokioIo, server::conn::auto, service::TowerToHyperService};
use moq_tokio::accept::Health;
use moq_tokio::source;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tower_service::Service;

/// Serves an HTTP router, dropping each client that makes no progress.
///
/// Within the [timeout](Self::with_timeout), a connection must finish its TLS handshake (10
/// seconds at most) and a request's headers, and keep taking what it is sent. A request body
/// that stops arriving fails the handler reading it, and an HTTP/2 response the client stops
/// taking resets that stream alone. A handler still working on its answer is not bounded.
/// Failed accepts are retried and logged rather than returned.
///
/// At most 1,024 connections may be yet to send their first request, 32 of them from one IPv4
/// address or IPv6 `/64` and 128 from one IPv6 `/48`, and those past it are closed. A listener whose clients share an
/// address needs [`without_source_limit`](Self::without_source_limit).
///
/// The deadline also covers a connection a route upgrades to another protocol, so routes that
/// upgrade need [`with_timeout(None)`](Self::with_timeout). [`Web`](crate::web::Web) lifts it
/// for its own WebSocket route only.
pub struct Server {
	socket: Socket,
	tls: Option<Arc<rustls::ServerConfig>>,
	timeout: Option<Duration>,
	pre_handshake: source::Limit,
}

enum Socket {
	Tcp(std::net::TcpListener),
	#[cfg(unix)]
	Unix(std::os::unix::net::UnixListener),
}

impl Server {
	/// Serve on a bound TCP listener, such as one from `moq_tokio::bind::tcp`. Every route can
	/// extract the accepted peer as `ConnectInfo<SocketAddr>`.
	pub fn tcp(listener: std::net::TcpListener) -> Self {
		Self::new(Socket::Tcp(listener))
	}

	/// Serve on a bound Unix listener.
	#[cfg(unix)]
	pub fn unix(listener: std::os::unix::net::UnixListener) -> Self {
		Self::new(Socket::Unix(listener))
	}

	fn new(socket: Socket) -> Self {
		Self {
			socket,
			tls: None,
			timeout: Some(moq_net::server::DEFAULT_TIMEOUT),
			pre_handshake: source::Limit::pre_handshake(),
		}
	}

	/// Terminate TLS with `config`, whose ALPN list picks the HTTP versions offered.
	pub fn with_tls(mut self, config: Arc<rustls::ServerConfig>) -> Self {
		self.tls = Some(config);
		self
	}

	/// How long a client may go without progress, or `None` to wait forever, as a timeout past
	/// the clock's range does. Defaults to [`moq_net::server::DEFAULT_TIMEOUT`], as the relay's
	/// own listeners do.
	pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
		self.timeout = timeout.filter(|&timeout| kio::clock::now().checked_add(timeout).is_some());
		self
	}

	/// Let one address or IPv6 `/48` hold every place for connections yet to send their first request, for a
	/// listener whose clients arrive from one, such as an auth server behind a relay or a proxy.
	/// The total still applies. A Unix listener never limits by source.
	pub fn without_source_limit(mut self) -> Self {
		self.pre_handshake = source::Limit::pre_handshake_shared();
		self
	}

	/// Serve `app` until this future is dropped, failing only if the listener cannot be used.
	pub async fn serve(self, app: axum::Router) -> io::Result<()> {
		let Self {
			socket,
			tls,
			timeout,
			pre_handshake,
		} = self;
		match socket {
			Socket::Tcp(listener) => {
				listener.set_nonblocking(true)?;
				let listener = Listener::new(listener, Health::new("http"), None, pre_handshake)?;
				let services = app.into_make_service_with_connect_info::<SocketAddr>();
				run::<Peer, _, _, _>(listener, tls, timeout, services).await
			}
			#[cfg(unix)]
			Socket::Unix(listener) => {
				listener.set_nonblocking(true)?;
				let listener = unix::Listener::new(listener, Health::new("http"), pre_handshake)?;
				run::<unix::Peer, _, _, _>(listener, tls, timeout, app.into_make_service()).await
			}
		}
	}
}

/// Serve each connection on `listener` with its service from `services`, over TLS when configured.
async fn run<P, I, M, S>(
	listener: P::Listener,
	tls: Option<Arc<rustls::ServerConfig>>,
	timeout: Option<Duration>,
	services: M,
) -> io::Result<()>
where
	P: Address<Stream = Accepted<I>>,
	I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
	M: Service<P, Response = S, Error = Infallible>,
	S: Service<Request<idle::RequestBody<Incoming>>, Response = Response<Body>, Error = Infallible>,
	S: Clone + Send + 'static,
	S::Future: Send + 'static,
{
	match tls {
		Some(config) => {
			Http::<P, _>::new(listener, timeout, TlsAcceptor(config.into()))
				.serve(services)
				.await
		}
		None => {
			Http::<P, _>::new(listener, timeout, DefaultAcceptor::new())
				.serve(services)
				.await
		}
	}
}

/// Terminates TLS. `axum_server`'s own acceptor wraps the service in one that takes only
/// hyper's request body, where [`idle`] needs to pass its own.
#[derive(Clone)]
struct TlsAcceptor(tokio_rustls::TlsAcceptor);

impl<I, S> Accept<I, S> for TlsAcceptor
where
	I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
	S: Send + 'static,
{
	type Stream = tokio_rustls::server::TlsStream<I>;
	type Service = S;
	type Future = BoxFuture<'static, io::Result<(Self::Stream, S)>>;

	fn accept(&self, stream: I, service: S) -> Self::Future {
		let handshake = self.0.accept(stream);
		Box::pin(async move {
			let stream = kio::clock::timeout(demux::TLS_HANDSHAKE, handshake)
				.await
				.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
			Ok((stream, service))
		})
	}
}

/// A connection's place among those its listener has accepted that have yet to finish their
/// first handshake, released once by whatever finishes it, or with the last clone.
#[derive(Clone)]
pub(crate) struct Pending(Arc<Mutex<Option<source::Permit>>>);

impl Pending {
	fn new(permit: source::Permit) -> Self {
		Self(Arc::new(Mutex::new(Some(permit))))
	}

	pub(crate) fn release(&self) {
		drop(self.0.lock().unwrap_or_else(PoisonError::into_inner).take());
	}
}

/// Releases a connection's [`Pending`] place at its first request.
#[derive(Clone)]
struct Releasing<S> {
	inner: S,
	pending: Pending,
}

impl<S: Service<R>, R> Service<R> for Releasing<S> {
	type Response = S::Response;
	type Error = S::Error;
	type Future = S::Future;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, request: R) -> Self::Future {
		self.pending.release();
		self.inner.call(request)
	}
}

/// An accepted socket keeps its admission until HTTP classifies or upgrades it.
pub(crate) struct Accepted<S = TcpStream> {
	stream: S,
	pub(crate) admission: Option<Admission>,
	/// Released by the first HTTP request, by a `tls://` session's accept, or by the embedder
	/// taking an RTMP connection.
	pub(crate) pending: Pending,
}

impl Accepted {
	pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
		self.stream.local_addr()
	}
}

#[cfg(all(test, unix))]
impl Accepted {
	/// A socket accepted outside [`Listener`], holding no admission.
	pub(crate) fn new(stream: TcpStream) -> Self {
		Self {
			stream,
			admission: None,
			pending: Pending::new(source::Limit::new(None, None, None).enter(None).unwrap()),
		}
	}
}

impl<S: AsyncRead + Unpin> AsyncRead for Accepted<S> {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.stream).poll_read(cx, buf)
	}
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Accepted<S> {
	fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		Pin::new(&mut self.stream).poll_write(cx, buf)
	}
	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.stream).poll_flush(cx)
	}
	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.stream).poll_shutdown(cx)
	}
}
impl AsRef<TcpStream> for Accepted {
	fn as_ref(&self) -> &TcpStream {
		&self.stream
	}
}
#[cfg(unix)]
impl std::os::fd::AsFd for Accepted {
	fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
		std::os::fd::AsFd::as_fd(&self.stream)
	}
}

/// The peer address of an accepted connection.
///
/// A newtype only because [`Address`] is already implemented for `SocketAddr` with
/// tokio's `TcpListener` nailed on as its listener type; this is what lets
/// [`Listener`] take that slot instead.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Peer(pub(crate) SocketAddr);

impl Address for Peer {
	type Stream = Accepted;
	type Listener = Listener;
}

/// Expose the accepted socket through Axum's standard extractor, including to
/// routes supplied by an embedder.
impl axum::extract::connect_info::Connected<Peer> for SocketAddr {
	fn connect_info(target: Peer) -> Self {
		target.0
	}
}

/// A TCP listener that classifies, counts, paces, and logs its own `accept(2)`
/// failures instead of leaving them to `axum_server`.
pub(crate) struct Listener {
	inner: TcpListener,
	health: Health,
	shutdown: Option<crate::shutdown::Observer>,
	pre_handshake: source::Limit,
}

impl Listener {
	/// Adopt an already-bound listener (from [`moq_tokio::bind::tcp`], which sets
	/// the dual-stack and keepalive options), reporting into `health` and holding at most
	/// `pre_handshake` connections that have yet to finish a handshake.
	pub(crate) fn new(
		listener: std::net::TcpListener,
		health: Health,
		shutdown: Option<crate::shutdown::Observer>,
		pre_handshake: source::Limit,
	) -> io::Result<Self> {
		Ok(Self {
			inner: TcpListener::from_std(listener)?,
			health,
			shutdown,
			pre_handshake,
		})
	}
}

/// Policy shared by the public and internal HTTP listeners.
pub(crate) struct Config {
	pub health: Health,
	/// The drain a public listener takes part in: it counts web sockets from TCP accept
	/// through their first request and each request through its response, and has
	/// connections close once it starts.
	pub shutdown: Option<crate::shutdown::Observer>,
	pub timeout: Option<Duration>,
	/// The bound on connections yet to finish a handshake.
	pub pre_handshake: source::Limit,
}

/// The HTTP server on [`Listener`] with `acceptor` installed, ready for `.serve(..)`.
///
/// The acceptor is a parameter rather than a builder step, so what a listener does at accept
/// time is something each call site states rather than something it can leave out.
pub(crate) fn server<A>(listener: std::net::TcpListener, config: Config, acceptor: A) -> io::Result<Http<Peer, A>> {
	let Config {
		health,
		timeout,
		shutdown,
		pre_handshake,
	} = config;
	let mut http = Http::new(
		Listener::new(listener, health, shutdown.clone(), pre_handshake)?,
		timeout,
		acceptor,
	);
	http.acceptor.shutdown = shutdown;
	Ok(http)
}

/// Serves HTTP on a listener, bounding each connection's progress as [`idle`] describes.
///
/// `axum_server`'s own serve loop fixes hyper's executor, which [`idle::Executor`] replaces.
pub(crate) struct Http<P: Address, A> {
	listener: P::Listener,
	acceptor: idle::Acceptor<A>,
	builder: auto::Builder<idle::Executor>,
}

impl<P: Address, A> Http<P, A> {
	/// Callers name the address type: `P::Listener` doesn't pin `P` down, so inference cannot
	/// get there from the listener alone.
	fn new(listener: P::Listener, timeout: Option<Duration>, acceptor: A) -> Self {
		Self {
			listener,
			acceptor: idle::Acceptor {
				inner: acceptor,
				timeout,
				shutdown: None,
			},
			builder: idle::builder(timeout),
		}
	}

	/// Cap the requests one HTTP/2 connection may have in flight.
	pub(crate) fn max_concurrent_streams(mut self, streams: u32) -> Self {
		self.builder.http2().max_concurrent_streams(streams);
		self
	}

	/// Serve each connection on its own task, which outlives this future.
	pub(crate) async fn serve<M, S>(self, mut services: M) -> io::Result<()>
	where
		P: Address<Stream = Accepted<S>>,
		M: Service<P, Error = Infallible>,
		A: Accept<Accepted<S>, M::Response>,
		A::Future: Send + 'static,
		A::Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
		A::Service: Service<Request<idle::RequestBody<Incoming>>, Response = Response<Body>> + Clone + Send + 'static,
		<A::Service as Service<Request<idle::RequestBody<Incoming>>>>::Future: Send + 'static,
		<A::Service as Service<Request<idle::RequestBody<Incoming>>>>::Error: Into<axum::BoxError> + Send + 'static,
	{
		loop {
			let (stream, peer) = self.listener.accept_stream().await?;
			let service = match services.call(peer).await {
				Ok(service) => service,
				Err(err) => match err {},
			};
			let pending = stream.pending.clone();
			let accepting = self.acceptor.accept(stream, service);
			let builder = self.builder.clone();
			let shutdown = self.acceptor.shutdown.clone();
			tokio::spawn(crate::task::boxed(async move {
				let (stream, service) = match accepting.await {
					Ok((stream, inner)) => (stream, Releasing { inner, pending }),
					Err(err) => {
						tracing::debug!(%err, "dropped an HTTP connection before its first request");
						return;
					}
				};
				let closable = stream.closable();
				let connection =
					builder.serve_connection_with_upgrades(TokioIo::new(stream), TowerToHyperService::new(service));
				tokio::pin!(connection);
				let goaway = async {
					match shutdown {
						Some(mut shutdown) => shutdown.started().await,
						None => std::future::pending().await,
					}
					closable.await;
				};
				let served = tokio::select! {
					biased;
					served = connection.as_mut() => served,
					() = goaway => {
						// Responses in flight still finish.
						connection.as_mut().graceful_shutdown();
						connection.await
					}
				};
				if let Err(err) = served {
					tracing::debug!(%err, "HTTP connection failed");
				}
			}));
		}
	}
}

impl AddrListener<Accepted, Peer> for Listener {
	/// Only reachable through `axum_server::Server::bind`, which nothing here uses:
	/// both listeners come pre-bound so their socket options are ours to set.
	async fn bind_to(addr: Peer) -> io::Result<Self> {
		Ok(Self {
			inner: TcpListener::bind(addr.0).await?,
			health: Health::new("tcp"),
			shutdown: None,
			pre_handshake: source::Limit::pre_handshake_shared(),
		})
	}

	/// Keep asking until a connection comes back.
	///
	/// Never returns an error: there is nothing above this worth telling, since
	/// `axum_server` would only sleep and drop it. The failure leaves through
	/// [`Health`] instead, which survives the episode that a log line during it may
	/// not.
	async fn accept_stream(&self) -> io::Result<(Accepted, Peer)> {
		loop {
			match self.inner.accept().await {
				Ok((stream, peer)) => {
					self.health.accepted();
					let pending = match self.pre_handshake.enter(Some(peer.ip())) {
						Ok(permit) => Pending::new(permit),
						Err(err) => {
							tracing::debug!(%peer, %err, "dropped an HTTP connection before its handshake");
							continue;
						}
					};
					// WebSocket qmux already batches records, so Nagle would only hold a
					// batch's tail for the peer's delayed ACK. Only a reset socket refuses it.
					if let Err(err) = stream.set_nodelay(true) {
						tracing::debug!(%peer, %err, "dropped a connection that refused TCP_NODELAY");
						continue;
					}
					// Enter before returning the socket: axum_server spawns the TLS
					// acceptor, and waiting for that task would leave an uncounted gap.
					let admission = self.shutdown.as_ref().and_then(|shutdown| {
						let active = shutdown.admission.enter()?;
						Some(Admission::new(active, Some(shutdown.serve_http())))
					});
					let accepted = Accepted {
						stream,
						admission,
						pending,
					};
					return Ok((accepted, Peer(peer)));
				}
				Err(err) => {
					if let Some(delay) = self.health.failed(&err) {
						kio::clock::sleep(delay).await;
					}
				}
			}
		}
	}

	fn get_local_addr(&self) -> io::Result<Peer> {
		self.inner.local_addr().map(Peer)
	}
}

#[cfg(test)]
mod test;
