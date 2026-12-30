//! The assembled relay: every startup step, in one place, in the right order.
//!
//! [`Relay::load`] turns a [`Config`] into the running pieces (server, auth,
//! cluster, stats, internal + web listeners), and [`Relay::run`] drives
//! them. `main.rs` is a thin wrapper over the two. [`Relay::builder`] is `load` for
//! an embedder with more to say than a [`Config`] can.
//!
//! # Why this is a type and not just `main`
//!
//! An embedder wanting the relay PLUS its own workers - extra routes on the web
//! server, an in-process recorder against [`cluster::Cluster::origin`], another listener
//! in its own `select!` - loads a [`Relay`], clones the handles it needs, mounts
//! routes, and calls [`Relay::run`]. The owner keeps the listeners, worker
//! threads, error propagation, and shutdown joins, so a new socket added here
//! cannot be dropped by a `..` pattern that still compiles.
//!
//! That distinction matters because this crate is consumed as a git dependency.
//! A caller who copies the sequence gets a step added here as a library update
//! with no call site on their end, and nothing says so: the config still parses,
//! nothing errors, and the feature reports as configured while doing nothing.
//! Calling `load` means a new step arrives with the update, and a reshaped API
//! is a compile error.

use std::{pin::Pin, task::Poll};

use anyhow::Context;
#[cfg(feature = "web")]
use axum::Router;

use crate::{Builder, Config, Connection, auth, auth::Admissions, cluster, shutdown};
#[cfg(feature = "web")]
use crate::{internal, web};

/// A handle that waits until a relay has finished startup.
#[derive(Clone)]
pub struct Ready {
	receiver: tokio::sync::watch::Receiver<Startup>,
}

impl Ready {
	/// Wait until `Relay::run` starts serving, or fail with its error if it exits first.
	pub async fn wait(mut self) -> anyhow::Result<()> {
		let startup = self
			.receiver
			.wait_for(|startup| !matches!(startup, Startup::Starting))
			.await
			.context("relay stopped before becoming ready")?;
		if let Startup::Failed(err) = &*startup {
			return Err(anyhow::anyhow!("{err}").context("relay stopped before becoming ready"));
		}
		Ok(())
	}
}

/// How far [`Relay::run`] got through startup.
#[derive(Clone)]
enum Startup {
	Starting,
	Serving,
	// The error's whole chain, since `run` returns the error itself.
	Failed(std::sync::Arc<str>),
}

/// A fully assembled relay: the owner of every listener, worker group, and
/// shutdown join.
///
/// The accessors borrow, and [`Self::run`] consumes the relay, so clone the
/// application handles ([`Self::cluster`], [`Self::auth`],
/// [`Self::shutdown`], [`Self::shutdown_trigger`]) first,
/// then mount extra routes with `with_web` or `with_internal` when `web` is enabled.
/// An application that decides admissions itself leaves `[auth]` empty and
/// takes [`Self::admissions`]. `run` is the serving loop; it returns after
/// [`shutdown::Trigger::start`] drains the sessions, with the sockets released
/// and the workers joined.
///
/// ```ignore
/// let relay = Relay::load(config).await?;
/// let origin = relay.cluster().origin.clone();
/// let trigger = relay.shutdown_trigger().clone();
/// let web = relay.web().routes().route("/hello", axum::routing::get(hello));
/// let running = tokio::spawn(relay.with_web(web).run());
/// // ... later, from any task:
/// trigger.start();
/// running.await??;
/// ```
pub struct Relay {
	ready: tokio::sync::watch::Sender<Startup>,
	// Keep the inspection snapshot out of every future that moves a Relay.
	config: Box<Config>,
	server: moq_tokio::Listener,
	auth: auth::Auth,
	/// The sessions the embedder decides, until it takes them. `None` when the
	/// config named a source; `run` refuses to start while this is still held.
	admissions: Option<Admissions>,
	cluster: cluster::Cluster,
	/// The cluster's origin and cache work, polled for as long as [`Self::run`]
	/// runs. `None` only once `run` took it.
	driver: Option<cluster::Driver>,
	#[cfg(feature = "web")]
	internal: internal::Internal,
	#[cfg(feature = "web")]
	web: web::Web,
	addr: Option<std::net::SocketAddr>,
	shutdown: shutdown::Observer,
	shutdown_trigger: shutdown::Trigger,
	/// Whether [`Self::run`] drains on the platform's shutdown signals itself, or leaves that to
	/// the embedder firing [`Self::shutdown_trigger`].
	signals: bool,
	/// Replacement for the default public router. `None` serves [`web::Web::routes`].
	#[cfg(feature = "web")]
	web_routes: Option<Router>,
	/// Replacement for the default ops router. `None` serves [`internal::Internal::routes`].
	#[cfg(feature = "web")]
	internal_routes: Option<Router>,
	/// Live sessions on this node, listed and nudged from the internal listener.
	sessions: crate::session::Registry,
	/// The thread-per-core QUIC workers, already bound and waiting to be split
	/// and run. `None` on the shared runtime, where `server` carries the QUIC
	/// listener instead.
	workers: Option<crate::handoff::Workers>,
	/// The io_uring QUIC workers, already bound and waiting for
	/// [`serve`](crate::uring::Spawned::serve). `None` unless `runtime.io_uring`
	/// is set, in which case they own the QUIC listen address instead of `workers`.
	#[cfg(uring)]
	uring: Option<crate::uring::Workers>,
	/// The cluster's own QUIC listener, requiring a client certificate. `None`
	/// unless `cluster.listen.bind` is set.
	peers: Option<moq_tokio::Listener>,
	/// The QUIC listener's demux, which every worker shares, until its WebRTC
	/// feed is taken. `None` for a stream-only relay.
	demux: Option<moq_tokio::quic::demux::Demux>,
	/// The same demux, which hands out one SRT feed at a time.
	srt: Option<moq_tokio::quic::demux::Demux>,
	/// The sockets this relay hands to the relay that replaces it. `None` unless
	/// `handoff.socket` is set.
	handoff: Option<crate::handoff::Handoff>,
	/// Each consumer holds the origin open for an embedder's final writes.
	flushing: kio::Producer<()>,
}

/// Keeps the relay's origin alive during graceful shutdown. See [`Relay::accepted_left`].
#[must_use = "keep this guard until the final writes are complete"]
pub struct DrainGuard {
	_flushing: kio::Consumer<()>,
}

impl Relay {
	/// Assemble a relay from its configuration alone: [`Self::builder`] with nothing added.
	pub fn load(config: Config) -> impl Future<Output = anyhow::Result<Self>> + Send {
		Self::builder(config).load()
	}

	/// Start from `config`, to add what no flag or file can say: crypto providers,
	/// certificate resolvers, a stats registry, and the like. Finish with
	/// [`Builder::load`].
	pub fn builder(config: Config) -> Builder {
		config.into()
	}

	pub(crate) async fn assemble(builder: Builder) -> anyhow::Result<Self> {
		let resolved = builder.resolve()?;
		let resolved_config = Box::new(resolved.config.clone());
		// A stream-only relay has no port to advertise; `Config::resolve` refused LAN
		// discovery for it.
		let pins_lan_fingerprint = resolved.pins_lan_fingerprint();
		let crate::config::Resolved {
			mut config,
			quic,
			tls: listen_tls,
			connect_tls,
			implementation,
			healthy,
			cluster_shutdown,
			cluster_provider,
			listen_cids,
			cluster_cids,
			sockets,
			stats,
			#[cfg(feature = "web")]
			https_hooks,
		} = resolved;
		config.quic = quic;
		config.listen.config.cids = listen_cids;
		let drain_timeout = config.drain_timeout();
		let node = config.cluster.node.clone().unwrap_or_default();
		// No `[auth]` source means the embedder decides: it takes the admissions
		// before `run`, which refuses to start if nobody did.
		let (auth, admissions) = match config.auth.is_empty() {
			true => {
				let (auth, admissions) = auth::Auth::embedded(node);
				(auth, Some(admissions))
			}
			false => {
				let client_ca = matches!(listen_tls.client_auth, moq_tokio::tls::ClientAuth::Roots { .. })
					|| !config.cluster.listen.root.is_empty();
				#[cfg(feature = "web")]
				let client_ca = client_ca || !config.web.https.root.is_empty();
				(config.auth.init(node, &connect_tls, client_ca)?, None)
			}
		};

		// Bind each transport to the same drain that will supervise its sessions.
		let (mut shutdown_trigger, shutdown) = shutdown::Observer::new(drain_timeout);
		shutdown_trigger.cluster = cluster_shutdown.map(|peers| peers.with_external(&shutdown));
		let peer_shutdown = shutdown_trigger.cluster.as_ref().unwrap_or(&shutdown);
		#[cfg(feature = "web")]
		let handshake_timeout = config.listen.config.resolved_timeout()?;

		// Before anything binds: a relay already serving hands over its sockets, or the
		// embedder supplied some, which every listener below takes in place of binding its own.
		let supplied_workers = sockets.has_workers();
		let mut sockets = crate::handoff::Sockets::open(&config.handoff, sockets).await?;

		// Bind the QUIC workers first: they own the listen address when configured,
		// so the server below must not also try to bind it.
		let io_uring = config.runtime.io_uring();

		// Load once for all workers and streams, leaving plaintext-only configurations
		// intact for the server to reject unused TLS settings.
		let mut listen = config.listen.config.clone();
		#[cfg(feature = "web")]
		let mut listen_tls = listen_tls;
		#[cfg(feature = "web")]
		if let Some(generated) = &https_hooks.generated {
			// Already generated, and HTTPS serves it even with no TLS listener here.
			listen.tls.generate.clear();
			listen_tls.generate.clear();
			listen_tls.identity = Some(generated.clone());
		}
		let served = config
			.serves_tls()
			.then(|| {
				listen.tls = Default::default();
				listen_tls.load()
			})
			.transpose()
			.context("check --listen-tls-cert, --listen-tls-key, --listen-tls-generate and --listen-tls-root")?;

		// A relay keeps the moq-transport object state it forwards across a moq-lite hop to
		// another relay. Only negotiated when both sides offer it, so other peers never see it.
		let relay = moq_tokio::server::Relay {
			ietf: true,
			..Default::default()
		};

		// Every port that takes MoQ sessions takes links too.
		let link = config.kixel.listen(
			config.quic.resolve().receive_window,
			config.limits.peer.quic.receive_window,
		)?;

		// Shared by whichever listener serves QUIC, so one feed and one set of counters
		// covers every worker.
		let demux = moq_tokio::quic::demux::Demux::default();

		let workers = match config.runtime.workers() {
			Some(worker) if !io_uring => {
				let mut server = moq_tokio::server::Config::default();
				server.listen = listen.clone();
				server.routing = config.listen.routing.clone();
				server.relay = relay.clone();
				server.tls = served.clone();
				server.implementation = Some(implementation.clone());
				server.quic = config.quic.clone();
				server.admission = shutdown.admission.clone();
				server.demux = demux.clone();
				server.link = link;
				let workers = sockets.workers(server, worker);
				Some(workers.with_context(|| {
					if supplied_workers {
						return "failed to start the QUIC workers on the supplied sockets".to_string();
					}
					format!(
						"failed to start the QUIC workers at {} (set runtime.workers = \"shared\" if reuseport steering is unavailable)",
						config
							.listen
							.config
							.bind
							.clone()
							.unwrap_or(moq_tokio::listen::Bind::Addr(moq_tokio::server::DEFAULT_BIND))
					)
				})?)
			}
			_ => None,
		};

		// What the rest of setup reads off the group, so it has one shape whether or
		// not a QUIC backend gave us one to read.
		let workers_addr = workers.as_ref().map(moq_tokio::worker::Workers::local_addr);
		let workers_certificates = workers.as_ref().map(moq_tokio::worker::Workers::certificates);

		#[cfg(uring)]
		let uring = match config.runtime.workers() {
			Some(worker) if io_uring => {
				let mut server = moq_tokio::server::Config::default();
				server.listen = listen.clone();
				server.routing = config.listen.routing.clone();
				server.relay = relay.clone();
				server.quic = config.quic.clone();
				server.tls = served.clone();
				server.implementation = Some(implementation.clone());
				server.demux = demux.clone();
				server.link = link;
				Some(
					crate::uring::Workers::bind(server, worker, &mut sockets)
						.context("failed to start the io_uring QUIC workers")?,
				)
			}
			_ => None,
		};

		#[cfg(uring)]
		let quic_owned_elsewhere = workers_addr.is_some() || uring.is_some();
		#[cfg(not(uring))]
		let quic_owned_elsewhere = workers_addr.is_some();

		let mut server_config = moq_tokio::server::Config::default();
		if let Some(addr) = listen.tcp.bind {
			server_config.streams.tcp = sockets.tcp(crate::handoff::Role::Tcp, addr)?;
		}
		#[cfg(unix)]
		if let Some(path) = &listen.unix.bind {
			server_config.streams.unix = sockets.unix(crate::handoff::Role::Unix, path)?;
		}
		if !quic_owned_elsewhere && listen.serves_quic() {
			server_config.udp = sockets.udp(crate::handoff::Role::Quic)?;
		}
		server_config.listen = listen;
		server_config.routing = config.listen.routing.clone();
		server_config.relay = relay;
		server_config.tls = served;
		server_config.implementation = Some(implementation.clone());
		server_config.quic = config.quic.clone();
		server_config.admission = shutdown.admission.clone();
		server_config.demux = demux.clone();
		server_config.link = link;
		let server = match quic_owned_elsewhere {
			true => server_config.init_streams()?,
			false => server_config.init()?,
		};

		// The cluster's own listener, on the shared runtime whichever backend serves
		// the public port: its peers are few, and it has its own identity to serve.
		let peers = match config
			.cluster
			.listen
			.server(&config.listen.config, cluster_provider, cluster_cids)
		{
			Some((listen, tls, relay)) => {
				let mut peers = moq_tokio::server::Config::default();
				peers.listen = listen;
				peers.relay = relay;
				peers.implementation = Some(implementation.clone());
				peers.quic = config.quic.clone();
				peers.admission = peer_shutdown.admission.clone();
				peers.link = link;
				peers.udp = sockets.udp(crate::handoff::Role::Cluster)?;
				let peers = tls.load().map_err(moq_tokio::Error::from).and_then(|tls| {
					peers.tls = Some(tls);
					peers.init()
				});
				Some(peers.context(
					"failed to start the cluster listener (--cluster-listen-cert, --cluster-listen-key, --cluster-listen-root)",
				)?)
			}
			None => None,
		};

		// `None` for a stream-only server (no QUIC).
		#[cfg(uring)]
		let uring_addr = uring.as_ref().map(crate::uring::Workers::local_addr);
		#[cfg(not(uring))]
		let uring_addr: Option<std::net::SocketAddr> = None;
		let addr = workers_addr.or(uring_addr).or_else(|| server.local_addr());

		// A stream-only relay has no UDP port to share.
		let demux = addr.is_some().then_some(demux);

		let cache = config.cache.init()?;
		// Whichever worker group owns QUIC holds the certificates; the shared
		// server then has none of its own.
		#[cfg(uring)]
		let uring_certificates = uring.as_ref().map(crate::uring::Workers::certificates);
		#[cfg(not(uring))]
		let uring_certificates: Option<moq_tokio::tls::Certificates> = None;
		let certificates = match (workers_certificates, uring_certificates) {
			(Some(certificates), _) => certificates,
			(None, Some(certificates)) => certificates,
			(None, None) => server.certificates(),
		};
		let advertise = addr.map(|addr| {
			let advertise = crate::cluster::LanAdvertise::new(addr.port());
			match certificates.fingerprints().into_iter().next() {
				Some(fingerprint) if pins_lan_fingerprint => advertise.with_fingerprint(fingerprint),
				_ => advertise,
			}
		});
		let mut cluster_options = cluster::Options::new(config.cluster)
			.with_cache(cache)
			.with_stats(stats);
		cluster_options.kixel = config.kixel;
		cluster_options.implementation = Some(implementation.clone());
		cluster_options.client = config.limits.client;
		cluster_options.peer = config.limits.peer;
		cluster_options.shutdown = Some(peer_shutdown.clone());
		let (cluster, driver) = cluster::Cluster::new(cluster_options)?;
		let mut client = moq_tokio::client::Config::default();
		client.connect = config.connect;
		client.connect.tls = Default::default();
		client.tls = Some(connect_tls);
		client.implementation = Some(implementation.clone());
		client.healthy = healthy;
		client.quic = config.quic.clone();
		let mut cluster = cluster.with_connect(client);
		cluster.shared_mut().handoff = config.handoff.socket.is_some();
		// Every cluster dial leaves from the socket peers reach this node at, so a NAT in
		// front of it admits their replies and dials alike: the cluster port when there is
		// one, else the QUIC port. The io_uring workers own theirs, so without a cluster
		// port their relay's dials bind `[connect]`'s own socket.
		let dialer = peers
			.as_ref()
			.and_then(moq_tokio::Server::dialer)
			.or_else(|| workers.as_ref().map(moq_tokio::worker::Workers::dialer))
			.or_else(|| server.dialer());
		if let Some(dialer) = dialer {
			cluster = cluster.with_dialer(dialer);
		}
		if let Some(advertise) = advertise {
			cluster = cluster.with_advertise(advertise);
		}

		// The same identity serves QUIC and `tls://`, so it is reported under QUIC unless
		// the relay is stream-only. Without either there is no certificate to report.
		#[cfg(feature = "web")]
		let tls_acceptor = server.tls_acceptor();
		#[cfg(all(feature = "web", feature = "metrics"))]
		let served = match (addr, &tls_acceptor) {
			(Some(_), _) => Some(("quic", certificates.clone())),
			(None, Some(_)) => Some(("tcp", certificates.clone())),
			(None, None) => None,
		};

		let sessions = crate::session::Registry::new();
		let (ready, _) = tokio::sync::watch::channel(Startup::Starting);
		#[cfg(feature = "web")]
		let web = {
			let http = match config.web.http.listen {
				Some(addr) => sockets.tcp(crate::handoff::Role::WebHttp, addr)?,
				None => None,
			};
			let https = match config.web.https.listen {
				Some(addr) => sockets.tcp(crate::handoff::Role::WebHttps, addr)?,
				None => None,
			};
			let web = web::Builder::new(auth.clone(), cluster.clone(), certificates, config.web)
				.with_shutdown(shutdown.clone())
				.with_listen(&config.listen.config)?
				.with_ietf()
				.with_implementation(implementation)
				.with_hooks(https_hooks)
				.with_quic(&config.quic)
				.with_sessions(sessions.clone())
				.with_tls_acceptor(tls_acceptor)
				.build();
			web.with_bound(http, https)?.bind()?
		};
		// `bind`, not `listen`: the TCP/Unix accept loops handshake as soon as
		// they run, and `load` is not yet willing to take a session. `run`
		// starts them on its first accept.
		let server = server.bind().await.context("failed to bind listeners")?;
		let peers = match peers {
			Some(peers) => Some(peers.bind().await.context("failed to bind the cluster listener")?),
			None => None,
		};

		// Internal (ops) listener (plain HTTP, opt-in via `--internal-listen`) for
		// /metrics + /health + /nodes, separate from the customer-facing web server. No-op
		// when unconfigured. Every listener that performs a real accept(2) reports here,
		// web and stream alike: a stream-only relay has no web listener at all, and the
		// point is that whichever socket goes quiet is the one a scrape can see.
		#[cfg(feature = "web")]
		let internal = {
			let held = match config.internal.listen {
				Some(addr) => sockets.tcp(crate::handoff::Role::Internal, addr)?,
				None => None,
			};
			let internal = internal::Internal::new(config.internal, cluster.stats.clone())
				.with_bound(held)?
				.with_timeout(handshake_timeout)
				.with_cluster(&cluster)
				.with_sessions(sessions.clone())
				.with_shutdown(peer_shutdown.clone());
			#[cfg(feature = "metrics")]
			let tokio_metrics = match &workers {
				Some(workers) => workers.metrics().to_vec(),
				None => server.quic_metrics().into_iter().collect(),
			};
			#[cfg(feature = "metrics")]
			let internal = internal
				.with_listeners(web.accept_health())
				.with_listeners(server.accept_health())
				.with_tokio(tokio_metrics)
				.with_certificates(served)
				.with_certificates(web.https_certificates().map(|certs| ("https", certs)))
				.with_certificates(peers.as_ref().map(|peers| ("cluster", peers.certificates())))
				.with_demux(demux.as_ref().map(|demux| demux.counters().clone()));
			// Bound but not yet serving: registering here (rather than after the
			// threads start) is what gives every worker a series from the first
			// scrape, including one that is about to fail setup.
			#[cfg(all(uring, feature = "metrics"))]
			let internal = match uring.as_ref() {
				Some(uring) => internal.with_uring(uring.metrics()),
				None => internal,
			};
			internal.bind()?
		};

		// Last, once every listener holds its socket: the handoff socket itself.
		let handoff = sockets.finish()?;

		// `kind` so the QUIC line is distinguishable from the web listeners', which
		// log the same way from `web::Web::serve` and may sit on a different port.
		match addr {
			Some(addr) => tracing::info!(%addr, kind = "quic", "listening"),
			None => tracing::info!("listening (stream transports only)"),
		}
		if let Some(addr) = peers.as_ref().and_then(moq_tokio::Listener::local_addr) {
			tracing::info!(%addr, kind = "cluster", "listening");
		}

		Ok(Relay {
			ready,
			config: resolved_config,
			server,
			peers,
			auth,
			admissions,
			cluster,
			driver: Some(driver),
			#[cfg(feature = "web")]
			internal,
			#[cfg(feature = "web")]
			web,
			addr,
			shutdown,
			shutdown_trigger,
			signals: true,
			#[cfg(feature = "web")]
			web_routes: None,
			#[cfg(feature = "web")]
			internal_routes: None,
			sessions,
			workers,
			#[cfg(uring)]
			uring,
			srt: demux.clone(),
			demux,
			handoff,
			flushing: kio::Producer::new(()),
		})
	}

	/// A handle that waits for [`Self::run`] to finish startup.
	pub fn ready(&self) -> Ready {
		Ready {
			receiver: self.ready.subscribe(),
		}
	}

	/// The resolved configuration used to assemble this relay.
	pub fn config(&self) -> &Config {
		&self.config
	}

	/// The cluster listener's bound address, or `None` unless `cluster.listen.bind` is set.
	pub fn cluster_addr(&self) -> Option<std::net::SocketAddr> {
		self.peers.as_ref().and_then(moq_tokio::Listener::local_addr)
	}

	/// The QUIC bind address, or `None` for a stream-only relay (no QUIC).
	pub fn quic_addr(&self) -> Option<std::net::SocketAddr> {
		self.addr
	}

	/// The actual bound HTTP and HTTPS addresses, including ephemeral ports.
	#[cfg(feature = "web")]
	pub fn web_addrs(&self) -> web::Addrs {
		self.web.addrs()
	}

	/// The bound plain TCP (qmux) address, or `None` when `listen.tcp.bind` is unset.
	pub fn tcp_addr(&self) -> Option<std::net::SocketAddr> {
		self.server.tcp_local_addr()
	}

	/// Where every session's grant comes from: the auth server, the static public
	/// grant, or the embedder answering [`Self::admissions`]. Clone it to admit
	/// your own listeners' sessions the same way.
	pub fn auth(&self) -> &auth::Auth {
		&self.auth
	}

	/// The sessions to decide when `[auth]` names no source: take them before
	/// [`Self::run`] and answer each [`Admission`](crate::auth::Admission). `None` when
	/// the config named a source, or once taken.
	pub fn admissions(&mut self) -> Option<Admissions> {
		self.admissions.take()
	}

	/// The WebRTC media path (ICE, DTLS, and RTP) arriving on the QUIC port,
	/// for an embedder's WebRTC stack to serve and answer through the same port.
	///
	/// Until it is taken, and once it is dropped, that traffic is
	/// dropped and counted. `None` once taken, or for a stream-only relay, which has
	/// no such port.
	pub fn webrtc(&mut self) -> Option<moq_tokio::quic::demux::WebRtc> {
		self.demux.take().map(|demux| demux.webrtc())
	}

	/// SRT arriving on the QUIC port, for an embedder's SRT listener (`moq_srt::Server::feed`)
	/// to serve and answer through the same port: each caller's handshake request, then its
	/// session once the listener pins it.
	///
	/// Until it is taken, and once it is dropped, that traffic is dropped and counted.
	/// `None` while a feed taken earlier on the same listening sockets is alive, or for a
	/// stream-only relay.
	pub fn srt(&self) -> Option<moq_tokio::quic::demux::Srt> {
		self.srt.as_ref().and_then(moq_tokio::quic::demux::Demux::srt)
	}

	/// The RTMP and RTMPS connections the public web listeners classify, for the
	/// embedder to serve; see [`web::Web::rtmp`]. Untaken, they are logged and closed.
	/// `None` once taken.
	#[cfg(feature = "web")]
	pub fn rtmp(&mut self) -> Option<web::rtmp::Incoming> {
		self.web.rtmp()
	}

	/// The shared cluster: the origin every session and peer publishes into.
	pub fn cluster(&self) -> &cluster::Cluster {
		&self.cluster
	}

	/// Reserve time for final writes before [`Self::run`] closes the cluster origin.
	///
	/// Take this future before starting `run`. It resolves once the final drain has
	/// started and accepted sessions and public HTTP responses have ended or
	/// reached their deadline. With
	/// [`Builder::with_cluster_shutdown`] it waits for both clients and peers.
	/// Dialed links can still carry subscriptions to the final frames.
	///
	/// Keep the guard while calling `moq_stats::Producer::finish` and awaiting
	/// its publisher. Dropping the future or guard releases the reservation.
	/// The final drain deadline bounds the wait. If `run` fails without draining,
	/// discard the future.
	pub fn accepted_left(&self) -> impl Future<Output = DrainGuard> + Send + 'static {
		let shutdown = self.shutdown_trigger.cluster.as_ref().unwrap_or(&self.shutdown).clone();
		let guard = DrainGuard {
			_flushing: self.flushing.consume(),
		};
		async move {
			shutdown.accepted_left().await;
			guard
		}
	}

	/// Graceful shutdown for public listeners and, by default, cluster peers.
	pub fn shutdown(&self) -> &shutdown::Observer {
		&self.shutdown
	}

	/// Starts graceful shutdown. By default even sessions accepted during the
	/// drain receive a GOAWAY. With [`Builder::with_cluster_shutdown`], new external
	/// connections are refused immediately and peers drain separately.
	/// Clone the trigger before [`Self::run`] consumes the relay.
	pub fn shutdown_trigger(&self) -> &shutdown::Trigger {
		&self.shutdown_trigger
	}

	/// The customer-facing web surface. Call [`web::Web::routes`] and hand the
	/// result of merging your own routes to [`Self::with_web`].
	#[cfg(feature = "web")]
	pub fn web(&self) -> &web::Web {
		&self.web
	}

	/// The internal (ops) surface: `/metrics`, `/health`, `/ready`, `/nodes`, `/sessions`.
	/// Call [`internal::Internal::routes`] and hand extras to [`Self::with_internal`].
	#[cfg(feature = "web")]
	pub fn internal(&self) -> &internal::Internal {
		&self.internal
	}

	/// Live sessions on this node. Clone it onto an embedder's own listeners so
	/// they register too, and onto any extra ops routes that list or nudge them.
	pub fn sessions(&self) -> &crate::session::Registry {
		&self.sessions
	}

	/// Observe established connections and routes without subscribing or sampling.
	/// Take this before [`Self::run`]. Each clone has its own change cursor.
	pub fn activity(&self) -> crate::session::activity::Handle {
		crate::session::activity::Handle::new(&self.sessions, &self.cluster.shared.inspection)
	}

	/// Report embedder-owned listeners at the relay's `/metrics` endpoint.
	#[must_use = "the relay with the extra listeners is returned"]
	#[cfg(all(feature = "web", feature = "metrics"))]
	pub fn with_listeners(mut self, health: impl IntoIterator<Item = moq_tokio::accept::Health>) -> Self {
		self.internal = self.internal.with_listeners(health);
		self
	}

	/// Serve `routes` on the public HTTP/HTTPS listeners instead of the
	/// relay's default router.
	///
	/// Build `routes` from [`web::Web::routes`] plus whatever the
	/// application nests or merges; this replaces the router, so a bare
	/// `Router::new()` drops every built-in route (health, ready, certificate
	/// fingerprint, announced, fetch, WebSocket). [`Self::run`] still owns the
	/// listeners.
	#[must_use = "the relay with the extra routes is returned"]
	#[cfg(feature = "web")]
	pub fn with_web(mut self, routes: Router) -> Self {
		self.web_routes = Some(routes);
		self
	}

	/// Serve `routes` on the internal (ops) listener instead of the relay's
	/// default ops router.
	///
	/// Build `routes` from [`internal::Internal::routes`] plus extras;
	/// this replaces the router, so a bare `Router::new()` drops `/metrics`,
	/// `/health`, `/ready`, `/nodes`, and `/sessions`. [`Self::run`] still owns the listener.
	#[must_use = "the relay with the extra routes is returned"]
	#[cfg(feature = "web")]
	pub fn with_internal(mut self, routes: Router) -> Self {
		self.internal_routes = Some(routes);
		self
	}

	/// Whether [`Self::run`] starts the drain on the platform's shutdown signals. Defaults to
	/// `true`; pass `false` when the application owns the signals and fires
	/// [`Self::shutdown_trigger`] itself, e.g. after withdrawing the node from DNS.
	/// Unix listens for SIGINT and SIGTERM. Windows listens for Ctrl-C, Ctrl-Break,
	/// console close, and system shutdown through [`shutdown::Signals`].
	///
	/// `run` installs the handlers just before it serves, once its startup can no
	/// longer fail, so a signal before that takes its default action.
	/// They stay installed for the life of the process,
	/// since tokio never removes one, even after `run` fails.
	#[must_use = "the relay with the signal choice is returned"]
	pub fn with_signals(mut self, signals: bool) -> Self {
		self.signals = signals;
		self
	}

	/// Serve until something fails or shutdown completes: accept sessions, run
	/// the cluster, and serve both HTTP surfaces. Notifies systemd once
	/// everything is up. Returns once a drain started by a signal (see
	/// [`Self::with_signals`]) or [`shutdown::Trigger::start`] ends, as soon as
	/// every session has left and every public HTTP response has ended, or at the
	/// drain deadline, with every listener released and every worker joined. With
	/// [`Builder::with_cluster_shutdown`], waits for both drains, keeping the cluster
	/// running between them.
	///
	/// This is also the embedding loop. With `web`, mount extra routes via
	/// `with_web` or `with_internal` before calling this. Cloned handles outlive it.
	pub fn run(mut self) -> impl Future<Output = anyhow::Result<()>> + Send {
		// Held past `run_inner`, so a waiter sees the failure before the close.
		let ready = self.ready.clone();
		// Polled beside everything `run_inner` does, startup and teardown included. A
		// panic is reported like any critical task's, so the cluster's `run` returns
		// it and `run_inner` still tears down on the way out.
		let mut driver = self.driver.take().expect("only run takes the driver");
		let cluster = self.cluster.clone();
		let critical = cluster.shared.critical.clone();
		let driving = kio::wait(move |waiter| {
			if let Poll::Ready(Err(err)) = driver.poll(waiter) {
				critical.fail(err);
			}
			Poll::<std::convert::Infallible>::Pending
		});
		// Built and boxed here rather than in the async block below, whose poll
		// frame stays on the stack while serving: a debug build would reserve room
		// there for this large state machine, as it would in the caller for the
		// returned future were it not boxed too. `dyn` keeps the proof that the
		// returned future is `Send` from walking every await in `run_inner`.
		let inner: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> = Box::pin(self.run_inner());
		Box::pin(async move {
			let result = tokio::select! {
				biased;
				result = inner => result,
				never = driving => match never {},
			};
			if let Err(err) = &result {
				// A handle may have reserved a dial port before startup failed, before
				// run_inner reached its normal teardown.
				cluster.close().await;
				ready.send_if_modified(|startup| {
					let starting = matches!(startup, Startup::Starting);
					if starting {
						*startup = Startup::Failed(format!("{err:#}").into());
					}
					starting
				});
			}
			result
		})
	}

	async fn run_inner(self) -> anyhow::Result<()> {
		let Relay {
			ready,
			mut server,
			mut peers,
			auth,
			admissions,
			cluster,
			#[cfg(feature = "web")]
			internal,
			#[cfg(feature = "web")]
			web,
			shutdown,
			shutdown_trigger,
			signals,
			#[cfg(feature = "web")]
			web_routes,
			#[cfg(feature = "web")]
			internal_routes,
			sessions,
			workers,
			#[cfg(uring)]
			uring,
			mut handoff,
			flushing,
			..
		} = self;

		#[cfg(feature = "web")]
		let web_routes = web_routes.unwrap_or_else(|| web.routes());
		#[cfg(feature = "web")]
		let internal_routes = internal_routes.unwrap_or_else(|| internal.routes());

		// Nobody configured and nobody took over: refuse before binding is
		// reported ready, the way a missing source refuses a binary.
		anyhow::ensure!(
			admissions.is_none(),
			"no --auth-url or --auth-public configured; nobody can authenticate (an embedder decides by taking Relay::admissions)"
		);

		// As early as it can be, so the routes of the relay this one replaces are here by
		// the time a cluster peer moves over from it.
		if let Some(handoff) = handoff.as_mut()
			&& shutdown.deadline().is_none()
		{
			handoff.link(&cluster);
		}

		// Validate the cluster and bind its LAN advertisement before claiming to be
		// ready: the `cluster.run()` below is first polled after the notify, so a bad
		// key or an mDNS failure would otherwise release the units depending on a
		// relay that is about to exit.
		let started = cluster.clone().start().await.context("cluster failed to start")?;

		// Before the readiness notify, for the same reason the cluster starts
		// before it: an unsupported kernel, a refused ring, or a certificate
		// identity rustls will not load fails here, and reporting ready first would
		// release the units depending on a relay that is about to exit.
		#[cfg(all(uring, feature = "jemalloc", unix))]
		let worker_heap = uring.as_ref().map(crate::uring::Workers::heap);
		#[cfg(all(feature = "jemalloc", unix))]
		let worker_runtimes = workers.as_ref().map(moq_tokio::worker::Workers::runtimes);

		#[cfg(uring)]
		let mut uring = uring
			.map(|uring| {
				uring
					.spawn(cluster.clone(), auth.clone(), shutdown.clone(), sessions.clone())
					.context("failed to start the io_uring QUIC workers")
			})
			.transpose()?;

		if let Some(peers) = &shutdown_trigger.cluster
			&& peers.deadline().is_some()
		{
			shutdown_trigger.start();
		}

		// Take every new QUIC handshake from the relay this one replaces: the workers
		// are bound, so what arrives queues until they serve just below. Not once this
		// relay is itself stopping.
		if let Some(handoff) = handoff.as_ref()
			&& shutdown.deadline().is_none()
		{
			handoff.steer_here()?;
		}

		// After the last step that can fail, since a handler outlives a
		// failed `run`, and before anything accepts a session a signal would kill
		// without a GOAWAY.
		// Nothing awaits from here to the drain below, so a signal caught in between
		// starts the drain at its first poll, as one just after READY would.
		let mut handlers = signals.then(shutdown::Signals::new).transpose()?;
		// Before READY too, which is when a stand-in starts passing SIGUSR2 on.
		#[cfg(unix)]
		let left = match signals && handoff.is_some() {
			true => Some(
				tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined2())
					.context("failed to listen for SIGUSR2")?,
			),
			false => None,
		};

		#[cfg(uring)]
		if let Some(uring) = uring.as_mut() {
			uring.serve();
		}

		// An embedder that already stopped the relay gets a drain, not a READY.
		let mut took = None;
		if shutdown.deadline().is_none() {
			// The relay this one replaces stops accepting and drains once this one has its
			// routes, which READY does not wait for: this one serves already. The other's
			// stream and web listeners are this relay's too, so either may accept until then.
			took = handoff.as_mut().map(|handoff| handoff.took(shutdown.clone()));
			ready.send_replace(Startup::Serving);

			#[cfg(unix)]
			// Notify systemd that we're ready after all initialization is complete
			let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
		}

		#[cfg(all(feature = "jemalloc", unix))]
		let jemalloc = async move {
			#[cfg(uring)]
			if let Some(heap) = worker_heap {
				return moq_tokio::jemalloc::run_with_workers(heap).await;
			}
			match worker_runtimes {
				Some(workers) => {
					moq_tokio::jemalloc::run_with_workers(|| {
						let tasks = workers.iter().map(|w| w.metrics().num_alive_tasks() as u64).sum();
						(tasks, None)
					})
					.await
				}
				None => moq_tokio::jemalloc::run().await,
			}
		};
		#[cfg(not(all(feature = "jemalloc", unix)))]
		let jemalloc = std::future::pending::<anyhow::Result<()>>();

		#[cfg(uring)]
		let uring_serving = uring.is_some();
		#[cfg(uring)]
		let uring_failed = {
			let uring = uring.as_mut();
			async move {
				match uring {
					Some(uring) => uring.failed().await,
					None => std::future::pending().await,
				}
			}
		};
		#[cfg(not(uring))]
		let uring_failed = std::future::pending::<anyhow::Error>();

		// Each worker serves from its own thread, so the future built here only
		// reports the outcome. The group owns those threads and ends serving
		// when the first member finishes, so it has to outlive the loop below
		// and is torn down after it.
		let mut workers = workers.map(|workers| workers.split());

		// Pends forever with no workers, so it composes into the `select!` either
		// way. A worker only stops on error or on shutdown, so the first one to
		// finish ends the relay the same way the shared accept loop does.
		let quic_workers = {
			let mut running = futures_util::stream::FuturesUnordered::new();
			if let Some(workers) = workers.as_mut() {
				for member in workers.members() {
					let index = member.index();
					let cluster = cluster.clone();
					let auth = auth.clone();
					let worker_shutdown = shutdown.clone();
					let sessions = sessions.clone();
					let task = member.serve(move |server| serve(server, cluster, auth, worker_shutdown, sessions));
					running.push(async move {
						match task.await {
							Ok(res) => res.with_context(|| format!("QUIC worker {index} failed")),
							Err(err) => Err(anyhow::Error::new(err).context(format!("QUIC worker {index} stopped"))),
						}
					});
				}
			}

			async move {
				use futures_util::StreamExt;
				match running.next().await {
					Some(res) => res,
					None => std::future::pending().await,
				}
			}
		};

		let has_workers = workers.is_some();

		// With the QUIC listener owned by a worker group, the shared server has
		// only the `tcp`/`unix` stream listeners left, and a config with none
		// of those has nothing to accept: its loop would fail with
		// `NoBackend` immediately and take the healthy relay down. Only wait for shutdown.
		#[cfg(uring)]
		let quic_on_workers = has_workers || uring_serving;
		#[cfg(not(uring))]
		let quic_on_workers = has_workers;
		// Set once the relay replacing this one serves: every accept loop stops, since
		// that relay accepts on the same sockets, and the drain starts.
		let (handed_tx, handed) = tokio::sync::watch::channel(false);

		// A handoff also passes the ops listener on. An external drain only
		// retires the public stream and web listeners.
		let stop_external = || {
			let handed = handed.clone();
			let mut external = shutdown.clone();
			let separate = shutdown_trigger.cluster.is_some();
			async move {
				tokio::select! {
					() = handed_set(handed) => {},
					() = external.started(), if separate => {},
				}
			}
		};

		let stop_streams = stop_external();
		let stream_drain = shutdown_trigger.clone();
		let serve_shared = Box::pin(async {
			let listening = !quic_on_workers || !server.accept_health().is_empty();
			// Keep the large accept loop off the Windows main stack.
			tokio::select! {
				biased;
				() = stop_streams => {}
				res = Box::pin(serve_listening(&mut server, &cluster, &auth, &shutdown, &sessions)), if listening => return res,
			}
			retire_streams(&mut server, &stream_drain).await;
			// Keep refusing QUIC handshakes on the shared socket. It can
			// also carry cluster dials and demultiplexed traffic.
			if server.local_addr().is_some() {
				return Box::pin(serve_listening(&mut server, &cluster, &auth, &shutdown, &sessions)).await;
			}
			std::future::pending().await
		});

		// Pends without a cluster listener. Handoff refuses one, so nothing hands it on.
		let peer_shutdown = shutdown_trigger.cluster.as_ref().unwrap_or(&shutdown).clone();
		let serve_peers = Box::pin(async {
			match peers.as_mut() {
				Some(peers) => Box::pin(serve_listening(peers, &cluster, &auth, &peer_shutdown, &sessions)).await,
				None => std::future::pending().await,
			}
		});

		let handoff = {
			let drain = shutdown_trigger.clone();
			let window = shutdown.drain_timeout;
			let cluster = cluster.clone();
			async move {
				let Some(handoff) = handoff else {
					return std::future::pending().await;
				};
				let events = crate::handoff::Events {
					cluster,
					handed: handed_tx,
					drain,
					#[cfg(unix)]
					left,
					window,
				};
				match Box::pin(handoff.run(events)).await {
					Ok(never) => match never {},
					Err(err) => Err::<(), _>(err),
				}
			}
		};
		// Box the large serving futures: a debug build copies each one into this poll's
		// stack frame several times, and an embedder's main thread pays for that frame.
		let mut running = Box::pin(started.run());
		#[cfg(feature = "web")]
		let (serve_web, serve_internal) = (
			Box::pin(until_stopped(stop_external(), web.serve(web_routes))),
			Box::pin(until_stopped(
				handed_set(handed.clone()),
				internal.serve(internal_routes),
			)),
		);
		#[cfg(not(feature = "web"))]
		let (serve_web, serve_internal) = (
			std::future::pending::<anyhow::Result<()>>(),
			std::future::pending::<anyhow::Result<()>>(),
		);

		// The other relay takes ownership of our generation's IDs on EOF. Keep the
		// control stream open until both kinds of QUIC workers have stopped.
		let mut handoff = Box::pin(handoff);
		let result = tokio::select! {
			Err(err) = &mut running => Err(err).context("cluster failed"),
			Err(err) = serve_web => Err(err).context("web server failed"),
			Err(err) = serve_internal => Err(err).context("internal server failed"),
			Err(err) = serve_shared => Err(err).context("server failed"),
			Err(err) = serve_peers => Err(err).context("cluster listener failed"),
			Err(err) = &mut handoff => Err(err).context("handoff failed"),
			Err(err) = quic_workers => Err(err).context("QUIC workers failed"),
			err = uring_failed => Err(err).context("io_uring QUIC workers failed"),
			Err(err) = jemalloc => Err(err).context("jemalloc profiler failed"),
			// Joined, so a relay stopped as soon as it is READY still has the one it replaces drain.
			_ = async {
				tokio::join!(
					drain(shutdown_trigger, shutdown.clone(), handlers.as_mut(), flushing),
					futures_util::future::OptionFuture::from(took),
				)
			} => Ok(()),
			else => Ok(()),
		};

		// Issue the client close before cancellation drops live connections.
		// Release the dial tasks before waiting for their shutdown.
		let closing = cluster.begin_close();
		drop(running);
		teardown(Teardown {
			closing,
			server,
			peers,
			workers,
			#[cfg(uring)]
			uring,
		})
		.await;
		drop(handoff);

		result
	}
}

/// What [`teardown`] releases once serving ends.
struct Teardown<C> {
	closing: C,
	server: moq_tokio::Listener,
	peers: Option<moq_tokio::Listener>,
	workers: Option<crate::handoff::WorkerGroup>,
	#[cfg(uring)]
	uring: Option<crate::uring::Spawned>,
}

/// Release the listeners and workers in order once serving ends.
///
/// A plain function building a boxed future, so the large shutdown futures occupy
/// this short-lived frame instead of `run_inner`'s poll frame, which a debug build
/// sizes for every future it awaits and keeps on the stack while serving.
fn teardown<C: Future<Output = ()> + Send + 'static>(t: Teardown<C>) -> Pin<Box<impl Future<Output = ()> + Send>> {
	Box::pin(async move {
		step("cluster.close", t.closing).await;

		// Dropping the listener would leave its QUIC socket open until the
		// endpoint's closing connections finish in the background, past `run`.
		step("server.close", t.server.close()).await;
		if let Some(peers) = t.peers {
			step("peers.close", peers.close()).await;
		}

		// Explicitly, so the joins land on the blocking pool rather than on the
		// executor thread this future happens to be running on.
		if let Some(workers) = t.workers {
			step("workers.shutdown", workers.shutdown()).await;
		}
		#[cfg(uring)]
		if let Some(uring) = t.uring {
			step("uring.shutdown", uring.shutdown()).await;
		}
	})
}

/// How long a step of the teardown runs before it is logged as still going.
const STEP_STALL: std::time::Duration = std::time::Duration::from_secs(5);

/// Run one step of the teardown, logging once if it outlasts [`STEP_STALL`] so a relay that does
/// not exit says which step it is in. Only a log: the step is never cut short.
async fn step<T>(name: &'static str, step: impl Future<Output = T>) -> T {
	tokio::pin!(step);
	tokio::select! {
		out = &mut step => return out,
		() = kio::clock::sleep(STEP_STALL) => {}
	}
	tracing::warn!(step = name, "shutdown step is still running");
	step.await
}

/// Drop the listener at handoff or the external drain. Already accepted
/// connections run as tasks of their own.
#[cfg(feature = "web")]
async fn until_stopped<T>(
	stop: impl Future<Output = ()>,
	serve: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
	tokio::select! {
		biased;
		() = stop => {}
		res = serve => return res,
	}
	std::future::pending().await
}

/// GOAWAY can send a client straight back to the shared listener. Join the
/// old accept loops first so they cannot take and cancel that handshake.
async fn retire_streams(server: &mut moq_tokio::Listener, drain: &shutdown::Trigger) {
	server.close_streams().await;
	drain.start();
}

/// A relay without handoff drops its sender without ever handing over.
async fn handed_set(mut handed: tokio::sync::watch::Receiver<bool>) {
	if handed.wait_for(|handed| *handed).await.is_err() {
		std::future::pending().await
	}
}

/// Log how a drain phase ended. The final drain (`phase == None`) logs `; exiting`.
fn log_drained(phase: Option<&str>, drained: shutdown::Drained) {
	match (phase, drained.forced) {
		(Some(phase), 0) => tracing::info!(phase, elapsed = ?drained.elapsed, "drain ended with every session gone"),
		(Some(phase), forced) => {
			tracing::warn!(phase, elapsed = ?drained.elapsed, forced, forced_links = drained.forced_links, "drain deadline force-closed sessions")
		}
		(None, 0) => tracing::info!(elapsed = ?drained.elapsed, "drain ended with every session gone; exiting"),
		(None, forced) => {
			tracing::warn!(elapsed = ?drained.elapsed, forced, forced_links = drained.forced_links, "drain deadline force-closed sessions; exiting")
		}
	}
}

/// A signal or either trigger starts the external drain. A second signal
/// cuts both waits short, even between the external and cluster drains.
async fn drain(
	trigger: shutdown::Trigger,
	mut shutdown: shutdown::Observer,
	mut signals: Option<&mut shutdown::Signals>,
	flushing: kio::Producer<()>,
) {
	let window = shutdown.drain_timeout;
	let mut cluster = trigger.cluster.clone().unwrap_or_else(|| shutdown.clone());
	let mut signal = async || match signals.as_mut() {
		Some(signals) => signals.recv().await,
		None => std::future::pending().await,
	};
	tokio::select! {
		// A drain the embedder already started leaves a queued signal to be the
		// second request, not another first one.
		biased;
		() = shutdown.started() => tracing::info!(?window, "shutdown requested; draining sessions"),
		() = cluster.started(), if trigger.cluster.is_some() => trigger.start(),
		() = signal() => {
			tracing::info!(
				?window,
				"shutdown signal received; draining sessions (signal again to exit immediately)"
			);
			trigger.start();
		}
	}

	tokio::select! {
		() = signal() => {
			let tally = shutdown.tally();
			tracing::warn!(open = tally.open, ending = tally.ending, "second shutdown signal; exiting immediately");
		}
		() = async {
			let drained = shutdown.drained().await;
			let drained = if let Some(cluster) = &trigger.cluster {
				log_drained(Some("external"), drained);
				cluster.drained().await
			} else {
				drained
			};
			// Only `Relay::accepted_left` can add a guard, before `run` consumes the relay.
			if flushing.wanted() {
				let _ = cluster.until_deadline(flushing.wanted_changed(true)).await;
			}
			log_drained(None, drained);
		} => {}
	}
}

/// Accept sessions off `server` until it stops, spawning a [`Connection`] task
/// for each.
///
/// The accept loop for a single [`moq_tokio::Server`]. [`Relay::run`] owns
/// worker selection and shutdown for embedders.
async fn serve(
	server: moq_tokio::Server,
	cluster: cluster::Cluster,
	auth: auth::Auth,
	shutdown: shutdown::Observer,
	sessions: crate::session::Registry,
) -> anyhow::Result<()> {
	// Each QUIC worker binds here; Relay::run binds the shared listener before
	// readiness and passes it to the same accept loop.
	let mut listener = server.listen().await.context("failed to bind listeners")?;
	serve_listening(&mut listener, &cluster, &auth, &shutdown, &sessions).await
}

async fn serve_listening(
	listener: &mut moq_tokio::Listener,
	cluster: &cluster::Cluster,
	auth: &auth::Auth,
	shutdown: &shutdown::Observer,
	sessions: &crate::session::Registry,
) -> anyhow::Result<()> {
	loop {
		let peer = listener.accept_peer().await?;
		spawn_connection(peer, cluster, auth, shutdown, sessions);
	}
}

/// Spawn the [`Connection`] task for one accepted `peer`.
///
/// Its own frame, so the session future built on the stack before `spawn` moves it
/// to the heap stays out of the accept loop's frame, which every accept stacks on.
fn spawn_connection(
	peer: moq_tokio::server::Peer,
	cluster: &cluster::Cluster,
	auth: &auth::Auth,
	shutdown: &shutdown::Observer,
	sessions: &crate::session::Registry,
) {
	let conn = Connection::peer(peer, cluster.clone(), auth.clone())
		.with_id(cluster.next_connection_id())
		.with_shutdown(shutdown.clone())
		.with_sessions(sessions.clone());
	tokio::spawn(crate::task::boxed(conn.run()));
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	/// A step that outlasts the stall logs its name once and still runs to its end.
	#[tokio::test(start_paused = true)]
	async fn a_slow_shutdown_step_logs_its_name_and_is_not_cut_short() {
		let logs = crate::connection::logs::Logs::default();
		let _capture = logs.capture();
		let step = super::step("server.close", async { kio::clock::sleep(super::STEP_STALL * 2).await });
		tokio::pin!(step);
		tokio::time::advance(super::STEP_STALL / 2).await;
		assert!(futures_util::FutureExt::now_or_never(&mut step).is_none());
		assert!(!logs.text().contains("shutdown step"), "{}", logs.text());
		tokio::time::advance(super::STEP_STALL).await;
		assert!(futures_util::FutureExt::now_or_never(&mut step).is_none());
		let text = logs.text();
		assert!(text.contains("shutdown step is still running"), "{text}");
		assert!(text.contains("server.close"), "{text}");
		tokio::time::advance(super::STEP_STALL).await;
		step.await;
		assert_eq!(logs.text().matches("still running").count(), 1);
	}

	#[tokio::test(start_paused = true)]
	async fn pending_handshake_cannot_extend_the_drain_deadline() {
		use futures_util::FutureExt;
		let window = std::time::Duration::from_secs(10);
		let (trigger, shutdown) = crate::shutdown::Observer::new(window);
		let _pending = shutdown.admission.enter();
		trigger.start();
		let draining = super::drain(trigger, shutdown, None, kio::Producer::new(()));
		tokio::pin!(draining);
		assert!(draining.as_mut().now_or_never().is_none());
		tokio::time::advance(window).await;
		assert!(
			draining.as_mut().now_or_never().is_some(),
			"pending handshake extended the fixed deadline"
		);
	}

	/// A signal queued behind an embedder's trigger is the second request, so it
	/// exits at once rather than starting the drain again.
	#[cfg(unix)]
	#[tokio::test(start_paused = true)]
	async fn a_signal_after_an_early_trigger_exits_at_once() {
		let _signals = crate::shutdown::SIGNALS.lock().await;
		// Either arm is ready, so an unbiased wait would pass some runs.
		for _ in 0..32 {
			let (trigger, shutdown) = crate::shutdown::Observer::new(std::time::Duration::from_secs(10));
			let _active = shutdown.admission.enter();
			trigger.start();
			let mut signals = crate::shutdown::Signals::new().unwrap();
			crate::shutdown::raise(libc::SIGTERM).await;
			let started = kio::clock::now();
			super::drain(trigger, shutdown, Some(&mut signals), kio::Producer::new(())).await;
			assert_eq!(started.elapsed(), std::time::Duration::ZERO, "waited out the drain");
		}
	}

	/// A relay stopped before it finished starting drains without reporting ready.
	#[tokio::test]
	async fn a_stop_during_startup_skips_readiness() {
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = super::Relay::load(config).await.unwrap().with_signals(false);
		let _admissions = relay.admissions().unwrap();
		let ready = relay.ready();
		relay.shutdown_trigger().start();
		relay.run().await.unwrap();
		assert!(ready.wait().await.is_err(), "reported ready after the stop");
	}

	/// A waiter learns why startup failed, not only that it ended.
	#[tokio::test]
	async fn a_startup_failure_reaches_the_waiter() {
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let relay = super::Relay::load(config).await.unwrap().with_signals(false);
		let ready = relay.ready();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		let error = format!("{:#}", ready.wait().await.expect_err("no auth refuses startup"));
		assert!(error.contains("nobody can authenticate"), "{error}");
		running.await.unwrap().expect_err("run fails with the waiter");
	}

	/// A connection arriving as the last admitted one leaves is either counted
	/// before the drain commits to exit, or refused at accept; never admitted
	/// into a relay that has already decided to exit under it.
	#[tokio::test(start_paused = true)]
	async fn arrival_as_the_drain_empties_is_counted_or_refused() {
		use futures_util::FutureExt;
		let (trigger, shutdown) = crate::shutdown::Observer::new(std::time::Duration::from_secs(10));
		let admission = shutdown.admission.clone();
		let last = admission.enter().expect("admission open before the drain");
		trigger.start();
		let draining = super::drain(trigger, shutdown, None, kio::Producer::new(()));
		tokio::pin!(draining);
		assert!(draining.as_mut().now_or_never().is_none());

		// Arrives before the last connection leaves: it is counted.
		let arrival = admission.enter().expect("admitted before the drain committed");
		drop(last);
		assert!(
			draining.as_mut().now_or_never().is_none(),
			"drain exited under an admitted arrival"
		);

		// Arrives just after the count reaches zero: refused at accept.
		drop(arrival);
		assert!(draining.as_mut().now_or_never().is_some());
		assert!(
			admission.enter().is_none(),
			"admitted a connection after the drain committed to exit"
		);
	}

	/// A long-lived task's failure ends `run` with it, instead of leaving a relay
	/// that accepts sessions it can no longer serve.
	#[tokio::test]
	async fn a_critical_failure_stops_the_relay() {
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = super::Relay::load(config).await.unwrap().with_signals(false);
		let _admissions = relay.admissions().unwrap();
		relay.cluster().shared.critical.fail(anyhow::anyhow!("injected"));

		let err = relay.run().await.expect_err("the relay kept running");
		assert_eq!(err.root_cause().to_string(), "injected");
	}

	/// A panic in the cluster's driver, which `run` polls rather than spawns, ends
	/// `run` with that panic the same way.
	#[tokio::test]
	async fn a_cluster_driver_panic_stops_the_relay() {
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = super::Relay::load(config).await.unwrap().with_signals(false);
		let _admissions = relay.admissions().unwrap();
		relay.driver.as_mut().expect("driver").inject_panic("origin driver");

		let err = relay.run().await.expect_err("the relay kept running");
		assert_eq!(err.root_cause().to_string(), "origin driver panicked: injected");
	}
}
