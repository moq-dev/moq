//! Running a cluster: its driver, startup, and close.

use super::sources::connect_api_url;
use std::task::Poll;

use anyhow::Context;

use super::{
	Cluster,
	config::LanAuth,
	dial::{DialTarget, DialersPhase},
	key::PeerKey,
	sources::lan_discovery,
	token::ClusterToken,
};
use crate::critical::Child;

/// The work a [`Cluster`] needs to serve: its origin's lifecycle driver and cache
/// governor. Returned by [`Cluster::new`].
///
/// Nothing runs on its own: poll it, or await [`run`](Self::run), for as long as the
/// cluster serves. Dropping it tears the origin down, failing every later mutation.
#[must_use = "the origin makes no progress unless its driver is polled"]
pub struct Driver {
	pub(super) work: kio::Tasks<Child<()>>,
}

impl Driver {
	/// Drive the cluster's work until all of it has finished, which the origin only
	/// does once every owner of it is gone, or until any of it panics.
	///
	/// Resolves `Ok` once finished, or with the first panic as
	/// `"<task> panicked: <message>"`, the error [`Relay::run`](crate::Relay::run)
	/// exits with. Polling on after that keeps driving the rest.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<anyhow::Result<()>> {
		let mut failed = None;
		let poll = self.work.poll_each(waiter, |_, res| {
			if let Err(err) = res {
				failed.get_or_insert(err);
			}
		});
		match failed {
			Some(err) => Poll::Ready(Err(err)),
			None => poll.map(Ok),
		}
	}

	/// [`poll`](Self::poll) until it resolves.
	pub async fn run(mut self) -> anyhow::Result<()> {
		kio::wait(move |waiter| self.poll(waiter)).await
	}
}

impl std::fmt::Debug for Driver {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Driver").field("tasks", &self.work.len()).finish()
	}
}

/// A [`Cluster`] whose config is validated and whose resources are bound,
/// produced by [`Cluster::start`] and run with [`run`](Self::run).
///
/// It owns the cluster it came from rather than being handed back to one. The
/// two carry matched state (a resolved node URL, a token, a live mDNS
/// advertisement), so letting a caller pair them up would let one cluster run on
/// another's identity, or a standalone startup silently disable a configured
/// cluster. Owning it makes that unrepresentable instead of merely wrong.
///
/// Holding one means the config parsed and the LAN advertisement (if any) is
/// live, so dropping it without running retires that advertisement.
pub struct Started {
	pub(super) cluster: Cluster,
	/// Absent only when no dial template is attached.
	pub(super) work: Option<Work>,
}

impl Started {
	/// True when no dial template is attached, so [`run`](Self::run) dials nothing.
	pub fn standalone(&self) -> bool {
		self.work.is_none()
	}

	/// Run the cluster's dials and peer sources on this task until they stop, or
	/// until one of them or a task the relay cannot serve without (its
	/// certificate reload) panics. The origin and cache governor are the [`Driver`]'s work.
	///
	/// Standalone, this only waits for such a panic. Returning, a failure
	/// included, closes every dial as [`Cluster::close`] does. A cancelled `run`
	/// drops its dials but leaves their links' close to [`Cluster::close`], so a
	/// caller that must have peers told before exiting awaits it or lets `run`
	/// return.
	pub async fn run(mut self) -> anyhow::Result<()> {
		// Registered only now, so a start that fails or never runs drops its client
		// and frees the bind. A closed cluster has nothing left to run.
		if let Some(dial) = self.work.as_mut().and_then(|work| work.shared_client.take()) {
			let mut phase = self.cluster.shared.dialers.lock();
			let DialersPhase::Open(state) = &mut *phase else {
				return Ok(());
			};
			state.shared_client = Some(*dial);
		}
		let critical = self.cluster.shared.critical.clone();
		let cluster = self.cluster.clone();
		let work = async move {
			match self.work {
				Some(work) => {
					let mut mesh = self.cluster.mesh(work)?;
					kio::wait(move |waiter| mesh.poll(waiter)).await
				}
				None => std::future::pending().await,
			}
		};
		let mut work = Box::pin(work);
		let result = tokio::select! {
			res = &mut work => res,
			err = critical.failed() => Err(err),
		};
		let closing = cluster.begin_close();
		drop(work);
		closing.await;
		result
	}
}

/// Hand-written because the bound mDNS advertisement isn't `Debug`, and the
/// contents are internal anyway: what a reader wants is whether there is
/// anything to run.
impl std::fmt::Debug for Started {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Started")
			.field("standalone", &self.work.is_none())
			.finish()
	}
}

/// The resolved settings behind a [`Started`] that has work to do.
pub(super) struct Work {
	/// The client reserved for static and API peers until run takes ownership.
	pub(super) shared_client: Option<Box<moq_tokio::Client>>,
	pub(super) node: Option<String>,
	pub(super) token: ClusterToken,
	/// Watches [`Self::token`]'s file, when one is set.
	pub(super) rotation: Option<moq_tokio::watch::Files>,
	pub(super) http: Option<crate::http_client::CachedClient>,
	/// The live mDNS advertisement, bound by [`Cluster::start`].
	pub(super) discovery: Option<moq_tokio::mdns::Discovery>,
}

#[cfg(test)]
impl Driver {
	/// How many of its tasks are still running.
	pub(crate) fn len(&self) -> usize {
		self.work.len()
	}

	/// Add a task named `name` that panics on its first poll.
	pub(crate) fn inject_panic(&mut self, name: &'static str) {
		self.work.push(Child::new(name, async { panic!("injected") }));
	}
}

impl Cluster {
	/// Reject version restrictions that leave a LAN dial with no request path.
	pub fn validate_lan_versions(
		client: &moq_tokio::connect::Config,
		server: &moq_tokio::listen::Config,
	) -> anyhow::Result<()> {
		let client = client.versions();
		let server = server.versions();
		anyhow::ensure!(
			client
				.iter()
				.any(|version| version.has_request_path() && server.contains(version)),
			"--cluster-lan needs --connect-version and --listen-version to share a version that carries a request path (moq-lite-05 and newer, or any moq-transport version)"
		);
		Ok(())
	}

	/// Close every peer link this cluster dialed, on any transport, and wait until
	/// each peer has been sent its close. Call it before the runtime stops: a
	/// dropped link only queues its close, so the peer would keep the link and its
	/// routes until its idle timeout. Dialing stops for good, on every clone, and
	/// every caller waits for the same shutdown. [`Relay::run`](crate::Relay::run)
	/// calls it on the way out.
	pub async fn close(&self) {
		self.begin_close().await;
	}

	/// Issue the close before the relay drops its running mesh.
	pub(crate) fn begin_close(&self) -> impl Future<Output = ()> + use<> {
		let closing = self.shared.dialers.close();
		self.shared.nodes.close();
		closing
	}

	/// Validate the cluster config and bind anything that can fail, returning a
	/// [`Started`] to run.
	///
	/// Split from running because that future is first polled well after the
	/// process reports itself ready. Anything fallible left inside it (a malformed
	/// node URL, an unreadable token file, a bad LAN key, an mDNS bind failure)
	/// would release systemd's dependent units on a relay that is about to exit.
	/// Call this before signalling readiness, and hand the result to `run`.
	///
	/// Bails when peers are configured to dial but no usable dial template was
	/// attached via [`with_connect`](Self::with_connect).
	pub async fn start(self) -> anyhow::Result<Started> {
		let node = self.shared.config.node.clone();
		let lan = self.lan();
		if lan {
			let advertise = self.shared.advertise.as_ref();
			anyhow::ensure!(
				advertise.is_some(),
				"`--cluster-lan` needs a QUIC listener (call Cluster::with_advertise). \
				 See https://doc.moq.dev/bin/relay/cluster."
			);
			anyhow::ensure!(
				advertise.is_some_and(|a| a.fingerprint.is_some()) || node.is_some(),
				"`--cluster-lan` needs `--cluster-node <self-url>` or a generated certificate to advertise. \
				 See https://doc.moq.dev/bin/relay/cluster."
			);
			if let Some(connect) = &self.shared.connect {
				anyhow::ensure!(
					connect
						.connect
						.versions()
						.iter()
						.any(moq_net::Version::has_request_path),
					"--cluster-lan needs --connect-version to include a version that carries a request path (moq-lite-05 and newer, or any moq-transport version)"
				);
			} else {
				anyhow::bail!("`--cluster-lan` needs a dial template (call Cluster::with_connect)");
			}
		}

		let statics = self.shared.config.dials_statics();
		if self.shared.connect.is_none() && !statics {
			tracing::info!("no cluster peers configured; running standalone");
			return Ok(Started {
				work: None,
				cluster: self,
			});
		}

		// Build here so malformed API roots fail startup, before background work.
		let api = self.shared.config.api.url.as_deref();
		let http = if let Some(url) = api.map(connect_api_url).transpose()?.flatten() {
			let tls = self
				.shared
				.connect
				.as_ref()
				.context("cluster.api.url with an http(s) URL needs a dial template (call Cluster::with_connect)")?
				.resolve_tls()?
				.build()?;
			Some(crate::http_client::build(&url, &tls, &self.shared.config.api.root)?)
		} else {
			None
		};

		// Token presented on non-LAN dials with no token of their own. Read
		// again on every change; this read fails a bad path at startup, and the watch
		// fails here rather than leave sessions on a token that silently stops rotating.
		let token = ClusterToken(self.shared.config.token.clone());
		token.read()?;
		let rotation = match &token.0 {
			Some(path) => Some(
				moq_tokio::watch::Files::new(std::slice::from_ref(path))
					.with_context(|| format!("failed to watch cluster token {}", path.display()))?,
			),
			None => None,
		};

		// Binds the multicast socket and reads the key, so it belongs here rather
		// than in `run`: both fail loudly, and the whole point of `--cluster-lan` is
		// that a relay which cannot join the mesh is misconfigured, not degraded.
		let discovery = match lan {
			true => {
				let advertise = self
					.shared
					.advertise
					.as_ref()
					.expect("--cluster-lan needs Cluster::with_advertise");
				let secret = self.shared.config.lan.secret.as_deref();
				let app = self.shared.config.lan.app.clone().unwrap_or_default();
				Some(lan_discovery(advertise, self.shared.config.lan_node()?, secret, app).await?)
			}
			false => None,
		};

		// Check each peer’s trust and transport policy without binding a dial socket.
		// A pinned peer gets its own ephemeral socket only when it dials.
		let own = node.as_deref().map(PeerKey::canonicalize);
		for peer in &self.shared.config.connect {
			let target = DialTarget::from_peer(peer).context("invalid --cluster-connect peer URL")?;
			if own.as_ref() == Some(&target.key) {
				continue;
			}
			let pinned = !target.fingerprints.is_empty();
			let config = self.peer_config(pinned, Some(&target))?;
			config
				.dialable(&target.url)
				.with_context(|| format!("--cluster-connect peer {} can't be dialed", target.key))?;
			if pinned {
				config.resolve_tls()?.build()?;
			}
		}

		// Bind a fixed port last. The API can first need this client after startup.
		let shared_client = if self.shared.config.shares_socket() {
			let client = self
				.peer_config(false, None)?
				.init()
				.context("cluster peers configured but the dial template is unusable")?;
			Some(Box::new(client))
		} else {
			if statics || lan {
				let config = self.peer_config(true, None)?;
				// With no concrete peer yet, check that a supplied QUIC dialer
				// can use this template (including bind and provider conflicts).
				if config.dialer.is_some() {
					// Only the scheme matters here, including on scoped IPv6 listeners.
					config.dialable(&"moqt://localhost".parse()?)?;
				}
				config.quic.validate()?;
				config.connect.websocket.validate()?;
				anyhow::ensure!(
					!config.healthy.is_some_and(|value| value.is_zero()),
					moq_tokio::Error::BackoffHealthy
				);
				anyhow::ensure!(
					!config.connect.resolve().timeout.is_some_and(|value| value.is_zero()),
					moq_tokio::Error::ZeroBound("connect.timeout")
				);
				if api.is_some() || lan {
					config.resolve_tls()?.build()?;
				}
			}
			None
		};

		// After everything fallible, so a failed start leaves no credential behind.
		if let Some(discovery) = &discovery {
			let _ = self.shared.lan_auth.set(LanAuth {
				credential: discovery.credential().to_string(),
			});
		}

		Ok(Started {
			work: Some(Work {
				shared_client,
				http,
				node,
				token,
				rotation,
				discovery,
			}),
			cluster: self,
		})
	}
}
