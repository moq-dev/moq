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

use std::{
	convert::Infallible,
	io,
	net::SocketAddr,
	pin::Pin,
	sync::Arc,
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
use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper_util::{rt::TokioIo, server::conn::auto, service::TowerToHyperService};
use moq_tokio::accept::Health;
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
/// The deadline also covers a connection a route upgrades to another protocol, so routes that
/// upgrade need [`with_timeout(None)`](Self::with_timeout). [`Web`](crate::web::Web) lifts it
/// for its own WebSocket route only.
pub struct Server {
	socket: Socket,
	tls: Option<Arc<rustls::ServerConfig>>,
	timeout: Option<Duration>,
}

enum Socket {
	Tcp(std::net::TcpListener),
	#[cfg(unix)]
	Unix(std::os::unix::net::UnixListener),
}

impl Server {
	/// Serve on a bound TCP listener, such as one from `moq_tokio::bind::tcp`.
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

	/// Serve `app` until this future is dropped, failing only if the listener cannot be used.
	pub async fn serve(self, app: axum::Router) -> io::Result<()> {
		let Self { socket, tls, timeout } = self;
		match socket {
			Socket::Tcp(listener) => {
				listener.set_nonblocking(true)?;
				let listener = Listener::new(listener, Health::new("http"), None)?;
				run::<Peer>(listener, tls, timeout, app).await
			}
			#[cfg(unix)]
			Socket::Unix(listener) => {
				listener.set_nonblocking(true)?;
				let listener = unix::Listener::new(listener, Health::new("http"))?;
				run::<unix::Peer>(listener, tls, timeout, app).await
			}
		}
	}
}

/// Serve `app` on `listener`, over TLS when configured.
async fn run<P>(
	listener: P::Listener,
	tls: Option<Arc<rustls::ServerConfig>>,
	timeout: Option<Duration>,
	app: axum::Router,
) -> io::Result<()>
where
	P: Address,
	P::Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
	let service = app.into_make_service();
	match tls {
		Some(config) => {
			Http::<P, _>::new(listener, timeout, TlsAcceptor(config.into()))
				.serve(service)
				.await
		}
		None => {
			Http::<P, _>::new(listener, timeout, DefaultAcceptor::new())
				.serve(service)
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

/// An accepted socket keeps its admission until HTTP classifies or upgrades it.
pub(crate) struct Accepted {
	stream: TcpStream,
	pub(crate) admission: Option<Admission>,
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
		}
	}
}

impl AsyncRead for Accepted {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.stream).poll_read(cx, buf)
	}
}
impl AsyncWrite for Accepted {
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
}

impl Listener {
	/// Adopt an already-bound listener (from [`moq_tokio::bind::tcp`], which sets
	/// the dual-stack and keepalive options), reporting into `health`.
	pub(crate) fn new(
		listener: std::net::TcpListener,
		health: Health,
		shutdown: Option<crate::shutdown::Observer>,
	) -> io::Result<Self> {
		Ok(Self {
			inner: TcpListener::from_std(listener)?,
			health,
			shutdown,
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
	} = config;
	let mut http = Http::new(Listener::new(listener, health, shutdown.clone())?, timeout, acceptor);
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
	pub(crate) async fn serve<M>(self, mut services: M) -> io::Result<()>
	where
		M: Service<P, Error = Infallible>,
		A: Accept<P::Stream, M::Response>,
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
			let accepting = self.acceptor.accept(stream, service);
			let builder = self.builder.clone();
			let shutdown = self.acceptor.shutdown.clone();
			tokio::spawn(crate::task::boxed(async move {
				let (stream, service) = match accepting.await {
					Ok(accepted) => accepted,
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
					self.health.accepted();
					return Ok((Accepted { stream, admission }, Peer(peer)));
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
