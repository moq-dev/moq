//! Accept incoming MoQ sessions.

use std::collections::HashMap;
use std::sync::Arc;

use crate::error::MoqError;
use crate::ffi::{OneShot, Poisonable, Task};
use crate::session::{MoqQuicConfig, MoqSession, MoqSessionOrigins, MoqTlsKeyPair};

/// Configuration for [`MoqServer::listen`], mirroring moq-tokio's server config.
///
/// The generated binding constructor requires `tls`, `quic` and `origins`.
#[derive(Clone, uniffi::Record)]
pub struct MoqServerConfig {
	/// Address to bind, e.g. `127.0.0.1:4443`, `[::]:443`, or `localhost:0`. Null binds `[::]:443`.
	///
	/// DNS hostnames are resolved when [`MoqServer::listen`] binds.
	#[uniffi(default = None)]
	pub bind: Option<String>,
	/// Protocol versions to accept, spelled like `moq-lite-03`. Empty accepts every supported version.
	#[uniffi(default = [])]
	pub versions: Vec<String>,
	/// The served TLS identity.
	pub tls: MoqServerTls,
	/// QUIC transport tuning.
	pub quic: MoqQuicConfig,
	/// Your own `name/version` product tokens, space-separated, advertised in SETUP ahead of
	/// moq-ffi's, as [`MoqClientConfig::implementation`](crate::session::MoqClientConfig::implementation) does.
	#[uniffi(default = None)]
	pub implementation: Option<String>,
	/// The origins used to serve and receive broadcasts for incoming sessions.
	pub origins: MoqSessionOrigins,
}

/// The served TLS identity for a [`MoqServerConfig`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MoqServerTls {
	/// Load identities from disk when the server starts.
	Files {
		/// One or more paired PEM certificate chains and private keys.
		certs: Vec<MoqTlsKeyPair>,
	},
	/// Generate a self-signed certificate. Clients can pin its fingerprint.
	Generate {
		/// One or more names to include in the certificate.
		hostnames: Vec<String>,
	},
}

/// What a server's configuration resolves to, fixed at construction.
struct Settings {
	listen: moq_tokio::listen::Config,
	implementation: String,
	quic: moq_tokio::quic::Config,
}

/// Where a server is in its lifecycle.
enum Phase {
	/// The accept loop is bound.
	Listening(Listening),
	/// Terminal. Keeps the loop's completion, so a later call still reports its panic.
	Cancelled(crate::ffi::Background),
}

/// An accept loop told to stop.
struct Stopping {
	driver: crate::ffi::Background,
	/// Disconnects once the loop has closed the listener.
	closed: std::sync::mpsc::Receiver<()>,
}

impl Stopping {
	/// Waits on a std channel so it works from inside another runtime, but must not run on
	/// an FFI runtime worker, which the accept loop may need.
	fn wait(self) -> crate::ffi::Background {
		// Disconnects when the loop finishes, or when the runtime is gone and dropped it.
		let _ = self.closed.recv();
		self.driver
	}
}

/// A running accept loop, which `cancel` stops without waiting for a parked `accept`.
struct Listening {
	driver: Option<crate::ffi::Background>,
	/// Dropped to stop the loop.
	stop: Option<tokio::sync::oneshot::Sender<()>>,
	/// Disconnects once the loop has closed the listener.
	closed: Option<std::sync::mpsc::Receiver<()>>,
	/// Completes after the listener has released its sockets.
	abandoned: Option<tokio::sync::oneshot::Receiver<()>>,
	/// The actual port selected by the listener, including for an ephemeral bind.
	abandoned_port: u16,
	/// The requests the loop accepted, read by one `accept` at a time.
	queue: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<moq_tokio::server::Request>>>,
	origins: MoqSessionOrigins,
}

impl Listening {
	/// Stop the accept loop and block until the listener's sockets are released, returning
	/// the loop's completion. Blocks like [`Stopping::wait`].
	fn close(mut self) -> crate::ffi::Background {
		drop(self.stop.take());
		let driver = Stopping {
			driver: self.driver.take().expect("listening driver"),
			closed: self.closed.take().expect("listening close receipt"),
		}
		.wait();
		self.abandoned.take();
		driver
	}
}

impl Drop for Listening {
	fn drop(&mut self) {
		drop(self.stop.take());
		if let Some(receiver) = self.abandoned.take() {
			record_abandoned(self.abandoned_port, receiver);
		}
	}
}

struct AbandonedBinds {
	receivers: Vec<tokio::sync::oneshot::Receiver<()>>,
	settle: Arc<tokio::sync::Mutex<()>>,
}

static ABANDONED_BINDS: std::sync::OnceLock<std::sync::Mutex<HashMap<u16, AbandonedBinds>>> =
	std::sync::OnceLock::new();

fn abandoned_binds() -> &'static std::sync::Mutex<HashMap<u16, AbandonedBinds>> {
	ABANDONED_BINDS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn prune_abandoned(receivers: &mut Vec<tokio::sync::oneshot::Receiver<()>>) {
	receivers.retain_mut(|receiver| {
		// scan:allow(error-branch, api): a full or closed channel
		matches!(
			receiver.try_recv(),
			Err(tokio::sync::oneshot::error::TryRecvError::Empty)
		)
	});
}

fn prune_abandoned_binds(binds: &mut HashMap<u16, AbandonedBinds>) {
	for state in binds.values_mut() {
		prune_abandoned(&mut state.receivers);
	}
	binds.retain(|_, state| !state.receivers.is_empty() || Arc::strong_count(&state.settle) > 1);
}

pub(crate) fn record_abandoned(port: u16, receiver: tokio::sync::oneshot::Receiver<()>) {
	let mut binds = abandoned_binds().lock().recover();
	let state = binds.entry(port).or_insert_with(|| AbandonedBinds {
		receivers: Vec::new(),
		settle: Arc::new(tokio::sync::Mutex::new(())),
	});
	state.receivers.push(receiver);
	prune_abandoned_binds(&mut binds);
}

struct AbandonedBindGuard {
	port: u16,
	receiver: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl Drop for AbandonedBindGuard {
	fn drop(&mut self) {
		if let Some(receiver) = self.receiver.take() {
			record_abandoned(self.port, receiver);
		}
	}
}

pub(crate) async fn settle_abandoned_binds(port: u16) {
	let settle = {
		let mut binds = abandoned_binds().lock().recover();
		prune_abandoned_binds(&mut binds);
		let Some(state) = binds.get_mut(&port) else { return };
		if state.receivers.is_empty() && Arc::strong_count(&state.settle) == 1 {
			binds.remove(&port);
			return;
		}
		state.settle.clone()
	};
	let _settle = settle.lock().await;
	loop {
		let receiver = {
			let mut binds = abandoned_binds().lock().recover();
			let Some(state) = binds.get_mut(&port) else { break };
			prune_abandoned(&mut state.receivers);
			state.receivers.pop()
		};
		let Some(receiver) = receiver else { break };
		// If this constructor is cancelled while waiting, leave the receiver available for
		// the next retry instead of exposing the listener's still-closing socket.
		let mut guard = AbandonedBindGuard {
			port,
			receiver: Some(receiver),
		};
		let _ = guard.receiver.as_mut().expect("guard receiver").await;
		guard.receiver.take();
	}
	let mut binds = abandoned_binds().lock().recover();
	prune_abandoned_binds(&mut binds);
	if let Some(state) = binds.get(&port)
		&& state.receivers.is_empty()
		&& Arc::strong_count(&state.settle) == 2
		&& Arc::ptr_eq(&state.settle, &settle)
	{
		binds.remove(&port);
	}
}

#[cfg(test)]
pub(crate) fn abandoned_bind_count(port: u16) -> usize {
	abandoned_binds()
		.lock()
		.recover()
		.get(&port)
		.map_or(0, |state| state.receivers.len())
}

#[cfg(test)]
pub(crate) fn prune_all_abandoned() {
	let mut binds = abandoned_binds().lock().recover();
	prune_abandoned_binds(&mut binds);
}

struct BindGuard {
	stop: Option<tokio::sync::oneshot::Sender<()>>,
	closed: Option<tokio::sync::oneshot::Receiver<()>>,
	port: u16,
}

impl Drop for BindGuard {
	fn drop(&mut self) {
		let Some(stop) = self.stop.take() else { return };
		drop(stop);
		if self.port != 0
			&& let Some(closed) = self.closed.take()
		{
			record_abandoned(self.port, closed);
		}
	}
}

/// Start `server`, report its address to `bound`, and move requests into `queue`, then close
/// the listener once `stop` fires or nothing more can arrive.
///
/// Runs on the FFI runtime so `MoqServer::cancel` can close the listener while an `accept`
/// is parked, and so a cancelled `listen` never drops a half-started server instead of
/// closing it. A request waits in `queue` until an `accept` is polled for it, so one cancelled
/// but not yet freed never takes it. A slot is reserved before accepting, so at most one
/// request waits unclaimed.
async fn serve(
	server: moq_tokio::Server,
	bound: tokio::sync::oneshot::Sender<Result<std::net::SocketAddr, MoqError>>,
	queue: tokio::sync::mpsc::Sender<moq_tokio::server::Request>,
	mut stop: tokio::sync::oneshot::Receiver<()>,
	closed: std::sync::mpsc::Sender<()>,
	abandoned: tokio::sync::oneshot::Sender<()>,
) {
	// Not raced against `stop`: `Listener::close` is the only synchronous release, so a
	// cancel waits out the bind rather than dropping it.
	let mut listener = match server.listen().await {
		Ok(listener) => listener,
		Err(err) => {
			let _ = bound.send(Err(MoqError::Bind {
				reason: format!("{err}"),
			}));
			let _ = abandoned.send(());
			return;
		}
	};
	match listener.local_addr() {
		Some(addr) => {
			let _ = bound.send(Ok(addr));
		}
		None => {
			let _ = bound.send(Err(MoqError::Bind {
				reason: "no QUIC listener configured".to_string(),
			}));
			listener.close().await;
			let _ = abandoned.send(());
			return;
		}
	}

	loop {
		let slot = tokio::select! {
			_ = &mut stop => break,
			slot = queue.reserve() => match slot {
				Ok(slot) => slot,
				Err(_) => break,
			},
		};
		let request = tokio::select! {
			_ = &mut stop => break,
			request = listener.accept() => request,
		};
		match request {
			Ok(request) => slot.send(request),
			Err(err) => {
				tracing::error!(%err, "server stopped accepting");
				break;
			}
		}
	}
	// `Listener::close` releases the sockets before it returns; a drop only schedules that.
	listener.close().await;
	let _ = abandoned.send(());
	drop(closed);
}

impl Settings {
	fn bind_port(&self) -> u16 {
		match &self.listen.bind {
			Some(moq_tokio::listen::Bind::Addr(addr)) => addr.port(),
			Some(moq_tokio::listen::Bind::Host(_, port)) => *port,
			Some(_) => 0,
			None => 443,
		}
	}

	fn new(config: MoqServerConfig) -> Result<(Self, MoqSessionOrigins), MoqError> {
		let mut listen = moq_tokio::listen::Config::default();
		let implementation = crate::session::implementation(config.implementation.as_deref())?;
		if let Some(bind) = config.bind {
			let parsed = bind.parse().map_err(|_| MoqError::Config {
				reason: format!("invalid bind address: {bind}"),
			})?;
			listen.bind = Some(parsed);
		}
		listen.version = crate::session::parse_versions(&config.versions)?;
		match config.tls {
			MoqServerTls::Files { certs } => {
				if certs.is_empty() {
					return Err(MoqError::Config {
						reason: "tls certs cannot be empty".into(),
					});
				}
				for pair in certs {
					listen.tls.cert.push(pair.cert.into());
					listen.tls.key.push(pair.key.into());
				}
			}
			MoqServerTls::Generate { hostnames } => {
				if hostnames.is_empty() {
					return Err(MoqError::Config {
						reason: "tls hostnames cannot be empty".into(),
					});
				}
				listen.tls.generate = hostnames;
			}
		}

		// moq-tokio only checks these when `listen` binds, which would report them as `Bind`.
		let quic: moq_tokio::quic::Config = config.quic.try_into()?;
		quic.validate().map_err(|err| MoqError::Config {
			reason: err.to_string(),
		})?;

		let origins = config.origins;
		let settings = Self {
			listen,
			implementation,
			quic,
		};
		Ok((settings, origins))
	}
}

/// A terminal call's answer: the accept loop's panic, or `Cancelled`.
async fn cancelled<T>(driver: crate::ffi::Background) -> Result<T, MoqError> {
	driver.finished().await?;
	Err(MoqError::Cancelled)
}

/// A MoQ server that accepts incoming QUIC/WebTransport sessions.
#[derive(uniffi::Object)]
pub struct MoqServer {
	local_addr: String,
	certificates: moq_tokio::tls::Certificates,
	/// Never held across an await, so `cancel` closes the listener while an `accept` is parked.
	phase: std::sync::Mutex<Phase>,
}

struct Started {
	driver: crate::ffi::Background,
	stop: tokio::sync::oneshot::Sender<()>,
	closed: std::sync::mpsc::Receiver<()>,
	abandoned: tokio::sync::oneshot::Receiver<()>,
	queue: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<moq_tokio::server::Request>>>,
	certificates: moq_tokio::tls::Certificates,
}

impl MoqServer {
	fn start(
		settings: &Settings,
	) -> Result<
		(
			tokio::sync::oneshot::Receiver<Result<std::net::SocketAddr, MoqError>>,
			Started,
		),
		MoqError,
	> {
		let _guard = crate::ffi::enter();
		let mut server = moq_tokio::server::Config::default();
		server.listen = settings.listen.clone();
		server.implementation = Some(settings.implementation.clone());
		server.quic = settings.quic.clone();
		let server = server.init().map_err(|err| MoqError::Bind {
			reason: format!("{err}"),
		})?;
		let certificates = server.certificates();
		let (bound, addr) = tokio::sync::oneshot::channel();
		let (queue, requests) = tokio::sync::mpsc::channel(1);
		let (stop, stopped) = tokio::sync::oneshot::channel();
		let (closed, wait) = std::sync::mpsc::channel();
		let (abandoned, abandoned_rx) = tokio::sync::oneshot::channel();
		let driver = crate::ffi::spawn(serve(server, bound, queue, stopped, closed, abandoned));
		Ok((
			addr,
			Started {
				driver,
				stop,
				closed: wait,
				abandoned: abandoned_rx,
				queue: Arc::new(tokio::sync::Mutex::new(requests)),
				certificates,
			},
		))
	}

	#[cfg(test)]
	pub(crate) fn accepting(&self) -> bool {
		match &*self.phase.lock().recover() {
			Phase::Listening(listening) => listening.queue.try_lock().is_err(),
			Phase::Cancelled(_) => false,
		}
	}
}

#[uniffi::export]
impl MoqServer {
	#[uniffi::constructor]
	/// Bind a server from `config`, failing on any value it cannot use.
	pub async fn listen(config: MoqServerConfig) -> Result<Arc<Self>, MoqError> {
		let (settings, origins) = Settings::new(config)?;
		{
			let mut binds = abandoned_binds().lock().recover();
			prune_abandoned_binds(&mut binds);
		}
		if settings.bind_port() != 0 {
			crate::ffi::run(async {
				settle_abandoned_binds(settings.bind_port()).await;
				Ok::<_, MoqError>(())
			})
			.await?;
		}
		let (bound, started) = Self::start(&settings)?;
		let Started {
			driver,
			stop,
			closed,
			abandoned,
			queue,
			certificates,
		} = started;
		let mut guard = BindGuard {
			stop: Some(stop),
			closed: Some(abandoned),
			port: settings.bind_port(),
		};
		let addr = crate::ffi::run(async { bound.await.map_err(|_| MoqError::Cancelled)? }).await?;
		let local_addr = addr.to_string();
		let listening = Listening {
			stop: Some(guard.stop.take().expect("bind guard armed")),
			closed: Some(closed),
			driver: Some(driver),
			abandoned: guard.closed.take(),
			abandoned_port: addr.port(),
			queue,
			origins,
		};
		Ok(Arc::new(Self {
			local_addr,
			certificates,
			phase: std::sync::Mutex::new(Phase::Listening(listening)),
		}))
	}

	/// Accept the next incoming session. Returns `None` when the server has closed.
	pub async fn accept(&self) -> Result<Option<Arc<MoqRequest>>, MoqError> {
		let listening = match &*self.phase.lock().checked()? {
			Phase::Listening(listening) => Ok((
				listening.driver.as_ref().expect("listening driver").clone(),
				listening.queue.clone(),
			)),
			Phase::Cancelled(driver) => Err(driver.clone()),
		};
		let (driver, queue) = match listening {
			Ok(listening) => listening,
			Err(driver) => return cancelled(driver).await,
		};
		let ended = driver.clone();
		let request = driver
			.watch(async move {
				let mut queue = tokio::select! {
					biased;
					queue = queue.lock() => queue,
					result = ended.finished() => return result.map(|()| None),
				};
				Ok::<_, MoqError>(queue.recv().await)
			})
			.await;
		let origins = match &*self.phase.lock().checked()? {
			Phase::Cancelled(driver) => Err(driver.clone()),
			Phase::Listening(listening) => Ok(listening.origins.clone()),
		};
		let origins = match origins {
			Ok(origins) => origins,
			Err(driver) => return cancelled(driver).await,
		};
		match request? {
			Some(request) => Ok(Some(MoqRequest::new(request, origins))),
			None => {
				driver.finished().await?;
				Ok(None)
			}
		}
	}

	/// The bound local address, useful when binding to an ephemeral port (`:0`).
	pub fn local_addr(&self) -> String {
		self.local_addr.clone()
	}

	/// SHA-256 fingerprints of the configured TLS certificates, hex-encoded.
	pub fn cert_fingerprints(&self) -> Vec<String> {
		self.certificates.fingerprints()
	}

	/// Cancel any in-flight `accept()` call and release the listening socket.
	pub fn cancel(&self) {
		let mut phase = self.phase.lock().recover();
		let driver = match std::mem::replace(&mut *phase, Phase::Cancelled(Default::default())) {
			Phase::Listening(listening) => listening.close(),
			Phase::Cancelled(driver) => driver,
		};
		*phase = Phase::Cancelled(driver);
	}
}

struct RequestState {
	request: OneShot<moq_tokio::server::Request>,
	origins: MoqSessionOrigins,
}

/// The network transport carrying a session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum MoqTransport {
	/// Raw QUIC, negotiating a MoQ ALPN directly.
	Quic,
	/// A WebSocket connection using qmux framing.
	WebSocket,
	/// A plaintext TCP connection using qmux framing.
	Tcp,
	/// A Unix domain socket using qmux framing.
	Unix,
	/// WebTransport over HTTP/3 on QUIC.
	WebTransport,
	/// A transport this version of the bindings cannot name yet.
	Unknown,
	/// A TCP connection using qmux framing inside TLS, a `tls://` stream link.
	Tls,
}

impl From<moq_tokio::Transport> for MoqTransport {
	fn from(value: moq_tokio::Transport) -> Self {
		match value {
			moq_tokio::Transport::Quic => Self::Quic,
			moq_tokio::Transport::WebSocket => Self::WebSocket,
			moq_tokio::Transport::Tcp => Self::Tcp,
			moq_tokio::Transport::Tls => Self::Tls,
			moq_tokio::Transport::Unix => Self::Unix,
			moq_tokio::Transport::WebTransport => Self::WebTransport,
			_ => Self::Unknown,
		}
	}
}

#[cfg(test)]
mod transport_tests {
	use super::MoqTransport;
	use moq_tokio::Transport;

	#[test]
	fn names_each_transport_it_knows() {
		for (transport, want) in [
			(Transport::Quic, MoqTransport::Quic),
			(Transport::WebSocket, MoqTransport::WebSocket),
			(Transport::Tcp, MoqTransport::Tcp),
			(Transport::Tls, MoqTransport::Tls),
			(Transport::Unix, MoqTransport::Unix),
			(Transport::WebTransport, MoqTransport::WebTransport),
		] {
			assert_eq!(MoqTransport::from(transport), want);
		}
	}
}

/// An incoming MoQ session that can be accepted or rejected.
///
/// Origin arguments are captured when [`accept`](Self::accept) starts. A second
/// response fails with [`MoqError::AlreadyResponded`], or with the first one's error if it
/// failed, and calls after [`cancel`](Self::cancel) fail with [`MoqError::Cancelled`].
#[derive(uniffi::Object)]
pub struct MoqRequest {
	task: Task<RequestState>,
	transport: MoqTransport,
	url: Option<String>,
	path: String,
	query: Option<String>,
	peer_implementation: Option<String>,
}

impl MoqRequest {
	fn new(request: moq_tokio::server::Request, origins: MoqSessionOrigins) -> Arc<Self> {
		let transport = request.transport().into();
		let url = request.url().map(|u| u.to_string());
		let path = request.path().to_string();
		let query = request.query().map(str::to_string);
		let peer_implementation = request.peer_implementation().map(str::to_string);
		Arc::new(Self {
			task: Task::new(RequestState {
				request: OneShot::new(request),
				origins,
			}),
			transport,
			url,
			path,
			query,
			peer_implementation,
		})
	}

	/// Answer the request by closing its session with `error`.
	async fn refuse(&self, error: moq_net::SessionError) -> Result<(), MoqError> {
		self.task
			.run(move |state| async move {
				let (request, answering) = state.request.take()?;
				request.reject(error);
				answering.settle(Ok(()))
			})
			.await
	}
}

#[cfg(test)]
impl MoqRequest {
	/// Hold the request lock until `held` finishes.
	///
	/// `accept`/`reject` use the same `Task::run` path; a live handshake can
	/// finish before a queued accept samples the locked state.
	pub(crate) async fn hold_lock<F, Fut>(&self, held: F) -> Result<(), MoqError>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: std::future::Future<Output = ()> + Send + 'static,
	{
		self.task
			.run(move |state| async move {
				let _state = state;
				held().await;
				Ok(())
			})
			.await
	}
}

#[uniffi::export]
impl MoqRequest {
	/// The URL provided by the client, if any.
	pub fn url(&self) -> Option<String> {
		self.url.clone()
	}

	/// The query-free request path, or empty for the root/missing path.
	pub fn path(&self) -> String {
		self.path.clone()
	}

	/// The encoded request query without the leading `?`, if present.
	pub fn query(&self) -> Option<String> {
		self.query.clone()
	}

	/// The implementation the client advertised in its SETUP, such as
	/// `moq-py/0.6.0 moq-ffi/0.4.12 moq-net-rs/0.3.10`, or null when it advertised none.
	///
	/// Peer-controlled: use it for logs and rollout counts, never to authorize.
	pub fn peer_implementation(&self) -> Option<String> {
		self.peer_implementation.clone()
	}

	/// The network transport carrying this session.
	pub fn transport(&self) -> MoqTransport {
		self.transport
	}

	/// Complete the MoQ handshake and return the established session.
	///
	/// Missing sides inherit the server's configured origins, or become distinct fresh origins
	/// when the server has no origin configured. Pass a fresh origin for isolation, or the same
	/// fresh origin on both sides with [`MoqSessionOrigins::Shared`] to share it.
	/// Returns `AlreadyResponded` after a response, the response's error if it failed, and
	/// `Cancelled` after cancellation.
	pub async fn accept(&self, origins: MoqSessionOrigins) -> Result<Arc<MoqSession>, MoqError> {
		let transport = self.transport;
		// Foreign runtime threads can have a 512 KiB stack. Keep the transport
		// handshake out of the nested Task::run futures polled on that stack.
		self.task
			.run(move |state| {
				Box::pin(async move {
					let (request, answering) = state.request.take()?;
					// Materialize both origin sides so the session can publish/subscribe and the
					// FFI can hand back a publisher/consumer.
					let origins = origins.inherit(&state.origins);
					let (publish, subscribe) = crate::origin::resolve_pair(&origins);
					let session = request
						.with_publisher(&publish.inner)
						.with_subscriber(subscribe.inner.clone())
						.ok()
						.await
						.map_err(|err| crate::session::connect_failure(&err));
					answering.settle(
						session.map(|session| Arc::new(MoqSession::accepted(session, transport, publish, subscribe))),
					)
				})
			})
			.await
	}

	/// Reject the session with an application error code, sent verbatim in the app range.
	///
	/// Returns `AlreadyResponded` if the request was already answered, or that answer's error
	/// if it failed.
	pub async fn reject(&self, code: u16) -> Result<(), MoqError> {
		self.refuse(moq_net::SessionError::App(code)).await
	}

	/// Reject the session as unauthorized: its credentials don't grant what it asked for.
	///
	/// Returns `AlreadyResponded` if the request was already answered, or that answer's error
	/// if it failed.
	pub async fn reject_unauthorized(&self) -> Result<(), MoqError> {
		self.refuse(moq_net::SessionError::Unauthorized).await
	}

	/// Cancel any in-flight `accept()` or `reject()` call.
	///
	/// Terminal: an unanswered request is dropped here rather than when the handle is, which
	/// rejects the session.
	pub fn cancel(&self) {
		self.task.cancel();
	}
}

#[cfg(test)]
mod lifecycle_tests;
