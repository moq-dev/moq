//! 1:1 byte-stream tunnels between the relay's clients, over the `kixel-00-wip` protocol.
//!
//! Off by default. Once [enabled](Config::enabled), the relay offers kixel links ahead of every MoQ
//! version, on its listeners and to its cluster peers. A link carries its peer's MoQ session and
//! its tunnels at once, and a peer that takes none still gets the session. A grant's `dial` and
//! `accept` say who may open a tunnel where, and `publish` and `subscribe` grant none.
//!
//! The bytes, the protocol a dial names, and what is said of the dialer pass through as sent:
//! nothing is framed, cached, or read here. See [`kixel_net::stream`].

use std::{collections::BTreeMap, convert::Infallible, num::NonZeroU64, sync::Arc, time::Duration};

use anyhow::Context;
use kixel_net::{
	NodeId, Path,
	link::{self, Attach},
	stream::{self, Acceptor, Claim, Dial, Dialed, Error, Role, Switch},
	transport::poll::Boxable,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::{Size, auth, cluster::Scoped, connection::Session};

/// Kixel connections, and the tunnels they carry (`[kixel]`).
#[derive(usage_rs::Args, Clone, Debug, Default, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Carry 1:1 byte-stream tunnels, over kixel links on every listener and to every cluster
	/// peer, which carry MoQ sessions too. Off by default: the protocol is a draft that changes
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
	resolved: Arc<Resolved>,
	/// What this relay names itself on the links it accepts. `None` names its core alone.
	implementation: Option<Arc<str>>,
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
	/// `None` while `config` has them off. A link its peer closes cleanly has `drain_timeout` to
	/// deliver what arrived. The links it accepts name `implementation`, or its core alone.
	pub(crate) fn new(
		config: &Config,
		node: NodeId,
		drain_timeout: Duration,
		implementation: Option<&str>,
	) -> anyhow::Result<Option<(Self, impl Future<Output = ()> + Send + 'static)>> {
		config.check()?;
		if !config.enabled {
			return Ok(None);
		}
		let mut resolved = config.resolve()?;
		resolved.client.drain_timeout = drain_timeout;
		resolved.peer.drain_timeout = drain_timeout;
		let (switch, timers) = Switch::new(Some(node), kio::clock::now());
		let (alive, gone) = oneshot::channel();
		let tunnels = Self {
			switch,
			resolved: Arc::new(resolved),
			implementation: implementation.map(Arc::from),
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
	fn admitted(&self, lease: &auth::Lease) -> moq_tokio::link::Tunnels {
		let granted = lease.granted();
		let (role, limits) = match granted.link {
			Some(_) => (Role::Mesh, self.resolved.peer),
			None => {
				let metadata = lease.metadata();
				let role = Role::Relay(Arc::new(move |path| said(&metadata, path)));
				(role, self.resolved.client)
			}
		};
		self.scoped(granted, role, limits)
	}

	/// What a link to a cluster peer this relay dials carries beside its MoQ session: nothing where
	/// the peer may neither dial nor accept.
	pub(crate) fn dialed(&self, granted: &auth::Granted) -> moq_tokio::link::Services {
		let services = moq_tokio::link::Services::default();
		if !granted.tunnels() {
			return services;
		}
		let tunnels = self.scoped(granted, Role::Mesh, self.resolved.peer);
		services.with_tunnels(
			tunnels
				.with_dial(granted.dial.clone())
				.with_accept(granted.accept.clone()),
		)
	}

	/// How a listener takes links; see [`Resolved::listen`].
	pub(crate) fn listen(&self, client: u64, peer: NonZeroU64) -> moq_tokio::link::Config {
		self.resolved.listen(client, peer)
	}

	fn scoped(&self, granted: &auth::Granted, role: Role, limits: stream::Limits) -> moq_tokio::link::Tunnels {
		// A hidden prefix is only kept from readers who list what is there. Whoever dials names it.
		let attach = Attach::new(self.switch.node().clone())
			.with_root(granted.root.clone())
			.with_local(granted.link.is_none())
			.with_upstream(granted.link == Some(moq_auth::Link::Upstream))
			.with_hidden(true);
		let config = stream::Config::new(role).with_limits(limits);
		moq_tokio::link::Tunnels::new(self.switch.clone(), config).with_attach(attach)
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

/// What an admitted peer's link carries: its MoQ session, and its tunnels.
pub(crate) struct Terms {
	moq: moq_net::link::Service,
	tunnels: moq_tokio::link::Tunnels,
}

/// Runs what a link carries, beside the link's own driver.
pub(crate) struct Running<S: Boxable> {
	pub moq: moq_net::Driver,
	pub tunnels: stream::Driver<S>,
}

impl Terms {
	/// What `admitted` lets its peer run, and the lease that decides where.
	pub fn new(admitted: Scoped) -> anyhow::Result<(Self, auth::Lease)> {
		let Scoped {
			lease,
			publisher,
			subscriber,
			stats,
			limits,
			tunnels,
			..
		} = admitted;
		let tunnels = tunnels.context("a link where this relay takes none")?;
		// A relay publishes what its client reads and subscribes to what it publishes.
		let mut moq = moq_net::link::Service::new().with_stats(stats).with_limits(limits);
		if let Some(subscriber) = subscriber {
			moq = moq.with_publisher(subscriber);
		}
		if let Some(publisher) = publisher {
			moq = moq.with_subscriber(publisher);
		}
		if let Some(implementation) = &tunnels.implementation {
			moq = moq.with_implementation(&**implementation);
		}
		let tunnels = tunnels.admitted(&lease);
		Ok((Self { moq, tunnels }, lease))
	}

	/// How the link of a peer that says `peer` of itself runs, granting it nothing until `lease`
	/// does. Another relay chose this one, so it knows what the link costs, and how its routes rank.
	pub fn config(&self, lease: &auth::Lease, peer: &link::Peer) -> anyhow::Result<link::Config> {
		let mut config = self.tunnels.attach(self.moq.config()?).with_cost(peer.cost);
		config.grant = None;
		if lease.granted().link.is_some() {
			config.priority = peer.priority;
		}
		Ok(config)
	}

	/// Run both over `link`, started by [`Self::config`], where `lease` says from here. The link
	/// closes when the lease no longer holds.
	pub fn start<S: Boxable>(
		self,
		link: &link::Link<S>,
		lease: auth::Lease,
	) -> anyhow::Result<(Session, auth::Lease, Running<S>)> {
		let now = kio::clock::now();
		let tunnels = self.tunnels.start(link, now)?;
		let (session, moq) = self.moq.start(link, now)?;
		let control = link.control();
		let lease = (lease.preparing(
			auth::Handle::Link(control.clone()),
			auth::Requests::Link(control.clone()),
			None,
		))
		.inspect_err(|err| control.close(auth::code(&err.into()), &err.to_string()))?;
		Ok((session.into(), lease, Running { moq, tunnels }))
	}
}

#[cfg(test)]
mod tests;
