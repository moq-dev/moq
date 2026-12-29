use std::sync::Arc;

use moq_tokio::tls;

#[cfg(feature = "web")]
use crate::web;
use crate::{
	Config, Relay,
	handoff::{Role, Supplied},
	stats,
};

/// Assembles a [`Relay`] from its [`Config`] and what only a program can hand it.
///
/// [`Config`] is plain data: every setting in it has a flag or a TOML key. What has neither,
/// such as a crypto provider, a certificate resolver, or a stats observer, is set here, so
/// loading a file over the config never loses it. A hook for a listener the config leaves
/// off is refused by [`load`](Self::load) rather than ignored.
///
/// ```no_run
/// # async fn example(config: moq_relay::Config, provider: moq_tokio::crypto::Provider) -> anyhow::Result<()> {
/// let relay = moq_relay::Relay::builder(config)
///     .with_listen_provider(provider)
///     .load()
///     .await?;
/// relay.run().await
/// # }
/// ```
#[must_use = "a builder does nothing until it is loaded"]
pub struct Builder {
	config: Config,
	hooks: Hooks,
}

/// What an embedder hands a relay beside its [`Config`].
#[derive(Default)]
pub(crate) struct Hooks {
	pub cluster_shutdown: Option<crate::shutdown::Observer>,
	pub stats: stats::Hooks,
	pub implementation: Option<String>,
	pub congestion_control: Option<moq_tokio::quic::CongestionControl>,
	/// How long a cluster dial must stay up to count as healthy.
	pub healthy: Option<std::time::Duration>,
	pub listen: Listen,
	pub connect: Connect,
	#[cfg(feature = "web")]
	pub https: web::Hooks,
	pub cluster_provider: Option<moq_tokio::crypto::Provider>,
	/// Custom connection ID generators for the public listener.
	pub listen_cids: Option<moq_tokio::quic::Cids>,
	/// Custom connection ID generators for the cluster listener.
	pub cluster_cids: Option<moq_tokio::quic::Cids>,
	/// Listening sockets bound outside the relay.
	pub sockets: Supplied,
}

/// What the public listener's TLS policy adds to the `listen.tls` flags.
#[derive(Default)]
pub(crate) struct Listen {
	provider: Option<moq_tokio::crypto::Provider>,
	reload: Option<tls::ReloadTrigger>,
	identity: Option<tls::Identity>,
	resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
	client_auth: Option<tls::ClientAuth>,
}

impl Listen {
	/// The builder method that set something, for refusing it by name.
	pub fn configured(&self) -> Option<&'static str> {
		[
			("with_listen_provider", self.provider.is_some()),
			("with_listen_reload", self.reload.is_some()),
			("with_listen_identity", self.identity.is_some()),
			("with_listen_resolver", self.resolver.is_some()),
			("with_listen_client_auth", self.client_auth.is_some()),
		]
		.into_iter()
		.find_map(|(name, set)| set.then_some(name))
	}

	/// The policy the `flags` and these describe together.
	pub fn resolve(self, flags: tls::cli::Listen) -> anyhow::Result<tls::Listen> {
		let mut tls = tls::Listen::try_from(flags)?;
		tls.provider = self.provider;
		tls.reload = self.reload;
		tls.identity = self.identity;
		tls.resolver = self.resolver;
		if let Some(client_auth) = self.client_auth {
			anyhow::ensure!(
				tls.client_auth == tls::ClientAuth::None,
				"with_listen_client_auth replaces listen.tls.root: move those roots into its policy"
			);
			tls.client_auth = client_auth;
		}
		Ok(tls)
	}
}

/// What the dial TLS policy adds to the `connect.tls` flags.
#[derive(Default)]
pub(crate) struct Connect {
	provider: Option<moq_tokio::crypto::Provider>,
	reload: Option<tls::ReloadTrigger>,
	identity: Option<tls::ClientIdentity>,
}

impl Connect {
	/// The policy the `flags` and these describe together.
	pub fn resolve(self, flags: tls::cli::Connect) -> anyhow::Result<tls::Connect> {
		let mut tls = tls::Connect::try_from(flags)?;
		tls.provider = self.provider;
		tls.reload = self.reload;
		if let Some(identity) = self.identity {
			anyhow::ensure!(
				matches!(tls.identity, tls::ClientIdentity::None),
				"with_connect_identity replaces connect.tls.cert and connect.tls.key: leave them unset"
			);
			tls.identity = identity;
		}
		Ok(tls)
	}
}

impl From<Config> for Builder {
	fn from(config: Config) -> Self {
		Self {
			config,
			hooks: Hooks::default(),
		}
	}
}

impl Builder {
	/// Assemble the relay: bind the listeners, resolve auth, and build the cluster with its
	/// cache and stats attached.
	///
	/// This performs the side effects of starting up (binding every socket, reading key
	/// material), so a returned [`Relay`] reports its ephemeral ports and a taken port fails
	/// here. Nothing runs yet: the cluster's [`Driver`](crate::cluster::Driver), which holds
	/// the origin's lifecycle work and the cache governor and stats publisher, is only stored,
	/// and no session is admitted until [`Relay::run`] drives both.
	pub fn load(self) -> impl Future<Output = anyhow::Result<Relay>> + Send {
		// Only a pointer reaches the caller: a debug build reserves room in the
		// awaiting poll frame for each copy of an awaited future, and an embedder's
		// main thread pays for that frame.
		Box::pin(Relay::assemble(self))
	}

	/// Check every setting and hook against the others and apply the relay's defaults.
	pub(crate) fn resolve(self) -> anyhow::Result<crate::config::Resolved> {
		self.config.resolve(self.hooks)
	}

	/// Drain the dedicated cluster listener and dialed peer links on their own, later drain.
	///
	/// By default peers drain with every other session. To keep them serving, create a
	/// [trigger and observer](crate::shutdown::Observer::new) and pass that observer here.
	/// Starting [the relay drain](Relay::shutdown_trigger) then refuses new external
	/// connections immediately. After the external sessions drain, the relay
	/// continues serving peers until you start the final trigger. Starting the
	/// final trigger first starts both drains. Keep the trigger until you fire it,
	/// even after a shutdown signal or socket handoff.
	///
	/// Peers on public ports still drain with clients. Closing the web listeners
	/// also ends the RTMP incoming stream. The final timeout bounds peer shutdown
	/// only. Lease reconnects and token rotation still use `drain_timeout`.
	pub fn with_cluster_shutdown(mut self, shutdown: crate::shutdown::Observer) -> Self {
		self.hooks.cluster_shutdown = Some(shutdown);
		self
	}

	/// Collect stats as `registry` describes, in full and aggregate modes.
	///
	/// Call [`track_excluded_egress`](moq_net::stats::Config::track_excluded_egress)
	/// on it first to measure excluded reads. Register `<level>/<prefix>` for each level whose
	/// stats reads to measure. Each registration excludes
	/// that subtree from ordinary reports on every tier.
	///
	/// `stats.max_tiers` and `stats.max_entries_per_prefix` replace its limits when set. Unused while `stats.mode` is `off`, the
	/// default without an internal listener.
	pub fn with_stats_registry(mut self, registry: moq_net::stats::Config) -> Self {
		self.hooks.stats.registry = registry;
		self
	}

	/// Observe each drained stats report synchronously. Requires `stats.mode = "full"`.
	pub fn with_stats_observer(mut self, observer: moq_stats::produce::Observer) -> Self {
		self.hooks.stats.observer = Some(observer);
		self
	}

	/// Name this relay to every client and peer, accepted or dialed, as space-separated
	/// `name/version` product tokens. Empty names nothing.
	///
	/// Defaults to `moq-relay/<version>` ahead of its core.
	pub fn with_implementation(mut self, implementation: impl Into<String>) -> Self {
		self.hooks.implementation = Some(implementation.into());
		self
	}

	/// Pace every QUIC connection with this controller unless `quic.congestion_control` names
	/// one, which wins.
	///
	/// Where a [custom controller](moq_tokio::quic::CongestionControl::Custom) goes: it has no
	/// flag or TOML form.
	pub fn with_congestion_control(mut self, control: moq_tokio::quic::CongestionControl) -> Self {
		self.hooks.congestion_control = Some(control);
		self
	}

	/// How long a cluster dial must stay up to count as healthy. Defaults to 1s; zero is
	/// refused. See [`moq_tokio::client::Config::healthy`].
	pub fn with_connect_healthy(mut self, healthy: std::time::Duration) -> Self {
		self.hooks.healthy = Some(healthy);
		self
	}

	/// Override the process-default rustls provider for the public listener.
	pub fn with_listen_provider(mut self, provider: moq_tokio::crypto::Provider) -> Self {
		self.hooks.listen.provider = Some(provider);
		self
	}

	/// Reload the public listener's TLS files only when this fires. It replaces watching them, so
	/// a rotated certificate is served only after [`tls::ReloadTrigger::reload`].
	pub fn with_listen_reload(mut self, reload: tls::ReloadTrigger) -> Self {
		self.hooks.listen.reload = Some(reload);
		self
	}

	/// Serve this in-memory certificate on the public listener.
	///
	/// LAN discovery advertises its fingerprint for peers to pin. HTTPS does not share it: give
	/// that listener its own files or resolver (`with_https_resolver`).
	pub fn with_listen_identity(mut self, identity: tls::Identity) -> Self {
		self.hooks.listen.identity = Some(identity);
		self
	}

	/// Consult this resolver first on every public handshake; when it returns `None`, the
	/// certificates from `listen.tls` answer by SNI as usual. See [`tls::Listen::resolver`].
	pub fn with_listen_resolver(mut self, resolver: Arc<dyn rustls::server::ResolvesServerCert>) -> Self {
		self.hooks.listen.resolver = Some(resolver);
		self
	}

	/// Ask the public listener's clients for certificates under this policy.
	///
	/// It replaces `listen.tls.root`, which only ever verifies optional certificates, so both
	/// together are refused. [`ClientAuth::Any`](tls::ClientAuth::Any) verifies no chain: it
	/// needs [embedded admissions](Relay::admissions), and an application that authorizes the
	/// fingerprint alone, since client names and issuers are untrusted.
	pub fn with_listen_client_auth(mut self, client_auth: tls::ClientAuth) -> Self {
		self.hooks.listen.client_auth = Some(client_auth);
		self
	}

	/// Override the process-default rustls provider for cluster dials and the auth and cluster
	/// API servers.
	pub fn with_connect_provider(mut self, provider: moq_tokio::crypto::Provider) -> Self {
		self.hooks.connect.provider = Some(provider);
		self
	}

	/// Reload the dial TLS files only when this fires. It replaces watching them, so a rotated
	/// certificate is presented only after [`tls::ReloadTrigger::reload`].
	pub fn with_connect_reload(mut self, reload: tls::ReloadTrigger) -> Self {
		self.hooks.connect.reload = Some(reload);
		self
	}

	/// Present this certificate on cluster dials and to the auth and cluster API servers, in
	/// place of `connect.tls.cert` and `connect.tls.key`, which must be unset.
	///
	/// Like those files, it is not presented to a LAN peer dialed by its advertised fingerprint.
	pub fn with_connect_identity(mut self, identity: impl Into<tls::ClientIdentity>) -> Self {
		self.hooks.connect.identity = Some(identity.into());
		self
	}

	/// Override the process-default rustls provider for the HTTPS and WSS listener. Requires
	/// `web.https.listen`.
	#[cfg(feature = "web")]
	pub fn with_https_provider(mut self, provider: moq_tokio::crypto::Provider) -> Self {
		self.hooks.https.provider = Some(provider);
		self
	}

	/// Consult this resolver first on every HTTPS handshake. Requires `web.https.listen`. See
	/// [`web::Builder::with_https_resolver`].
	#[cfg(feature = "web")]
	pub fn with_https_resolver(mut self, resolver: Arc<dyn rustls::server::ResolvesServerCert>) -> Self {
		self.hooks.https.resolver = Some(resolver);
		self
	}

	/// Answer ACME's TLS-ALPN-01 challenge on the HTTPS listener. Requires
	/// [`with_https_resolver`](Self::with_https_resolver). See
	/// [`web::Builder::with_acme_tls_alpn01`].
	#[cfg(feature = "web")]
	pub fn with_acme_tls_alpn01(mut self) -> Self {
		self.hooks.https.acme_tls_alpn01 = true;
		self
	}

	/// Supply connection ID generators for each public QUIC listener endpoint.
	///
	/// The callback receives the zero-based worker index and the socket group's shard when the
	/// listener uses relay-bound reuseport workers. Build it with [`moq_tokio::quic::Cids::new`]
	/// so a sharded listener can encode the supplied shard. A shared
	/// `Arc<dyn CidGenerator>` converts for a single-socket listener. On Linux,
	/// use `runtime.workers = "shared"` for that conversion because the default
	/// is one worker per core.
	pub fn with_listen_cids(mut self, cids: impl Into<moq_tokio::quic::Cids>) -> Self {
		self.hooks.listen_cids = Some(cids.into());
		self
	}

	/// Supply connection ID generators for each cluster-listen QUIC endpoint.
	pub fn with_cluster_cids(mut self, cids: impl Into<moq_tokio::quic::Cids>) -> Self {
		self.hooks.cluster_cids = Some(cids.into());
		self
	}

	/// Serve QUIC on this bound socket in place of binding `listen.bind`, whose address then
	/// only says that QUIC is served.
	///
	/// Served from the shared runtime, which `runtime.workers = "auto"` then means. Refused on
	/// a stream-only relay, and beside a worker count or `runtime.io_uring`, whose workers
	/// each need a socket of their own (`with_quic_worker_sockets`, on Linux).
	///
	/// This and every other supplied socket is refused beside `handoff.socket`, and when its
	/// listener is not enabled. Bind them with [`moq_tokio::bind`] for the options the
	/// relay's own sockets get.
	pub fn with_quic_socket(mut self, socket: std::net::UdpSocket) -> Self {
		self.hooks.sockets.with_udp(Role::Quic, socket);
		self
	}

	/// Serve QUIC from one worker per bound socket, all on one address, in place of binding
	/// a steered reuseport group on `listen.bind`. Linux only.
	///
	/// The sockets set the worker count: leave `runtime.workers` as `auto` or `shared`, or
	/// give it the same count. Set `runtime.io_uring` to run the workers on io_uring.
	///
	/// Whoever bound the sockets steers them, and has to deliver each connection's packets
	/// to the worker that issued its connection ID. So this requires
	/// [`with_listen_cids`](Self::with_listen_cids), built with [`moq_tokio::quic::Cids::new`]:
	/// each worker's generator is built from the position of its socket here, and no shard.
	/// The steering can tell QUIC by its fixed bit, which peers are never invited to clear.
	#[cfg(target_os = "linux")]
	pub fn with_quic_worker_sockets(mut self, sockets: Vec<std::net::UdpSocket>) -> Self {
		self.hooks.sockets.with_workers(sockets);
		self
	}

	/// Serve cluster peers on this bound socket in place of binding `cluster.listen.bind`,
	/// which must be set to enable the listener.
	pub fn with_cluster_socket(mut self, socket: std::net::UdpSocket) -> Self {
		self.hooks.sockets.with_udp(Role::Cluster, socket);
		self
	}

	/// Serve this listening socket in place of binding `listen.tcp.bind`, which must be set
	/// to enable the listener.
	pub fn with_tcp_socket(mut self, listener: std::net::TcpListener) -> Self {
		self.hooks.sockets.with_tcp(Role::Tcp, listener);
		self
	}

	/// Serve this listening socket in place of binding `listen.unix.bind`, which must be set
	/// to enable the listener. The relay neither changes its mode nor unlinks its path.
	#[cfg(unix)]
	pub fn with_unix_socket(mut self, listener: std::os::unix::net::UnixListener) -> Self {
		self.hooks.sockets.with_unix(Role::Unix, listener);
		self
	}

	/// Serve this listening socket in place of binding `web.http.listen`, which must be set
	/// to enable the listener.
	#[cfg(feature = "web")]
	pub fn with_http_socket(mut self, listener: std::net::TcpListener) -> Self {
		self.hooks.sockets.with_tcp(Role::WebHttp, listener);
		self
	}

	/// Serve this listening socket in place of binding `web.https.listen`, which must be set
	/// to enable the listener.
	#[cfg(feature = "web")]
	pub fn with_https_socket(mut self, listener: std::net::TcpListener) -> Self {
		self.hooks.sockets.with_tcp(Role::WebHttps, listener);
		self
	}

	/// Serve this listening socket in place of binding `internal.listen`, which must be set
	/// to enable the listener.
	#[cfg(feature = "web")]
	pub fn with_internal_socket(mut self, listener: std::net::TcpListener) -> Self {
		self.hooks.sockets.with_tcp(Role::Internal, listener);
		self
	}

	/// Override the process-default rustls provider for the cluster listener. Requires
	/// `cluster.listen.bind`.
	pub fn with_cluster_provider(mut self, provider: moq_tokio::crypto::Provider) -> Self {
		self.hooks.cluster_provider = Some(provider);
		self
	}
}

#[cfg(test)]
mod test;
