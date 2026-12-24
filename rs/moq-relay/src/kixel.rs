//! 1:1 byte-stream tunnels between the relay's clients, over the `kixel-00-wip` protocol.
//!
//! Off by default. Once [enabled](Config::enabled), the relay takes kixel connections on every
//! listener that takes MoQ sessions, and dials one beside its MoQ session to each cluster peer
//! that may carry tunnels. A grant's `dial` and `accept` say who may open a tunnel where, and
//! `publish` and `subscribe` grant none.
//!
//! The bytes, the protocol a dial names, and what is said of the dialer pass through as sent:
//! nothing is framed, cached, or read here. See [`kixel_net::stream`].

use std::{collections::BTreeMap, convert::Infallible, num::NonZeroU64, sync::Arc};

use anyhow::Context;
use kixel_net::{
	NodeId, Path,
	link::{self, Attach, Service},
	stream::{self, Acceptor, Claim, Dial, Dialed, Error, Role, Switch},
	transport::poll::Session,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::{Size, auth, connection};

/// Tunnel configuration (`[kixel]`).
#[derive(usage_rs::Args, Clone, Debug, Default, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Carry 1:1 byte-stream tunnels, over kixel connections on every listener and to every
	/// cluster peer that may carry them. Off by default: the protocol is a draft that changes
	/// between releases. Boolean flag: pass `--kixel` (or `=true` / `=false`).
	#[usage(
		name = "kixel",
		long = "kixel",
		env = "MOQ_KIXEL",
		setting = "kixel.enabled",
		bool_value
	)]
	pub enabled: bool,

	/// What this relay says of itself on the tunnels it dials for itself, as an auth server's
	/// `metadata` does of a client on theirs. At most 64 entries and 4,096 bytes of keys and
	/// values, with no empty key and no control characters. Set it in the config file.
	#[usage(skip)]
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub metadata: BTreeMap<String, String>,

	/// Limits for each client's connection (`[kixel.client]`).
	#[usage(flatten)]
	pub client: Client,

	/// Limits for each connection to another relay (`[kixel.peer]`).
	#[usage(flatten)]
	pub peer: Peer,
}

/// Limits on the tunnels of one client.
#[derive(usage_rs::Args, Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Client {
	/// Maximum tunnels a client may have open at once of those it dialed, and as many of those
	/// it accepted. One past either is refused for want of room; the connection stays.
	#[usage(
		long = "kixel-client-tunnels",
		env = "MOQ_KIXEL_CLIENT_TUNNELS",
		default = "128",
		setting = "kixel.client.tunnels"
	)]
	pub tunnels: usize,
	/// Bytes the relay holds for one tunnel each way while the next hop takes no more, e.g.
	/// "64KiB". Past it, flow control holds the sender back.
	#[usage(
		long = "kixel-client-buffer",
		env = "MOQ_KIXEL_CLIENT_BUFFER",
		default = "64KiB",
		setting = "kixel.client.buffer"
	)]
	pub buffer: Size,
}

impl Default for Client {
	fn default() -> Self {
		Self {
			tunnels: 128,
			buffer: Size::from(64 << 10),
		}
	}
}

/// Limits on the tunnels over one connection to another relay.
#[derive(usage_rs::Args, Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Peer {
	/// Maximum tunnels the other relay may have open here at once, whoever dialed them, and as
	/// many open there from here. One past either is refused for want of room; the connection
	/// stays.
	#[usage(
		long = "kixel-peer-tunnels",
		env = "MOQ_KIXEL_PEER_TUNNELS",
		default = "1024",
		setting = "kixel.peer.tunnels"
	)]
	pub tunnels: usize,
	/// Bytes the relay holds for one tunnel each way while the next hop takes no more, e.g.
	/// "64KiB". Past it, flow control holds the sender back.
	#[usage(
		long = "kixel-peer-buffer",
		env = "MOQ_KIXEL_PEER_BUFFER",
		default = "64KiB",
		setting = "kixel.peer.buffer"
	)]
	pub buffer: Size,
}

impl Default for Peer {
	fn default() -> Self {
		Self {
			tunnels: 1024,
			buffer: Size::from(64 << 10),
		}
	}
}

fn limits(tunnels: usize, buffer: Size, section: &str) -> anyhow::Result<stream::Limits> {
	let bytes = (buffer.resolve()?)
		.filter(|bytes| *bytes > 0)
		.with_context(|| format!("{section}.buffer = {buffer} is refused: write a size above zero"))?;
	let mut limits = stream::Limits::default();
	limits.tunnels = tunnels;
	limits.buffer = usize::try_from(bytes).with_context(|| format!("{section}.buffer is too large"))?;
	Ok(limits)
}

impl Config {
	/// Refuse limits or metadata no tunnel could run with, and metadata nothing would say.
	pub(crate) fn check(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.enabled || self.metadata.is_empty(),
			"[kixel.metadata] requires --kixel=true"
		);
		self.resolve().map(drop)
	}

	fn resolve(&self) -> anyhow::Result<Resolved> {
		Ok(Resolved {
			client: limits(self.client.tunnels, self.client.buffer, "kixel.client")?,
			peer: limits(self.peer.tunnels, self.peer.buffer, "kixel.peer")?,
			metadata: stream::Metadata::new(self.metadata.clone()).context("invalid [kixel.metadata]")?,
		})
	}

	/// How the listeners take links, or `None` while this is off; see [`Resolved::listen`].
	pub(crate) fn listen(&self, client: u64, peer: NonZeroU64) -> anyhow::Result<Option<moq_tokio::link::Config>> {
		match self.enabled {
			true => Ok(Some(self.resolve()?.listen(client, peer))),
			false => Ok(None),
		}
	}
}

#[derive(Clone)]
struct Resolved {
	client: stream::Limits,
	peer: stream::Limits,
	metadata: stream::Metadata,
}

impl Resolved {
	/// How a listener takes links, where a client may send `client` bytes in all and a peer `peer`.
	/// It sets each connection up before it learns which of the two it is.
	fn listen(&self, client: u64, peer: NonZeroU64) -> moq_tokio::link::Config {
		let client = NonZeroU64::new(client).unwrap_or(NonZeroU64::MIN);
		let window = (self.client.initial_window(client)).min(self.peer.initial_window(peer));
		moq_tokio::link::Config::default().with_initial_window(window)
	}
}

/// Every tunnel a relay carries, and those it dials and accepts itself.
///
/// From [`Cluster::tunnels`](crate::cluster::Cluster::tunnels). Clones share it.
#[derive(Clone)]
pub struct Tunnels {
	switch: Switch,
	resolved: Resolved,
	/// Keeps routing up until the last clone drops.
	_alive: Arc<oneshot::Sender<Infallible>>,
}

impl std::fmt::Debug for Tunnels {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Tunnels").finish_non_exhaustive()
	}
}

impl Tunnels {
	/// Carry tunnels as `node`, with what keeps their routes current until every clone drops, or
	/// `None` while `config` has them off.
	pub(crate) fn new(
		config: &Config,
		node: NodeId,
	) -> anyhow::Result<Option<(Self, impl Future<Output = ()> + Send + 'static)>> {
		config.check()?;
		if !config.enabled {
			return Ok(None);
		}
		let (switch, timers) = Switch::new(Some(node), kio::clock::now());
		let (alive, gone) = oneshot::channel();
		let tunnels = Self {
			switch,
			resolved: config.resolve()?,
			_alive: Arc::new(alive),
		};
		let routing = async move {
			tokio::select! {
				_ = gone => {}
				never = timers.run() => match never {},
			}
		};
		Ok(Some((tunnels, routing)))
	}

	/// Accept the tunnels dialed at or below a prefix, from this relay's clients and its peers'.
	pub fn accept(&self, claim: Claim) -> Result<Acceptor, Error> {
		self.switch.accept(claim)
	}

	/// Dial for the relay itself, which says its [configured metadata](Config::metadata) of who
	/// dials unless `dial` says otherwise.
	///
	/// Returns once a way to the path is known. The path is absolute.
	pub async fn dial(&self, mut dial: Dial) -> Result<Dialed, Error> {
		if dial.metadata.is_empty() {
			dial.metadata = self.resolved.metadata.clone();
		}
		self.switch.dial(&dial).await
	}

	/// How the link of an admitted peer carries tunnels: the lease's word is taken for who a
	/// client is, and another relay's for whom it passes on.
	pub(crate) fn admitted(&self, lease: &auth::Lease, session: moq_net::session::Limits) -> Terms {
		let granted = lease.granted();
		let (role, limits) = match granted.link {
			Some(_) => (Role::Mesh, self.resolved.peer),
			None => {
				let metadata = lease.metadata();
				let role = Role::Relay(Arc::new(move |path| said(&metadata, path)));
				(role, self.resolved.client)
			}
		};
		self.terms(granted, role, limits, session)
	}

	/// How a link to a cluster peer this relay dialed carries tunnels.
	pub(crate) fn dialed(&self, granted: &auth::Granted, session: moq_net::session::Limits) -> Terms {
		self.terms(granted, Role::Mesh, self.resolved.peer, session)
	}

	/// How a listener takes links; see [`Resolved::listen`].
	pub(crate) fn listen(&self, client: u64, peer: NonZeroU64) -> moq_tokio::link::Config {
		self.resolved.listen(client, peer)
	}

	/// How a transport is set up to dial a cluster peer that may send `window` bytes in all.
	pub(crate) fn dial_config(&self, window: NonZeroU64) -> moq_tokio::link::Config {
		moq_tokio::link::Config::default().with_initial_window(self.resolved.peer.initial_window(window))
	}

	/// What the peer may claim is held to what `session` lets it announce.
	fn terms(
		&self,
		granted: &auth::Granted,
		role: Role,
		limits: stream::Limits,
		session: moq_net::session::Limits,
	) -> Terms {
		let mut claims = link::Limits::default();
		claims.claims = session.announces;
		claims.claim_bytes = session.announce_bytes;
		// A hidden prefix is only kept from readers who list what is there. Whoever dials names it.
		let attach = Attach::new(self.switch.node().clone())
			.with_root(granted.root.clone())
			.with_local(granted.link.is_none())
			.with_upstream(granted.link == Some(moq_auth::Link::Upstream))
			.with_hidden(true);
		Terms {
			switch: self.switch.clone(),
			attach,
			limits: claims,
			config: stream::Config::new(role).with_limits(limits),
		}
	}
}

/// What the auth server says of whoever may dial `path`, or `None` once nobody here may.
fn said(metadata: &auth::Metadata, path: &Path) -> Option<stream::Metadata> {
	let entries = metadata.dialed(path.as_str())?;
	// A valid grant's metadata is held to the same limits.
	stream::Metadata::new(entries.iter().map(|(key, value)| (key.as_str(), value.as_str())))
		.inspect_err(|err| tracing::warn!(%err, "refused a dial its grant's metadata cannot go on"))
		.ok()
}

/// How one link carries tunnels.
pub(crate) struct Terms {
	switch: Switch,
	attach: Attach,
	limits: link::Limits,
	config: stream::Config,
}

impl Terms {
	/// The link itself, which grants its peer nothing yet.
	pub fn link(&self) -> link::Config {
		link::Config::new()
			.with_node(self.switch.node().me().relay)
			.with_service(Service::Stream, self.attach.clone())
			.with_limits(self.limits)
	}

	/// Carry tunnels over `link`, started with [`Self::link`], while the driver runs.
	pub fn carry<S: Session>(self, link: &link::Link<S>) -> anyhow::Result<(connection::Link, stream::Driver<S>)> {
		let service = link
			.service(Service::Stream)
			.context("a link started without tunnels")?;
		let (port, driver) = self.switch.attach(&service, self.config, kio::clock::now())?;
		let link = connection::Link {
			control: link.control(),
			port,
			wire: link.session().wire(),
		};
		Ok((link, driver))
	}
}

#[cfg(test)]
mod tests;
