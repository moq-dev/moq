//! 1:1 byte-stream tunnels and datagram flows between the relay's clients, and tracks one pushes to
//! another, over the `kixel-00-wip` protocol.
//!
//! Off by default. Once [enabled](field@Config::enabled), the relay offers kixel links ahead of every MoQ
//! version, on its listeners and to its cluster peers. A link carries its peer's MoQ session and
//! its tunnels and flows at once, and a peer that takes none still gets the session. A grant's
//! `dial` and `accept` say who may open either where, and `publish` and `subscribe` grant none.
//!
//! The bytes, the protocol a dial names, and what is said of the dialer pass through as sent:
//! nothing is framed, cached, or read here. See [`kixel_net::stream`] and [`kixel_net::datagram`].
//!
//! A client with a `push` grant pushes a track to a path, which goes to the closest client that
//! `listen`s at the longest prefix covering it, across the cluster. No other sees it: it is in no
//! origin, no one is told of it, and none can subscribe to it. See [`moq_net::link::push`].

use std::{collections::BTreeMap, convert::Infallible, num::NonZeroU64, sync::Arc, time::Duration};

use anyhow::Context;
use kixel_net::{
	NodeId, datagram,
	link::{self, Attach, Service},
	stream::{self, Metadata, Role, Switch},
	transport::poll::Boxable,
};
use moq_net::{Path, cache, link::push, track};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::{Size, auth, cluster::Scoped, connection::Session};

/// Kixel connections, and the tunnels, flows, and pushed tracks they carry (`[kixel]`).
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Carry 1:1 byte-stream tunnels and datagram flows, and tracks pushed to a listener, over kixel
	/// links on every listener and to every cluster peer, which carry MoQ sessions too. Off by
	/// default: the protocol is a draft that changes between releases.
	#[usage(
		name = "kixel",
		long = "kixel",
		env = "MOQ_KIXEL",
		setting = "kixel.enabled",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub enabled: Option<bool>,

	/// What this relay says of itself on the tunnels and flows it dials and the tracks it pushes for
	/// itself, as an auth server's `metadata` does of a client on theirs. At most 64 entries and 4,096 bytes of keys and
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

/// Limits on the tunnels, flows, and pushes of one client.
#[derive(usage_rs::Args, Clone, Debug, PartialEq, Deserialize, Serialize)]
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
	/// Maximum datagram flows a client may have open at once of those it dialed, and as many of
	/// those it accepted. One past either is refused for want of room; the connection stays.
	#[usage(
		long = "kixel-client-flows",
		env = "MOQ_KIXEL_CLIENT_FLOWS",
		default = "128",
		setting = "kixel.client.flows"
	)]
	pub flows: usize,
	/// Bytes the relay holds for one tunnel or flow each way while the next hop takes no more, e.g.
	/// "64KiB". Past it, flow control holds a tunnel's sender back, and a flow loses its oldest
	/// datagrams. The link's transport takes from its flows in turn, a few milliseconds ahead of what
	/// it sends. Once those waiting for it hold four times this between them, the ones past an equal
	/// share of that lose their oldest too.
	#[usage(
		long = "kixel-client-buffer",
		env = "MOQ_KIXEL_CLIENT_BUFFER",
		default = "64KiB",
		setting = "kixel.client.buffer"
	)]
	pub buffer: Size,
	/// Maximum tracks a client may push at once, and as many pushed to it. One past either is
	/// refused for want of room; the connection stays.
	#[usage(
		long = "kixel-client-pushes",
		env = "MOQ_KIXEL_CLIENT_PUSHES",
		default = "1024",
		setting = "kixel.client.pushes"
	)]
	pub pushes: usize,
	/// Maximum groups of pushed tracks on their way at once from a client, and as many to it. One
	/// past either costs the least urgent of them.
	#[usage(
		long = "kixel-client-push-groups",
		env = "MOQ_KIXEL_CLIENT_PUSH_GROUPS",
		default = "1024",
		setting = "kixel.client.push_groups"
	)]
	pub push_groups: usize,
	/// Bytes the relay holds of the latest groups of the tracks a client pushes, e.g. "64MiB".
	/// Past them, the least urgent track loses its latest group.
	#[usage(
		long = "kixel-client-push-buffer",
		env = "MOQ_KIXEL_CLIENT_PUSH_BUFFER",
		default = "64MiB",
		setting = "kixel.client.push_buffer"
	)]
	pub push_buffer: Size,
}

impl Default for Client {
	fn default() -> Self {
		Self {
			tunnels: 128,
			flows: 128,
			buffer: Size::from(64 << 10),
			pushes: 1024,
			push_groups: 1024,
			push_buffer: Size::from(64 << 20),
		}
	}
}

/// Limits on the tunnels, flows, and pushes over one connection to another relay.
#[derive(usage_rs::Args, Clone, Debug, PartialEq, Deserialize, Serialize)]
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
	/// Maximum datagram flows the other relay may have open here at once, whoever dialed them, and
	/// as many open there from here. One past either is refused for want of room; the connection
	/// stays.
	#[usage(
		long = "kixel-peer-flows",
		env = "MOQ_KIXEL_PEER_FLOWS",
		default = "1024",
		setting = "kixel.peer.flows"
	)]
	pub flows: usize,
	/// Bytes the relay holds for one tunnel or flow each way while the next hop takes no more, e.g.
	/// "64KiB". Past it, flow control holds a tunnel's sender back, and a flow loses its oldest
	/// datagrams. The link's transport takes from its flows in turn, a few milliseconds ahead of what
	/// it sends. Once those waiting for it hold four times this between them, the ones past an equal
	/// share of that lose their oldest too.
	#[usage(
		long = "kixel-peer-buffer",
		env = "MOQ_KIXEL_PEER_BUFFER",
		default = "64KiB",
		setting = "kixel.peer.buffer"
	)]
	pub buffer: Size,
	/// Maximum tracks the other relay may push here at once, whoever publishes them, and as many
	/// pushed to it. One past either is refused for want of room; the connection stays.
	#[usage(
		long = "kixel-peer-pushes",
		env = "MOQ_KIXEL_PEER_PUSHES",
		default = "8192",
		setting = "kixel.peer.pushes"
	)]
	pub pushes: usize,
	/// Maximum groups of pushed tracks on their way at once from the other relay, and as many to
	/// it. One past either costs the least urgent of them.
	#[usage(
		long = "kixel-peer-push-groups",
		env = "MOQ_KIXEL_PEER_PUSH_GROUPS",
		default = "8192",
		setting = "kixel.peer.push_groups"
	)]
	pub push_groups: usize,
	/// Bytes the relay holds of the latest groups of the tracks the other relay pushes, e.g.
	/// "256MiB". Past them, the least urgent track loses its latest group.
	#[usage(
		long = "kixel-peer-push-buffer",
		env = "MOQ_KIXEL_PEER_PUSH_BUFFER",
		default = "256MiB",
		setting = "kixel.peer.push_buffer"
	)]
	pub push_buffer: Size,
}

impl Default for Peer {
	fn default() -> Self {
		Self {
			tunnels: 1024,
			flows: 1024,
			buffer: Size::from(64 << 10),
			pushes: 8192,
			push_groups: 8192,
			push_buffer: Size::from(256 << 20),
		}
	}
}

/// Limits on what one link carries beside its MoQ session.
#[derive(Clone, Copy)]
struct Limits {
	tunnels: stream::Limits,
	flows: datagram::Limits,
	push: push::Limits,
}

/// What the setting `name` allows, which may not be nothing or everything.
fn bytes(size: Size, name: &str) -> anyhow::Result<u64> {
	(size.resolve()?)
		.filter(|bytes| *bytes > 0)
		.with_context(|| format!("{name} = {size} is refused: write a size above zero"))
}

impl Limits {
	/// Those of the sizes in `section`, and the default counts.
	fn sized(buffer: Size, push_buffer: Size, section: &str) -> anyhow::Result<Self> {
		let mut limits = Self {
			tunnels: Default::default(),
			flows: Default::default(),
			push: Default::default(),
		};
		let buffer = usize::try_from(bytes(buffer, &format!("{section}.buffer"))?)
			.with_context(|| format!("{section}.buffer is too large"))?;
		(limits.tunnels.buffer, limits.flows.buffer) = (buffer, buffer);
		limits.push.bytes = bytes(push_buffer, &format!("{section}.push_buffer"))?;
		Ok(limits)
	}
}

impl Client {
	fn resolve(&self) -> anyhow::Result<Limits> {
		let mut limits = Limits::sized(self.buffer, self.push_buffer, "kixel.client")?;
		(limits.tunnels.tunnels, limits.flows.flows) = (self.tunnels, self.flows);
		(limits.push.publishes, limits.push.groups) = (self.pushes, self.push_groups);
		Ok(limits)
	}
}

impl Peer {
	fn resolve(&self) -> anyhow::Result<Limits> {
		let mut limits = Limits::sized(self.buffer, self.push_buffer, "kixel.peer")?;
		(limits.tunnels.tunnels, limits.flows.flows) = (self.tunnels, self.flows);
		(limits.push.publishes, limits.push.groups) = (self.pushes, self.push_groups);
		Ok(limits)
	}
}

impl Config {
	/// Whether links are on.
	fn enabled(&self) -> bool {
		self.enabled.unwrap_or_default()
	}

	/// Refuse limits or metadata no tunnel could run with, and metadata nothing would say.
	pub(crate) fn check(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.enabled() || self.metadata.is_empty(),
			"[kixel.metadata] requires --kixel=true"
		);
		self.resolve().map(drop)
	}

	fn resolve(&self) -> anyhow::Result<Resolved> {
		Ok(Resolved {
			client: self.client.resolve()?,
			peer: self.peer.resolve()?,
			metadata: Metadata::new(self.metadata.clone()).context("invalid [kixel.metadata]")?,
		})
	}

	/// How the listeners take links, or `None` while this is off; see [`Resolved::listen`].
	pub(crate) fn listen(&self, client: u64, peer: NonZeroU64) -> anyhow::Result<Option<moq_tokio::link::Config>> {
		match self.enabled() {
			true => Ok(Some(self.resolve()?.listen(client, peer))),
			false => Ok(None),
		}
	}
}

#[derive(Clone)]
struct Resolved {
	client: Limits,
	peer: Limits,
	metadata: Metadata,
}

impl Resolved {
	/// How a listener takes links, where a client may send `client` bytes in all and a peer `peer`.
	/// It sets each connection up before it learns which of the two it is.
	fn listen(&self, client: u64, peer: NonZeroU64) -> moq_tokio::link::Config {
		let client = NonZeroU64::new(client).unwrap_or(NonZeroU64::MIN);
		let window = (self.client.tunnels.initial_window(client)).min(self.peer.tunnels.initial_window(peer));
		moq_tokio::link::Config::default().with_initial_window(window)
	}
}

/// Everything a relay carries over its kixel links, to open and take some of its own.
///
/// From [`Cluster::kixel`](crate::cluster::Cluster::kixel). Each of the three goes by claims of its
/// own: what is accepted among the [tunnels](Self::tunnels) serves no [flow](Self::flows), and
/// takes no [push](Self::push). Clones share it.
///
/// What the relay opens or claims for itself is held to no grant, and its paths are absolute. A
/// client still reaches a claim here only where its own grant lets it.
///
/// Each open takes the metadata that says who it is from. `None` says what the relay is
/// [configured](Config::metadata) to say of itself, and `Some` says that instead, where an empty set
/// is someone unknown.
#[derive(Clone)]
pub struct Kixel {
	tunnels: Switch,
	flows: datagram::Switch,
	pushes: push::Switch,
	resolved: Arc<Resolved>,
	/// What this relay names itself on the links it accepts. `None` names its core alone.
	implementation: Option<Arc<str>>,
	alive: Alive,
}

/// Keeps routing up until the last clone drops.
type Alive = Arc<oneshot::Sender<Infallible>>;

impl std::fmt::Debug for Kixel {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Kixel").finish_non_exhaustive()
	}
}

impl Kixel {
	/// Carry tunnels, flows, and pushed tracks as `node`, with what keeps their routes current until
	/// every clone drops, or `None` while `config` has them off. A link its peer closes cleanly has `drain_timeout` to
	/// deliver what arrived. The links it accepts name `implementation`, or its core alone.
	pub(crate) fn new(
		config: &Config,
		node: NodeId,
		drain_timeout: Duration,
		implementation: Option<&str>,
	) -> anyhow::Result<Option<(Self, impl Future<Output = ()> + Send + 'static)>> {
		config.check()?;
		if !config.enabled() {
			return Ok(None);
		}
		let mut resolved = config.resolve()?;
		resolved.client.tunnels.drain_timeout = drain_timeout;
		resolved.peer.tunnels.drain_timeout = drain_timeout;
		let now = kio::clock::now();
		let (tunnels, timers) = Switch::new(Some(node), now);
		let (flows, flow_timers) = datagram::Switch::new(Some(node), now);
		let (pushes, push_timers) = push::Switch::new(Some(node), now);
		let (alive, gone) = oneshot::channel();
		let kixel = Self {
			tunnels,
			flows,
			pushes,
			resolved: Arc::new(resolved),
			implementation: implementation.map(Arc::from),
			alive: Arc::new(alive),
		};
		let routing = async move {
			tokio::select! {
				_ = gone => {}
				never = timers.run() => match never {},
				never = flow_timers.run() => match never {},
				never = push_timers.run() => match never {},
			}
		};
		Ok(Some((kixel, routing)))
	}

	/// The 1:1 byte streams it carries.
	pub fn tunnels(&self) -> Tunnels {
		Tunnels {
			switch: self.tunnels.clone(),
			metadata: self.resolved.metadata.clone(),
			_alive: self.alive.clone(),
		}
	}

	/// The 1:1 datagram flows it carries.
	pub fn flows(&self) -> Flows {
		Flows {
			switch: self.flows.clone(),
			metadata: self.resolved.metadata.clone(),
			_alive: self.alive.clone(),
		}
	}

	/// The tracks pushed through it.
	pub fn push(&self) -> Push {
		Push {
			switch: self.pushes.clone(),
			metadata: self.resolved.metadata.clone(),
			_alive: self.alive.clone(),
		}
	}

	/// How the link of an admitted peer carries tunnels, flows, and pushes: the lease's word is taken
	/// for who a client is, and another relay's for whom it passes on.
	fn admitted(&self, lease: &auth::Lease) -> Carried {
		let granted = lease.granted();
		if granted.link.is_some() {
			return self.scoped(granted, Roles::mesh(), self.resolved.peer);
		}
		let (dials, pushes) = (lease.metadata(), lease.metadata());
		let roles = Roles {
			tunnels: Role::Relay(Arc::new(move |path| said(dials.dialed(path.as_str())?))),
			push: Role::Relay(Arc::new(move |path| said(pushes.pushed(path.as_str())?))),
		};
		self.scoped(granted, roles, self.resolved.client)
	}

	/// What a link to another relay that this one trusts carries beside its MoQ session: nothing
	/// where the peer may neither dial nor accept, nor push nor listen.
	pub(crate) fn dialed(&self, granted: &auth::Granted) -> moq_tokio::link::Services {
		let services = moq_tokio::link::Services::default();
		let Carried {
			tunnels,
			datagrams,
			push,
		} = self.carried(granted);
		let services = match granted.tunnels() {
			true => services.with_tunnels(tunnels).with_datagrams(datagrams),
			false => services,
		};
		match granted.pushes() {
			true => services.with_push(push),
			false => services,
		}
	}

	/// How a link to another relay carries all of it, letting the peer do no more than `granted` says.
	pub(crate) fn carried(&self, granted: &auth::Granted) -> Carried {
		let Carried {
			tunnels,
			datagrams,
			push,
		} = self.scoped(granted, Roles::mesh(), self.resolved.peer);
		let (dial, accept) = (&granted.dial, &granted.accept);
		Carried {
			tunnels: tunnels.with_dial(dial.clone()).with_accept(accept.clone()),
			datagrams: datagrams.with_dial(dial.clone()).with_accept(accept.clone()),
			push: push.with_push(granted.push.clone()).with_listen(granted.listen.clone()),
		}
	}

	/// How a listener takes links; see [`Resolved::listen`].
	#[cfg(feature = "web")]
	pub(crate) fn listen(&self, client: u64, peer: NonZeroU64) -> moq_tokio::link::Config {
		self.resolved.listen(client, peer)
	}

	fn scoped(&self, granted: &auth::Granted, roles: Roles, limits: Limits) -> Carried {
		// A hidden prefix is only kept from readers who list what is there. Whoever dials or pushes
		// names it.
		let attach = |node: &kixel_net::route::Node| {
			Attach::new(node.clone())
				.with_root(granted.root.clone())
				.with_local(granted.link.is_none())
				.with_upstream(granted.link == Some(moq_auth::Link::Upstream))
				.with_hidden(true)
		};
		let tunnels = stream::Config::new(roles.tunnels.clone()).with_limits(limits.tunnels);
		let flows = datagram::Config::new(roles.tunnels).with_limits(limits.flows);
		Carried {
			tunnels: moq_tokio::link::Tunnels::new(self.tunnels.clone(), tunnels)
				.with_attach(attach(self.tunnels.node())),
			datagrams: moq_tokio::link::Datagrams::new(self.flows.clone(), flows)
				.with_attach(attach(self.flows.node())),
			push: moq_tokio::link::Push::new(self.pushes.clone(), roles.push, limits.push)
				.with_attach(attach(self.pushes.node())),
		}
	}
}

/// The byte streams a relay carries, to accept and dial some of its own. Clones share them.
#[derive(Clone)]
pub struct Tunnels {
	switch: Switch,
	metadata: Metadata,
	_alive: Alive,
}

impl std::fmt::Debug for Tunnels {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Tunnels").finish_non_exhaustive()
	}
}

impl Tunnels {
	/// Accept the tunnels dialed at or below a prefix, from this relay's clients and its peers'.
	/// A prefix already accepted under the same Identity is refused.
	pub fn accept(&self, claim: stream::Claim) -> Result<stream::Acceptor, stream::Error> {
		self.switch.accept(claim)
	}

	/// Dial for the relay itself, saying `metadata` of who dials, or [its own](Config::metadata).
	///
	/// Returns once a way to the path is known. [`Dial::metadata`](stream::Dial::metadata) must be
	/// empty, as `metadata` is said in its place.
	pub async fn dial(
		&self,
		mut dial: stream::Dial,
		metadata: Option<Metadata>,
	) -> Result<stream::Dialed, stream::Error> {
		say(&mut dial.metadata, metadata, &self.metadata).map_err(stream::Error::Invalid)?;
		self.switch.dial(&dial).await
	}
}

/// The datagram flows a relay carries, to accept and dial some of its own. Clones share them.
#[derive(Clone)]
pub struct Flows {
	switch: datagram::Switch,
	metadata: Metadata,
	_alive: Alive,
}

impl std::fmt::Debug for Flows {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Flows").finish_non_exhaustive()
	}
}

impl Flows {
	/// Accept the flows dialed at or below a prefix, from this relay's clients and its peers'.
	/// A prefix already accepted under the same Identity is refused.
	pub fn accept(&self, claim: stream::Claim) -> Result<datagram::Acceptor, stream::Error> {
		self.switch.accept(claim)
	}

	/// Dial for the relay itself, saying `metadata` of who dials, or [its own](Config::metadata).
	///
	/// Returns once a way to the path is known. [`Dial::metadata`](stream::Dial::metadata) must be
	/// empty, as `metadata` is said in its place.
	pub async fn dial(
		&self,
		mut dial: stream::Dial,
		metadata: Option<Metadata>,
	) -> Result<datagram::Dialing, stream::Error> {
		say(&mut dial.metadata, metadata, &self.metadata).map_err(stream::Error::Invalid)?;
		self.switch.dial(&dial).await
	}
}

/// The tracks pushed through a relay, to take and push some of its own. Clones share them.
#[derive(Clone)]
pub struct Push {
	switch: push::Switch,
	metadata: Metadata,
	_alive: Alive,
}

impl std::fmt::Debug for Push {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Push").finish_non_exhaustive()
	}
}

impl Push {
	/// Take the tracks pushed at or below a prefix, from this relay's clients and its peers'.
	/// A prefix already listened at under the same Identity is refused.
	pub fn listen(&self, claim: push::Claim) -> Result<push::Listener, push::Error> {
		self.switch.listen(claim)
	}

	/// Whether someone reachable listens at `path`, once that differs from `was`. Start from
	/// `false`.
	pub async fn listening(&self, path: &Path, was: bool) -> bool {
		self.switch.listening(path, was).await
	}

	/// Push `track` for the relay itself, saying `metadata` of who publishes, or
	/// [its own](Config::metadata).
	///
	/// Returns once a way to the path is known, and is refused when nobody [listens](Self::listening)
	/// there. [`Offer::metadata`](push::Offer::metadata) must be empty, as `metadata` is said in its
	/// place.
	pub async fn publish(
		&self,
		mut offer: push::Offer,
		track: &track::Producer,
		metadata: Option<Metadata>,
	) -> Result<push::Publish, push::Error> {
		say(&mut offer.metadata, metadata, &self.metadata).map_err(push::Error::Invalid)?;
		self.switch.publish(&offer, track).await
	}

	/// What holds the tracks on their way, whose groups the relay gives up on time.
	///
	/// Make the broadcast of a track [published](Self::publish) here with it, or with another pool
	/// something [polls](cache::Pool::poll).
	pub fn pool(&self) -> &cache::Pool {
		self.switch.pool()
	}
}

/// Have an open say `metadata` in `slot`, or `default` where it is `None`. A slot already filled is
/// refused rather than lost.
fn say(slot: &mut Metadata, metadata: Option<Metadata>, default: &Metadata) -> Result<(), &'static str> {
	if !slot.is_empty() {
		return Err("metadata in the request, which is said beside it");
	}
	*slot = metadata.unwrap_or_else(|| default.clone());
	Ok(())
}

/// Who says who a link's traffic is from: each right names a client by a credential of its own.
struct Roles {
	/// For tunnels and flows, which one `dial` covers.
	tunnels: Role,
	push: Role,
}

impl Roles {
	/// Another relay's word is taken for all of it.
	fn mesh() -> Self {
		Self {
			tunnels: Role::Mesh,
			push: Role::Mesh,
		}
	}
}

/// What a link carries beside its MoQ session.
pub(crate) struct Carried {
	pub tunnels: moq_tokio::link::Tunnels,
	pub datagrams: moq_tokio::link::Datagrams,
	pub push: moq_tokio::link::Push,
}

impl Carried {
	/// Have a link that runs as `config` says carry all of it too, once [started](Self::start), but
	/// for the flows where its transport carries no `datagrams`.
	pub fn attach(&self, config: link::Config, datagrams: bool) -> link::Config {
		let config = self.push.attach(self.tunnels.attach(config));
		match datagrams {
			true => self.datagrams.attach(config),
			false => config,
		}
	}

	/// Carry what was [attached](Self::attach) over `link` while the driver runs.
	pub fn start<S: Boxable>(&self, link: &link::Link<S>, now: kio::clock::Instant) -> anyhow::Result<Driver<S>> {
		let datagrams = link.service(Service::Datagram);
		Ok(Driver {
			tunnels: self.tunnels.start(link, now)?,
			datagrams: datagrams.map(|_| self.datagrams.start(link)).transpose()?,
			push: self.push.start(link)?,
		})
	}
}

/// Runs what a link [carries](Carried) until it closes.
pub(crate) struct Driver<S: Boxable> {
	tunnels: stream::Driver<S>,
	datagrams: Option<datagram::Driver<S>>,
	push: push::Driver,
}

impl<S: Boxable> Driver<S> {
	pub async fn run(self) {
		let datagrams = async move {
			if let Some(datagrams) = self.datagrams {
				datagrams.run().await;
			}
		};
		tokio::join!(self.tunnels.run(), datagrams, self.push.run());
	}
}

/// What the auth server says of a client, in a grant's metadata, as a link carries it.
fn said(entries: Arc<BTreeMap<String, String>>) -> Option<Metadata> {
	// A valid grant's metadata is held to the same limits.
	Metadata::new(entries.iter().map(|(key, value)| (key.as_str(), value.as_str())))
		.inspect_err(|err| tracing::warn!(%err, "refused a client whose grant's metadata cannot go on"))
		.ok()
}

/// What an admitted peer's link carries: its MoQ session, and the rest beside it.
pub(crate) struct Terms {
	moq: moq_net::link::Service,
	carried: Carried,
}

/// Runs what a link carries, beside the link's own driver.
pub(crate) struct Running<S: Boxable> {
	pub moq: moq_net::Driver,
	pub rest: Driver<S>,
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
			kixel,
			..
		} = admitted;
		let kixel = kixel.context("a link where this relay takes none")?;
		// A relay publishes what its client reads and subscribes to what it publishes.
		let mut moq = moq_net::link::Service::new().with_stats(stats).with_limits(limits);
		if let Some(subscriber) = subscriber {
			moq = moq.with_publisher(subscriber);
		}
		if let Some(publisher) = publisher {
			moq = moq.with_subscriber(publisher);
		}
		if let Some(implementation) = &kixel.implementation {
			moq = moq.with_implementation(&**implementation);
		}
		let carried = kixel.admitted(&lease);
		Ok((Self { moq, carried }, lease))
	}

	/// How the link of a peer that says `peer` of itself runs, granting it nothing until `lease`
	/// does. Another relay chose this one, so it knows what the link costs, and how its routes rank.
	pub fn config(&self, lease: &auth::Lease, peer: &link::Peer) -> anyhow::Result<link::Config> {
		// A peer runs flows only over a transport that carries datagrams.
		let datagrams = peer.services.contains(&Service::Datagram);
		let mut config = (self.carried.attach(self.moq.config()?, datagrams)).with_cost(peer.cost);
		config.grant = None;
		if lease.granted().link.is_some() {
			config.priority = peer.priority;
		}
		Ok(config)
	}

	/// Run all of it over `link`, started by [`Self::config`], where `lease` says from here. The link
	/// closes when the lease no longer holds.
	pub fn start<S: Boxable>(
		self,
		link: &link::Link<S>,
		lease: auth::Lease,
	) -> anyhow::Result<(Session, auth::Lease, Running<S>)> {
		let now = kio::clock::now();
		let rest = self.carried.start(link, now)?;
		let (session, moq) = self.moq.start(link, now)?;
		let control = link.control();
		let lease = (lease.preparing(
			auth::Handle::Link(control.clone()),
			auth::Requests::Link(control.clone()),
			None,
		))
		.inspect_err(|err| control.close(auth::code(&err.into()), &err.to_string()))?;
		Ok((session.into(), lease, Running { moq, rest }))
	}
}

#[cfg(test)]
mod tests;
