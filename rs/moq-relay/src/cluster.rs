use std::{
	collections::{BTreeMap, HashMap},
	panic::RefUnwindSafe,
	path::PathBuf,
	pin::Pin,
	sync::{
		Arc, Mutex, PoisonError,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

use anyhow::Context;
use futures::{FutureExt as _, StreamExt as _};
use moq_net::origin;
use moq_net::{Path, stats::Tier};
use std::num::NonZeroUsize;
use std::task::Poll;

use crate::critical::Child;
use tracing::Instrument as _;
use url::Url;

use crate::auth;

/// Dynamic cluster peer-list configuration.
pub mod api;
#[cfg(target_os = "linux")]
pub(crate) mod beside;
mod key;
mod lan;
pub mod listen;

pub use crate::nodes::{PeerConnection, PeerSnapshot, PeerState, Peers};
pub(crate) use key::PeerKey;

/// The request path prefix a LAN mesh dial presents, marking it as a peer rather
/// than an ordinary publisher or viewer on the same listener.
pub(crate) const CLUSTER_PATH: &str = "/.cluster";

/// How often the relay re-checks an http(s) `--cluster-api-url` endpoint. The
/// cache suppresses the actual network round-trip while the cached
/// list is still fresh (per the response's `Cache-Control`), so this is the floor
/// on responsiveness, not on origin load: a tighter `max-age` means more of these
/// ticks turn into real conditional GETs.
const CONNECT_API_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// How long a peer client's reconnect loop retries before the redial loop takes over,
/// resolving the peer's addresses again.
const PEER_RETRY: Duration = Duration::from_secs(10);

/// One cluster peer to dial, as listed in [`Config::connect`] or returned
/// by an `api.url` endpoint.
///
/// Accepts a URL string or an object with `url` plus
/// policy: `cost` prices the link, `token` carries the peer's credential,
/// `upstream` marks the link upstream, so it is never offered a route learned
/// on another upstream link, and `priority` ranks the routes learned on it. An
/// object `token` behaves exactly like an inline `?jwt=` and is redacted the same
/// way. `root`, `mounts`, `import`, and `export` scope the link as a grant scopes
/// an accepted peer, from this relay's side. `dial` and `accept` name where the peer may
/// dial and accept tunnels here, once `--kixel` is on. Unknown object fields are
/// rejected, as is an object that sets policy while its `url` still carries `?cost=` or `?jwt=`.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Peer {
	url: String,
	cost: Option<u64>,
	token: Option<String>,
	upstream: bool,
	priority: Option<i8>,
	scope: PeerScope,
}

/// What a dialed link exchanges, named from this relay's side: a scoped link
/// exchanges claims only, like a scoped grant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PeerScope {
	/// The local path the link is rooted at: the peer's `x` is this relay's `root/x`.
	root: Option<String>,
	/// Subtrees the peer reads from elsewhere: each path, relative to `root`, resolves
	/// at the absolute local path it maps to. Read-only.
	mounts: BTreeMap<String, String>,
	/// What the peer may publish here, relative to `root`. Absent takes everything.
	import: Option<moq_net::Prefixes>,
	/// What the peer may read from here, relative to `root`. Absent offers everything.
	export: Option<moq_net::Prefixes>,
	/// Where the peer may dial tunnels here, relative to `root`. Absent allows them everywhere,
	/// unless anything else here is set, which allows none: a scoped peer is often another
	/// operator's, and whoever may dial is believed about who is dialing.
	dial: Option<moq_net::Prefixes>,
	/// Where the peer may accept tunnels, relative to `root`. Absent is as for `dial`.
	accept: Option<moq_net::Prefixes>,
}

impl PeerScope {
	fn is_empty(&self) -> bool {
		*self == Self::default()
	}

	/// The grant an accepted peer would need to be scoped as this link is, linked as
	/// `link`. Fails on an invalid path, or a link that exchanges nothing.
	fn granted(&self, link: moq_auth::Link) -> anyhow::Result<auth::Granted> {
		let all = moq_net::Prefixes::all;
		let import = self.import.clone().unwrap_or_else(all);
		let export = self.export.clone().unwrap_or_else(all);
		let tunnels = |named: &Option<moq_net::Prefixes>| match named {
			Some(named) => named.clone(),
			None if self.is_empty() => all(),
			None => moq_net::Prefixes::new(),
		};
		let (dial, accept) = (tunnels(&self.dial), tunnels(&self.accept));
		anyhow::ensure!(
			[&import, &export, &dial, &accept].iter().any(|named| !named.is_empty()),
			"cluster peer imports and exports nothing and carries no tunnels; remove it instead"
		);
		let mut grant = moq_auth::Grant::new(import, export);
		grant.dial = dial;
		grant.accept = accept;
		grant.root = Some(self.root.clone().unwrap_or_default());
		grant.mounts = self.mounts.clone();
		grant.link = Some(link);
		auth::Granted::new("/", &grant).map_err(|err| anyhow::anyhow!("cluster peer scope: {err}"))
	}
}

impl std::fmt::Debug for Peer {
	/// Redact credentials: [`crate::Config::load`] traces the whole resolved config,
	/// so a derived `Debug` would print cluster credentials into logs.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let url = configured_url(&self.url).ok();
		f.debug_struct("Peer")
			.field("url", &url.as_ref().map(moq_tokio::RedactedUrl::new))
			.field("cost", &self.cost)
			.field("token", &self.token.as_ref().map(|_| "..."))
			.field("upstream", &self.upstream)
			.field("priority", &self.priority)
			.field("scope", &self.scope)
			.finish()
	}
}

impl Peer {
	/// Dial this URL, with no policy.
	pub fn new(url: impl Into<String>) -> Self {
		Self {
			url: url.into(),
			cost: None,
			token: None,
			upstream: false,
			priority: None,
			scope: PeerScope::default(),
		}
	}

	/// The peer address, as configured. May carry `?cost=` / `?jwt=` in the
	/// legacy string form.
	pub fn url(&self) -> &str {
		&self.url
	}

	/// What this relay charges to pull from the peer. None prices the link at 1.
	pub fn cost(&self) -> Option<u64> {
		self.cost
	}

	/// The peer's credential, replacing an inline `?jwt=`.
	pub fn token(&self) -> Option<&str> {
		self.token.as_deref()
	}

	/// Whether the link is upstream: it is never offered a route learned on
	/// another upstream link.
	pub fn upstream(&self) -> bool {
		self.upstream
	}

	/// Price the link this peer is dialed on.
	pub fn with_cost(mut self, cost: u64) -> Self {
		self.cost = Some(cost);
		self
	}

	/// Present this credential instead of an inline `?jwt=`.
	pub fn with_token(mut self, token: impl Into<String>) -> Self {
		self.token = Some(token.into());
		self
	}

	/// Mark the link upstream.
	pub fn with_upstream(mut self, upstream: bool) -> Self {
		self.upstream = upstream;
		self
	}

	/// The rank of the routes learned on this link; see [`origin::Producer::with_priority`].
	/// None is the neutral 0.
	pub fn priority(&self) -> Option<i8> {
		self.priority
	}

	/// Rank the routes learned on this link: higher wins before cost.
	pub fn with_priority(mut self, priority: i8) -> Self {
		self.priority = Some(priority);
		self
	}

	/// The local path the link is rooted at. None is the root.
	pub fn root(&self) -> Option<&str> {
		self.scope.root.as_deref()
	}

	/// Root the link at this local path, so the peer's `x` is this relay's `root/x`.
	pub fn with_root(mut self, root: impl Into<String>) -> Self {
		self.scope.root = Some(root.into());
		self
	}

	/// Subtrees the peer reads from elsewhere, by path relative to the root.
	pub fn mounts(&self) -> &BTreeMap<String, String> {
		&self.scope.mounts
	}

	/// Let the peer read the absolute local `target` at `at`, relative to the root.
	pub fn with_mount(mut self, at: impl Into<String>, target: impl Into<String>) -> Self {
		self.scope.mounts.insert(at.into(), target.into());
		self
	}

	/// What the peer may publish here, relative to the root. None takes everything.
	pub fn import(&self) -> Option<&moq_net::Prefixes> {
		self.scope.import.as_ref()
	}

	/// Take only these prefixes from the peer.
	pub fn with_import(mut self, import: impl Into<moq_net::Prefixes>) -> Self {
		self.scope.import = Some(import.into());
		self
	}

	/// What the peer may read from here, relative to the root. None offers everything.
	pub fn export(&self) -> Option<&moq_net::Prefixes> {
		self.scope.export.as_ref()
	}

	/// Offer only these prefixes to the peer.
	pub fn with_export(mut self, export: impl Into<moq_net::Prefixes>) -> Self {
		self.scope.export = Some(export.into());
		self
	}

	/// Where the peer may dial tunnels here, relative to the root. None is everywhere on a peer
	/// that names no scope, and nowhere on one that does.
	pub fn dial(&self) -> Option<&moq_net::Prefixes> {
		self.scope.dial.as_ref()
	}

	/// Let the peer dial tunnels only here, and believe what it says of who is dialing.
	pub fn with_dial(mut self, dial: impl Into<moq_net::Prefixes>) -> Self {
		self.scope.dial = Some(dial.into());
		self
	}

	/// Where the peer may accept tunnels, relative to the root. None is as for [`Self::dial`].
	pub fn accept(&self) -> Option<&moq_net::Prefixes> {
		self.scope.accept.as_ref()
	}

	/// Let the peer accept tunnels only here.
	pub fn with_accept(mut self, accept: impl Into<moq_net::Prefixes>) -> Self {
		self.scope.accept = Some(accept.into());
		self
	}
}

impl std::str::FromStr for Peer {
	type Err = anyhow::Error;

	/// Parse a bare peer URL, preserving CLI input. Fails on an invalid URL
	/// without echoing any inline credential.
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		peer_url(s)?;
		Ok(Self::new(s))
	}
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerObject {
	url: String,
	#[serde(default)]
	cost: Option<u64>,
	#[serde(default)]
	token: Option<String>,
	#[serde(default)]
	upstream: bool,
	#[serde(default)]
	priority: Option<i8>,
	#[serde(default)]
	root: Option<String>,
	#[serde(default)]
	mounts: BTreeMap<String, String>,
	#[serde(default)]
	import: Option<moq_net::Prefixes>,
	#[serde(default)]
	export: Option<moq_net::Prefixes>,
	#[serde(default)]
	dial: Option<moq_net::Prefixes>,
	#[serde(default)]
	accept: Option<moq_net::Prefixes>,
}

/// A bare string is the URL form; a map is the object form. Dispatching on the
/// shape ourselves (rather than an untagged enum) keeps serde's real error, so a
/// typo'd field names itself instead of "did not match any variant".
impl<'de> serde::Deserialize<'de> for Peer {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		struct Visitor;

		impl<'de> serde::de::Visitor<'de> for Visitor {
			type Value = Peer;

			fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				f.write_str(
					"a peer URL string or an object with url, cost, token, upstream, priority, root, mounts, import, export, dial, accept",
				)
			}

			fn visit_str<E: serde::de::Error>(self, url: &str) -> Result<Peer, E> {
				Ok(Peer::new(url))
			}

			fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Peer, A::Error> {
				let object: PeerObject =
					serde::Deserialize::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
				Ok(Peer {
					url: object.url,
					cost: object.cost,
					token: object.token,
					upstream: object.upstream,
					priority: object.priority,
					scope: PeerScope {
						root: object.root,
						mounts: object.mounts,
						import: object.import,
						export: object.export,
						dial: object.dial,
						accept: object.accept,
					},
				})
			}
		}

		deserializer.deserialize_any(Visitor)
	}
}

impl serde::Serialize for Peer {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: serde::Serializer,
	{
		if self.cost.is_none()
			&& self.token.is_none()
			&& !self.upstream
			&& self.priority.is_none()
			&& self.scope.is_empty()
		{
			return serializer.serialize_str(&self.url);
		}
		use serde::ser::SerializeMap as _;
		let mut state = serializer.serialize_map(None)?;
		state.serialize_entry("url", &self.url)?;
		if let Some(cost) = &self.cost {
			state.serialize_entry("cost", cost)?;
		}
		if let Some(token) = &self.token {
			state.serialize_entry("token", token)?;
		}
		if self.upstream {
			state.serialize_entry("upstream", &true)?;
		}
		if let Some(priority) = &self.priority {
			state.serialize_entry("priority", priority)?;
		}
		if let Some(root) = &self.scope.root {
			state.serialize_entry("root", root)?;
		}
		if !self.scope.mounts.is_empty() {
			state.serialize_entry("mounts", &self.scope.mounts)?;
		}
		if let Some(import) = &self.scope.import {
			state.serialize_entry("import", import)?;
		}
		if let Some(export) = &self.scope.export {
			state.serialize_entry("export", export)?;
		}
		if let Some(dial) = &self.scope.dial {
			state.serialize_entry("dial", dial)?;
		}
		if let Some(accept) = &self.scope.accept {
			state.serialize_entry("accept", accept)?;
		}
		state.end()
	}
}

/// One peer's stable identity and the dial configuration currently supplied by
/// a discovery source.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DialTarget {
	key: PeerKey,
	/// Never carries `?jwt=`: the credential is [`Self::token`], presented through the
	/// connection's live tokens so a rotation reaches the running session.
	url: Url,
	/// Extra candidates after [`Self::url`], in dial order. Empty for a
	/// non-LAN peer, which has one address.
	urls: Vec<Url>,
	cost: Option<u64>,
	/// Advertised certificate fingerprint to pin. LAN only.
	fingerprint: Option<String>,
	/// Present the mDNS credential on `/.cluster/<credential>` and skip
	/// [`Config::token`]. LAN only.
	lan: bool,
	/// Never offer this peer a route learned on another upstream link.
	upstream: bool,
	/// The rank of the routes learned on the link; see [`Peer::priority`].
	priority: origin::Priority,
	/// What the link exchanges; see [`Peer::root`].
	scope: PeerScope,
	/// The peer's own credential, from an inline `?jwt=` or an object `token`,
	/// which [`Config::token`] never overrides.
	token: Option<String>,
}

impl DialTarget {
	/// Whether `other` is the same peer with the same rights, so whatever else changed, what the
	/// two exchange already may go on.
	fn same_rights(&self, other: &Self) -> bool {
		self.key == other.key
			&& self.fingerprint == other.fingerprint
			&& self.lan == other.lan
			&& self.upstream == other.upstream
			&& self.scope == other.scope
	}

	/// Whether `other` dials the same session as this, differing at most in its
	/// [`token`](Self::token), which a live session renews rather than redials.
	fn same_dial(&self, other: &Self) -> bool {
		let Self {
			key,
			url,
			urls,
			cost,
			fingerprint,
			lan,
			upstream,
			priority,
			scope,
			token: _,
		} = self;
		*key == other.key
			&& *url == other.url
			&& *urls == other.urls
			&& *cost == other.cost
			&& *fingerprint == other.fingerprint
			&& *lan == other.lan
			&& *upstream == other.upstream
			&& *priority == other.priority
			&& *scope == other.scope
	}

	/// The grant this link is scoped as, were the peer to dial in.
	fn granted(&self) -> anyhow::Result<auth::Granted> {
		let link = match self.upstream {
			true => moq_auth::Link::Upstream,
			false => moq_auth::Link::Peer,
		};
		self.scope.granted(link)
	}

	/// Parse a bare peer URL, keeping its inline `?cost=` / `?jwt=`.
	#[cfg(test)]
	fn parse(peer: &str) -> anyhow::Result<Self> {
		Self::from_peer(&Peer::new(peer))
	}

	/// Normalize a configured [`Peer`] into dial state. A bare URL keeps its
	/// inline `?cost=` / `?jwt=`; an object carries policy in its fields instead.
	/// Mixing the two (object policy plus URL params) is rejected rather than
	/// given a precedence a migration could silently get wrong.
	fn from_peer(peer: &Peer) -> anyhow::Result<Self> {
		let mut url = configured_url(&peer.url)?;
		let has_cost = url.query_pairs().any(|(key, _)| key == "cost");
		// An empty `?jwt=` counts as absent, as `moq auth serve` reads it.
		let inline = url
			.query_pairs()
			.find(|(key, value)| key == "jwt" && !value.is_empty())
			.map(|(_, value)| value.into_owned());
		let has_jwt = inline.is_some();
		if url.query_pairs().any(|(key, _)| key == "jwt") {
			strip_jwt(&mut url);
		}
		if peer.cost.is_some() {
			anyhow::ensure!(
				!has_cost,
				"cluster peer sets cost alongside a URL ?cost=; use one or the other"
			);
		}
		let token = peer.token.clone().filter(|token| !token.is_empty());
		if token.is_some() {
			anyhow::ensure!(
				!has_jwt,
				"cluster peer sets token alongside a URL ?jwt=; use one or the other"
			);
		}
		anyhow::ensure!(
			peer.cost != Some(0),
			"cluster peer sets a cost of 0; a link costs at least 1, the price of an unpriced link"
		);
		let cost = peer.cost.or(take_cost(&mut url)?);
		let target = Self {
			key: PeerKey::canonicalize(&peer.url),
			url,
			urls: Vec::new(),
			cost,
			fingerprint: None,
			lan: false,
			upstream: peer.upstream,
			priority: origin::Priority::new(peer.priority.unwrap_or_default()),
			scope: peer.scope.clone(),
			token: token.or(inline),
		};
		target.granted()?;
		Ok(target)
	}

	/// Every address to try, [`Self::url`] first.
	fn addrs(&self) -> Vec<Url> {
		if self.urls.is_empty() {
			vec![self.url.clone()]
		} else {
			self.urls.clone()
		}
	}

	/// A LAN peer's advertised addresses, each carrying that peer's credential, its routes ranked
	/// as `lan` says.
	fn from_lan_peer(peer: &moq_tokio::mdns::Peer, lan: &LanConfig) -> anyhow::Result<Self> {
		let mut urls = peer.urls();
		urls.iter().try_for_each(lan_verified)?;
		let (key, cost) = lan_addresses(&peer.id, &mut urls, &peer.credential)?;
		Ok(Self {
			key,
			url: urls[0].clone(),
			urls,
			cost,
			fingerprint: peer.fingerprint.clone(),
			lan: true,
			upstream: false,
			priority: lan.priority(),
			scope: lan.scope(),
			token: None,
		})
	}
}

/// Refuse a LAN URL whose dial would not verify the peer's certificate: `http://` can fetch the
/// fingerprint it trusts or fall back to `ws://`, and the others carry no TLS, so anyone on the
/// network could answer. A pinned fingerprint changes neither.
fn lan_verified(url: &Url) -> anyhow::Result<()> {
	anyhow::ensure!(
		matches!(url.scheme(), "https" | "moqt" | "moql" | "wss" | "tls"),
		"a LAN peer needs an https, moqt, moql, wss, or tls URL, not {}://",
		url.scheme()
	);
	Ok(())
}

/// Keep the advertised identity separate from the temporary credential on each dial URL.
fn lan_addresses(id: &str, urls: &mut [Url], credential: &str) -> anyhow::Result<(PeerKey, Option<u64>)> {
	anyhow::ensure!(!urls.is_empty(), "peer advertised no reachable address");
	// The advertised node URL is the sole address when present. Without it
	// the id is an opaque mDNS instance, which need not parse as a host.
	let mut cost = None;
	for url in urls {
		normalize_peer(url)?;
		cost = cost.or(take_cost(url)?);
		strip_jwt(url);
		url.set_path(&format!("{CLUSTER_PATH}/{credential}"));
	}
	Ok((PeerKey::canonicalize(id), cost))
}

/// Parse a complete dynamic peer list before mutating the live dial set. A bad
/// entry or conflicting duplicate rejects the whole update, preserving the
/// last-known-good topology.
fn parse_peer_list(list: Vec<Peer>) -> anyhow::Result<HashMap<PeerKey, DialTarget>> {
	let mut desired = HashMap::new();
	for (index, peer) in list.into_iter().enumerate() {
		let target = DialTarget::from_peer(&peer).with_context(|| format!("invalid peer at index {index}"))?;
		if let Some(previous) = desired.insert(target.key.clone(), target.clone())
			&& previous != target
		{
			anyhow::bail!("peer identity {} has conflicting configurations", target.key);
		}
	}
	Ok(desired)
}

/// A mechanism that wants a dial kept alive. A single peer can be wanted by more
/// than one at once (e.g. found on the LAN *and* listed by `--cluster-api-url`), so
/// [`DialEntry`] tracks a set of these and only tears the dial down when the last
/// one releases it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DialSource {
	/// Seeded from `--cluster-connect`. Never released, so the dial retries forever
	/// (operator intent says "always dial").
	Static,
	/// Supplied by `--cluster-api-url`. Released when a fetched peer list no
	/// longer contains the peer.
	Api,
	/// The newest live registration from Cluster::connect.
	Handle,
	/// Discovered on the LAN via mDNS (`--cluster-lan`). Released as soon as the
	/// advertisement goes away.
	Mdns,
}

/// The set of [`DialSource`]s currently keeping a dial alive.
#[derive(Clone, Default)]
struct DialSources {
	seeded: Option<DialTarget>,
	api: Option<DialTarget>,
	handle: Option<DialTarget>,
	mdns: Option<DialTarget>,
}

impl DialSources {
	fn get(&self, source: DialSource) -> Option<&DialTarget> {
		match source {
			DialSource::Static => self.seeded.as_ref(),
			DialSource::Api => self.api.as_ref(),
			DialSource::Handle => self.handle.as_ref(),
			DialSource::Mdns => self.mdns.as_ref(),
		}
	}

	fn set(&mut self, source: DialSource, target: DialTarget) {
		match source {
			DialSource::Static => self.seeded = Some(target),
			DialSource::Api => self.api = Some(target),
			DialSource::Handle => self.handle = Some(target),
			DialSource::Mdns => self.mdns = Some(target),
		}
	}

	fn clear(&mut self, source: DialSource) {
		match source {
			DialSource::Static => self.seeded = None,
			DialSource::Api => self.api = None,
			DialSource::Handle => self.handle = None,
			DialSource::Mdns => self.mdns = None,
		}
	}

	/// The source to fall back to when the active one is released, most durable
	/// first: operator intent, then the API list, live handles, then LAN discovery, whose
	/// targets come and go on their own.
	fn fallback(&self) -> Option<(DialSource, &DialTarget)> {
		self.seeded
			.as_ref()
			.map(|target| (DialSource::Static, target))
			.or_else(|| self.api.as_ref().map(|target| (DialSource::Api, target)))
			.or_else(|| self.handle.as_ref().map(|target| (DialSource::Handle, target)))
			.or_else(|| self.mdns.as_ref().map(|target| (DialSource::Mdns, target)))
	}
}

/// How to dial a peer, which its dial task follows live while the peer keeps its
/// [rights](DialTarget::same_rights).
type PeerTarget = tokio::sync::watch::Receiver<DialTarget>;

/// The shared cluster token, which every dial that presents it follows live.
type ClusterTokens = tokio::sync::watch::Receiver<Option<String>>;

/// One entry in [`DialMap`].
struct DialEntry {
	/// The live dial, or a finished one's stale key, which names nothing.
	task: kio::TaskKey,
	sources: DialSources,
	active: DialSource,
	/// The active target, which the live dial follows. Closed once that dial finished.
	target: tokio::sync::watch::Sender<DialTarget>,
}

impl DialEntry {
	/// Make `to` the live dial's target in place of `from`. The running dial follows it, unless
	/// the peer's rights changed, which replaces the dial.
	fn switch<T>(
		&mut self,
		tasks: &mut kio::Tasks<T>,
		from: &DialTarget,
		to: DialTarget,
		dial: &mut impl FnMut(PeerTarget) -> T,
	) {
		if *from == to {
			return;
		}
		// A dial that gave up is worth another try only if more than its token changed.
		let follows = from.same_dial(&to) || (from.same_rights(&to) && !self.target.is_closed());
		self.target.send_replace(to);
		if !follows {
			tasks.remove(self.task);
			self.task = tasks.insert(dial(self.target.subscribe()));
		}
	}
}

/// The in-flight cluster dials, keyed by canonical peer identity, and the tasks
/// running them. A replaced or released dial's task is removed, which cancels it,
/// and dropping the map cancels them all.
///
/// Generic over the dial task so tests can stand in a placeholder.
struct DialMap<T> {
	/// This relay's own [`Config::node`], which no source may dial.
	own: Option<PeerKey>,
	entries: HashMap<PeerKey, DialEntry>,
	tasks: kio::Tasks<T>,
}

impl<T> DialMap<T> {
	/// An empty dial set that refuses to dial `own`.
	fn new(own: Option<PeerKey>) -> Self {
		Self {
			own,
			entries: HashMap::new(),
			tasks: kio::Tasks::new(),
		}
	}

	/// True if `peer` is already being dialed.
	fn contains(&self, peer: &PeerKey) -> bool {
		self.entries.contains_key(peer)
	}

	/// Add or update one source's target, changing the live dial only when that
	/// source already owns it: the running dial follows the change, unless it is to the
	/// peer's rights, which replaces the dial. Other sources retain their latest target as
	/// a fallback without changing the first source's active configuration. `dial` builds
	/// the task for a target that needs one, which it follows. This relay's own node is
	/// skipped, so a peer list shared by every node can name it.
	fn upsert(&mut self, target: DialTarget, source: DialSource, dial: &mut impl FnMut(PeerTarget) -> T) {
		if self.own.as_ref() == Some(&target.key) {
			tracing::debug!(peer = %target.key, ?source, "skipping this relay's own node");
			return;
		}
		if let Some(entry) = self.entries.get_mut(&target.key) {
			let previous = entry.sources.get(source).cloned();
			entry.sources.set(source, target.clone());
			if entry.active == source
				&& let Some(previous) = previous
			{
				entry.switch(&mut self.tasks, &previous, target, dial);
			}
			return;
		}

		let key = target.key.clone();
		let mut sources = DialSources::default();
		sources.set(source, target.clone());
		let target = tokio::sync::watch::Sender::new(target);
		let task = self.tasks.insert(dial(target.subscribe()));
		self.entries.insert(
			key,
			DialEntry {
				task,
				sources,
				active: source,
				target,
			},
		);
	}

	/// Release one source. If it owned the live dial, switch to a remaining
	/// source's latest target or abandon the peer when no source remains.
	fn release(&mut self, peer: &PeerKey, source: DialSource, dial: &mut impl FnMut(PeerTarget) -> T) {
		let Some(entry) = self.entries.get_mut(peer) else {
			return;
		};
		let Some(active_target) = entry.sources.get(source).cloned() else {
			return;
		};
		entry.sources.clear(source);
		if entry.active != source {
			return;
		}

		if let Some((next_source, next_target)) = entry.sources.fallback() {
			let next_target = next_target.clone();
			entry.active = next_source;
			entry.switch(&mut self.tasks, &active_target, next_target, dial);
			return;
		}

		if let Some(entry) = self.entries.remove(peer) {
			self.tasks.remove(entry.task);
		}
	}

	/// Reconcile one source against `desired`, including changes to a peer's
	/// URL, link cost, or token while its canonical identity stays fixed.
	fn reconcile(
		&mut self,
		source: DialSource,
		desired: &HashMap<PeerKey, DialTarget>,
		dial: &mut impl FnMut(PeerTarget) -> T,
	) {
		for target in desired.values() {
			self.upsert(target.clone(), source, dial);
		}

		let removed: Vec<PeerKey> = self
			.entries
			.iter()
			.filter(|(peer, entry)| entry.sources.get(source).is_some() && !desired.contains_key(*peer))
			.map(|(peer, _)| peer.clone())
			.collect();
		for peer in removed {
			self.release(&peer, source, dial);
		}
	}
}

/// A change to the dial set from a peer source running beside the dials, which
/// [`Mesh`] applies on its own poll: the sources cannot reach the [`DialMap`]
/// whose task set is polling them.
enum DialCommand {
	/// The latest valid `--cluster-api-url` peer list.
	Api(HashMap<PeerKey, DialTarget>),
	Handles(HashMap<PeerKey, DialTarget>),
	/// A LAN peer this node should dial appeared or changed. Boxed: a target dwarfs the
	/// other variants.
	Found(Box<DialTarget>),
	/// A LAN peer's last advertisement went away, by canonical key.
	Lost(PeerKey),
}

/// Where the peer sources queue their [`DialCommand`]s.
type DialCommands = Arc<kio::Queue<DialCommand>>;

// Preserve insertion order per key. Identity is by allocation even for identical peers.
type Registrations = HashMap<PeerKey, Vec<Arc<DialTarget>>>;

/// Keeps one [programmatic peer](Cluster::connect) registered until dropped.
#[must_use = "dropping the handle releases this peer registration"]
pub struct Dial {
	peers: kio::Weak<Registrations>,
	target: Arc<DialTarget>,
}

impl std::fmt::Debug for Dial {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Dial").field(&self.target.key).finish()
	}
}

impl Drop for Dial {
	fn drop(&mut self) {
		if let Some(peers) = self.peers.upgrade()
			&& let Ok(mut peers) = peers.write()
			&& let Some(live) = peers.get_mut(&self.target.key)
		{
			live.retain(|target| !Arc::ptr_eq(target, &self.target));
			if live.is_empty() {
				peers.remove(&self.target.key);
			}
		}
	}
}

/// Every dial task and QUIC client the cluster dials peers with, so
/// [`Cluster::close`] can end each link and send the peer its close before the
/// runtime stops: a dropped QUIC link only queues the close, and the peer then
/// keeps the link and its routes until its idle timeout.
#[derive(Clone)]
struct Dialers {
	state: Arc<Mutex<DialersPhase>>,
	peers: kio::Producer<Registrations>,
	/// Set on close. Each dial task holds a receiver, so [`watch::Sender::closed`]
	/// waits for every one of them to end.
	///
	/// [`watch::Sender::closed`]: tokio::sync::watch::Sender::closed
	stop: Arc<tokio::sync::watch::Sender<bool>>,
}

enum DialersPhase {
	/// Boxed: kio's sim build adds a `Vec` to `Tasks`, so inline it would dwarf `Closing`.
	Open(Box<DialersState>),
	/// Closed, which refuses any further dial. The shutdown the first close
	/// started, which every close awaits, so none returns before it is done.
	Closing(futures::future::Shared<futures::future::BoxFuture<'static, ()>>),
}

struct DialersState {
	/// Client shared by non-LAN peers for static/API dials or a fixed port.
	shared_client: Option<moq_tokio::Client>,
	clients: HashMap<u64, moq_tokio::Client>,
	next: u64,
	/// The closes of clients whose [`Held`] guard dropped, polled by
	/// [`Started::run`] and drained by the shutdown.
	closing: kio::Tasks<Child<()>>,
}

impl DialersState {
	fn new() -> Self {
		Self {
			shared_client: None,
			clients: HashMap::new(),
			next: 0,
			closing: kio::Tasks::new(),
		}
	}
}

impl Dialers {
	fn new() -> Self {
		Self {
			peers: kio::Producer::new(HashMap::new()),
			state: Arc::new(Mutex::new(DialersPhase::Open(Box::new(DialersState::new())))),
			stop: Arc::new(tokio::sync::watch::Sender::new(false)),
		}
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, DialersPhase> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Keep `client` until [`Self::close`] or until the guard drops, which queues its
	/// close for [`Self::poll_closing`].
	fn hold(&self, client: &moq_tokio::Client) -> anyhow::Result<Held> {
		let mut phase = self.lock();
		let DialersPhase::Open(state) = &mut *phase else {
			anyhow::bail!("cluster closed");
		};
		let id = state.next;
		state.next += 1;
		state.clients.insert(id, client.clone());
		Ok(Held {
			id,
			dialers: self.clone(),
		})
	}

	/// Run one dial task until it ends or [`Self::close`] stops it.
	async fn supervise(&self, dial: impl std::future::Future<Output = ()>) {
		let mut stop = self.stop.subscribe();
		tokio::select! {
			// First, so a dial spawned just before the close never starts.
			biased;
			_ = stop.wait_for(|stopped| *stopped) => {}
			() = dial => {}
		}
	}

	/// Advance the closes of clients whose guard dropped. Never resolves the dials'
	/// lifetime: an empty set is only drained for now.
	fn poll_closing(&self, waiter: &kio::Waiter) {
		if let DialersPhase::Open(state) = &mut *self.lock() {
			let _ = state.closing.poll_each(waiter, |_, res| {
				if let Err(err) = res {
					tracing::warn!(%err, "cluster client close failed");
				}
			});
		}
	}

	/// Stop every dial task and close every client, including those a dropped
	/// guard is still closing, and refuse further dials.
	fn close(&self) -> impl Future<Output = ()> + use<> {
		let mut phase = self.lock();
		match &mut *phase {
			DialersPhase::Closing(closing) => closing.clone(),
			DialersPhase::Open(state) => {
				let state = std::mem::replace(&mut **state, DialersState::new());
				let closing = Self::shutdown(state, self.stop.clone()).boxed().shared();
				*phase = DialersPhase::Closing(closing.clone());
				if let Ok(mut peers) = self.peers.write() {
					peers.clear();
					peers.close();
				}
				closing
			}
		}
	}

	fn shutdown(state: DialersState, stop: Arc<tokio::sync::watch::Sender<bool>>) -> impl Future<Output = ()> {
		let DialersState {
			clients,
			shared_client,
			mut closing,
			..
		} = state;
		// Issue each QUIC close synchronously, before stopping a dial can drop
		// its connection and send the generic cancellation reason instead.
		let closed =
			futures::future::join_all(clients.into_values().chain(shared_client).map(moq_tokio::Client::close));
		stop.send_replace(true);
		async move {
			closed.await;
			kio::wait(|waiter| closing.poll_each(waiter, |_, _| {})).await;
			// Each stopped task dropped its link, which ends a non-QUIC one.
			stop.closed().await;
		}
	}
}

/// A dial's claim on its client in [`Dialers`].
struct Held {
	dialers: Dialers,
	id: u64,
}

impl Drop for Held {
	fn drop(&mut self) {
		let mut phase = self.dialers.lock();
		// Already taken by `Dialers::close`, which closes the client itself.
		let DialersPhase::Open(state) = &mut *phase else {
			return;
		};
		let Some(client) = state.clients.remove(&self.id) else {
			return;
		};
		// `close` sends now, so the peer hears it before the cancel of the session the
		// dial dropped beside this guard, which other tasks send.
		state.closing.push(Child::new("cluster client close", client.close()));
	}
}

/// Configuration for relay clustering.
///
/// [`Self::connect`] / [`Self::api`] list peers to dial, and
/// [`Self::node`] is this relay's own URL (identity). A relay only dials peers
/// configured here, registered with [Cluster::connect], or found on the LAN; it never dials a URL learned from an
/// announcement.
///
/// A relay drops any route that names it, so announcements never loop whatever the
/// topology: a moq-lite-07 route names each relay it crossed, and older versions
/// carry that hop list on each broadcast.
#[serde_with::serde_as]
#[derive(usage_rs::Args, Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde_with::skip_serializing_none]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Legacy: longest hop path accepted or forwarded on moq-lite-03 to 06, from 1 to 32
	/// (default 32).
	///
	/// Also bounds moq-transport's MoQ Cluster extension. A moq-lite-07 route stops at
	/// 32 nodes whatever this is, so the setting leaves with moq-lite-06. Until then, a
	/// moq-lite-07 route that crossed in from moq-lite-06 is dropped when the chain it
	/// carries, plus its publisher, is longer than this.
	#[usage(
		name = "cluster-max-hops",
		long = "cluster-max-hops",
		env = "MOQ_CLUSTER_MAX_HOPS",
		setting = "cluster.max_hops"
	)]
	pub max_hops: Option<usize>,

	/// Connect to one or more other cluster nodes. Each entry is a full URL, e.g.
	/// `https://host/?jwt=TOKEN`, or an object with `url`, `cost`, `token`,
	/// `upstream`, `priority`, `root`, `mounts`, `import`, and `export` (see the
	/// relay cluster docs' Federation section). A bare host or `host:port` is refused; pass the
	/// full URL instead. Accepts a comma-separated list on the CLI or repeat the
	/// flag; in config files use a TOML array of URLs and/or objects.
	///
	/// A `?cost=N` query param (or object `cost`) prices the link (moq-lite-06+):
	/// every announcement crossing it adds `N` to its route cost, so routing
	/// prefers cheap paths over short ones. The minimum and the price of an
	/// unpriced link is 1, which reproduces plain hop counting: use it for a
	/// same-datacenter sibling and something large for a metered backbone. A
	/// cost of 0 is refused. The param is consumed by this relay, not sent to the
	/// peer.
	#[usage(
		name = "cluster-connect",
		long = "cluster-connect",
		env = "MOQ_CLUSTER_CONNECT",
		delimiter = ',',
		setting = "cluster.connect"
	)]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub connect: Vec<Peer>,

	/// Dynamic peer-list source and its independent server trust.
	#[usage(flatten)]
	pub api: api::Config,

	#[usage(long = "cluster-connect-api", env = "MOQ_CLUSTER_CONNECT_API", hide = true)]
	#[serde(skip)]
	pub(crate) legacy_api: Option<String>,
	#[usage(
		long = "cluster-connect-api-tls-root",
		env = "MOQ_CLUSTER_CONNECT_API_TLS_ROOT",
		hide = true
	)]
	#[serde(skip)]
	pub(crate) legacy_api_root: Vec<PathBuf>,
	#[usage(skip)]
	#[serde(rename = "connect_api", skip_serializing)]
	pub(crate) removed_api: Option<serde::de::IgnoredAny>,
	#[usage(skip)]
	#[serde(rename = "connect_api_tls_root", skip_serializing)]
	pub(crate) removed_api_root: Option<serde::de::IgnoredAny>,
	#[usage(long = "cluster-id", env = "MOQ_CLUSTER_ID", hide = true)]
	#[serde(skip)]
	pub(crate) removed_id: Option<String>,
	#[usage(skip)]
	#[serde(rename = "id", skip_serializing)]
	pub(crate) removed_id_toml: Option<serde::de::IgnoredAny>,

	/// This relay's own externally-reachable URL (identity). Sent to
	/// `--cluster-api-url` as a `?node=` query param so the endpoint can return
	/// this node's peers, and advertised over mDNS when LAN discovery is on, which
	/// needs an `https`, `moqt`, `moql`, `wss`, or `tls` URL. On its own it neither
	/// opens nor accepts a connection.
	#[usage(
		name = "cluster-node",
		long = "cluster-node",
		env = "MOQ_CLUSTER_NODE",
		setting = "cluster.node"
	)]
	pub node: Option<String>,

	/// The cluster's own QUIC listener (`[cluster.listen]`), requiring a client
	/// certificate. Disabled unless `cluster.listen.bind` is set.
	#[usage(flatten)]
	#[serde(default)]
	pub listen: listen::Config,

	/// LAN discovery over mDNS (`[cluster.lan]`).
	#[usage(flatten)]
	#[serde(default)]
	pub lan: LanConfig,

	/// JWT presented on outbound cluster dials, read from this file and re-read
	/// whenever it changes, so a rotated token reaches every live peer session
	/// without a restart: in band where the session carries AUTH (moq-lite-07),
	/// otherwise on a replacement session that takes over before the old one
	/// drains. Only a token replaces the token: a file read empty, as a rewrite that
	/// truncates first is mid-write, keeps the current one. Applied to
	/// any non-LAN peer whose URL doesn't already carry a `?jwt=` and
	/// whose object entry sets no `token`. An inline `?jwt=` or object `token`
	/// provides a per-peer credential instead. LAN peers never receive it; they
	/// authenticate with their mDNS credential.
	#[usage(
		name = "cluster-token",
		long = "cluster-token",
		env = "MOQ_CLUSTER_TOKEN",
		setting = "cluster.token"
	)]
	pub token: Option<PathBuf>,

	/// Billing tier label that cluster-peer (relay-to-relay) traffic records
	/// stats under: `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`.
	/// Defaults to the unprefixed tier.
	#[usage(
		name = "cluster-tier",
		long = "cluster-tier",
		env = "MOQ_CLUSTER_TIER",
		setting = "cluster.tier"
	)]
	pub tier: Option<String>,

	/// Keep a standby for each track read from a peer: a metadata subscription on the
	/// next-best route to the same publisher, which moves the track there once its frames
	/// are later than the route it reads by more than the readers' max age (2 s for readers
	/// asking none). It recovers a peer that stops delivering without closing, which
	/// otherwise waits out the idle timeout, or forever while the session stays up.
	/// While such a track is read, another publisher at the path is also watched in turn, and
	/// once the one it reads shows no new frame for that budget while the other advances,
	/// followers here move to the other. Boolean flag, off by default.
	#[usage(
		name = "cluster-standby",
		long = "cluster-standby",
		env = "MOQ_CLUSTER_STANDBY",
		setting = "cluster.standby",
		bool_value
	)]
	pub standby: bool,
}

impl Config {
	/// Validate the advertised address before logging configuration or publishing it.
	pub(crate) fn lan_node(&self) -> anyhow::Result<Option<Url>> {
		let Some(node) = &self.node else { return Ok(None) };
		let url = peer_url(node).context("invalid --cluster-node")?;
		// Discovery compares the advertised spelling to pick which side dials.
		normalize_peer(&mut url.clone()).context("invalid --cluster-node")?;
		Ok(Some(url))
	}

	/// Whether this relay dials a static or API peer other than itself.
	pub(crate) fn dials_statics(&self) -> bool {
		let own = self.node.as_deref().map(PeerKey::canonicalize);
		self.connect
			.iter()
			.any(|peer| own.as_ref() != Some(&PeerKey::canonicalize(&peer.url)))
			|| self.api.url.is_some()
	}

	/// Refuse a setting that only a dialed peer or API reads, set with none to read it.
	pub(crate) fn check_dials(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.api.root.is_empty() || self.api.url.is_some(),
			"--cluster-api-root requires --cluster-api-url"
		);
		anyhow::ensure!(
			self.token.is_none() || self.dials_statics(),
			"--cluster-token requires a peer to dial: --cluster-connect naming another relay, or --cluster-api-url (LAN peers never receive it)"
		);
		Ok(())
	}

	/// Released spellings this config was parsed from, each paired with what replaced it.
	pub fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.legacy_api.is_some() {
			found.flag(
				"--cluster-connect-api",
				Some("MOQ_CLUSTER_CONNECT_API"),
				"--cluster-api-url",
			);
		}
		if !self.legacy_api_root.is_empty() {
			found.flag(
				"--cluster-connect-api-tls-root",
				Some("MOQ_CLUSTER_CONNECT_API_TLS_ROOT"),
				"--cluster-api-root",
			);
		}
		if self.removed_api.is_some() {
			found.toml("[cluster] connect_api", "[cluster.api] url", None);
		}
		if self.removed_api_root.is_some() {
			found.toml("[cluster] connect_api_tls_root", "[cluster.api] root", None);
		}
		const ID: &str = "the Hop ID is random on every start and nothing pins it";
		if self.removed_id.is_some() {
			found.removed("--cluster-id", Some("MOQ_CLUSTER_ID"), ID);
		}
		if self.removed_id_toml.is_some() {
			found.toml("[cluster] id", "removed", Some(ID));
		}

		if self.connect.iter().any(|peer| is_legacy_peer(peer.url())) {
			found.changed(
				"--cluster-connect",
				Some("MOQ_CLUSTER_CONNECT"),
				"a full URL like https://host/?jwt=TOKEN",
				"a bare host or host:port is no longer accepted",
			);
		}
		found
	}
}

/// LAN discovery configuration (`[cluster.lan]`).
///
/// Advertises this process over mDNS and dials the peers that advertise back,
/// so a rack or a home lab meshes with no seed list and no shared rendezvous.
/// A LAN peer authenticates with its mDNS credential on `/.cluster/<credential>`
/// and is never handed [`Config::token`].
#[derive(usage_rs::Args, Clone, serde::Serialize, serde::Deserialize, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde_with::skip_serializing_none]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct LanConfig {
	/// Enable mDNS discovery. Boolean flag: pass `--cluster-lan` (or `=true` /
	/// `=false`). Advertises the listener fingerprint when the certificate was
	/// generated or supplied in-memory, the `--cluster-node` URL when one
	/// is configured, and needs at least one of them.
	#[usage(
		name = "cluster-lan",
		long = "cluster-lan",
		env = "MOQ_CLUSTER_LAN",
		setting = "cluster.lan.enabled",
		bool_value
	)]
	pub enabled: bool,

	/// A file holding the shared key admitting a peer to the LAN mesh, as 64
	/// hexadecimal characters (`openssl rand -hex 32`).
	///
	/// Optional. Without it, anyone who can reach the listener joins, so leave
	/// it unset only on networks you trust. With it, only peers that prove they
	/// hold the same key are discovered or accepted.
	#[usage(
		name = "cluster-lan-secret",
		long = "cluster-lan-secret",
		env = "MOQ_CLUSTER_LAN_SECRET",
		setting = "cluster.lan.secret"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	pub secret: Option<std::path::PathBuf>,

	/// DNS-SD application this relay advertises under. Peers using a different
	/// name never discover this one. Defaults to `default`, which moq-cli
	/// shares so they find each other with no configuration. An application
	/// built on the library picks its own name.
	#[usage(
		name = "cluster-lan-app",
		long = "cluster-lan-app",
		env = "MOQ_CLUSTER_LAN_APP",
		value_name = "NAME",
		setting = "cluster.lan.app"
	)]
	pub app: Option<moq_tokio::mdns::App>,

	/// Rank of the routes learned from LAN peers, from -128 to 127: higher wins
	/// before cost. Defaults to the neutral 0. A route ranks by the lowest priority
	/// on its path, so lower a backup uplink's `priority` rather than raising this.
	#[usage(
		name = "cluster-lan-priority",
		long = "cluster-lan-priority",
		env = "MOQ_CLUSTER_LAN_PRIORITY",
		value_name = "PRIORITY",
		setting = "cluster.lan.priority"
	)]
	pub priority: Option<i8>,
}

impl std::fmt::Debug for LanConfig {
	/// Redact an inline key: [`crate::Config::load`] traces the whole resolved config.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LanConfig")
			.field("enabled", &self.enabled)
			.field("secret", &self.secret.as_deref().map(moq_tokio::secret::Redacted))
			.field("app", &self.app)
			.field("priority", &self.priority)
			.finish()
	}
}

impl LanConfig {
	/// The rank of the routes learned from LAN peers.
	pub(crate) fn priority(&self) -> origin::Priority {
		origin::Priority::new(self.priority.unwrap_or_default())
	}

	/// What a dialed LAN peer exchanges. Without a shared secret any host may advertise itself, so
	/// none is believed about who dials, and none carries tunnels.
	fn scope(&self) -> PeerScope {
		let mut scope = PeerScope::default();
		if self.secret.is_none() {
			scope.dial = Some(moq_net::Prefixes::new());
			scope.accept = Some(moq_net::Prefixes::new());
		}
		scope
	}

	/// Reject a secret or app configured without the mesh that would read it.
	pub fn validate(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.secret.is_none() || self.enabled,
			"--cluster-lan-secret requires --cluster-lan=true"
		);
		anyhow::ensure!(
			self.app.is_none() || self.enabled,
			"--cluster-lan-app requires --cluster-lan=true"
		);
		anyhow::ensure!(
			self.priority.is_none() || self.enabled,
			"--cluster-lan-priority requires --cluster-lan=true"
		);
		Ok(())
	}
}

/// What a LAN advertisement publishes besides the listen port.
///
/// Pass to [`Cluster::with_advertise`] after the QUIC listener is bound. The
/// fingerprint is the generated or in-memory certificate's, when there is one;
/// a loaded certificate is dialed by name via [`Config::node`] instead.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LanAdvertise {
	/// The bound QUIC listen port, advertised as the DNS-SD SRV port.
	pub port: u16,
	/// Hex SHA-256 fingerprint of a generated or in-memory certificate, to pin when dialing.
	pub fingerprint: Option<String>,
}

impl LanAdvertise {
	/// Advertise this listen port, with no fingerprint.
	pub fn new(port: u16) -> Self {
		Self {
			port,
			fingerprint: None,
		}
	}

	/// Pin this generated or in-memory certificate fingerprint when peers dial.
	pub fn with_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
		self.fingerprint = Some(fingerprint.into());
		self
	}
}

/// The per-advertisement credential [`Connection::authenticate`] checks on
/// `/.cluster/<credential>`. Shared via `Arc` so clones taken before
/// [`Cluster::start`] still see it.
struct LanAuth {
	credential: String,
}

/// Construction settings for a [`Cluster`]: identity, discovery, the origin cache,
/// and stats publishing.
///
/// The origin is built once from these, so cache settings cannot detach a handle
/// taken after construction, and the stats publisher joins the [`Driver`] from the
/// start. Independent services ([`Cluster::with_connect`]) attach afterwards
/// without rebuilding it.
#[derive(Default)]
#[non_exhaustive]
pub struct Options {
	/// Session limits for ordinary client sessions.
	pub client: crate::limits::Client,
	/// Session and QUIC limits for authenticated peers and outbound cluster links.
	pub peer: crate::limits::Peer,
	/// Cluster identity, peers, and discovery.
	pub config: Config,

	/// Tunnels between sessions, off by default.
	#[cfg(feature = "_kixel")]
	pub kixel: crate::kixel::Config,

	/// The same field, private until `kixel-00-wip` graduates.
	#[cfg(not(feature = "_kixel"))]
	pub(crate) kixel: crate::kixel::Config,

	/// What the relay's listeners name it as, on links too. `None` names its core alone.
	pub(crate) implementation: Option<String>,

	/// Shared group pool. `None` resolves [`crate::cache::Config::default`], as the relay
	/// binary runs: a governor targeting 10% of memory free, the standard idle window, a
	/// 1% budget for consumer pins, and 5 s of history kept behind the live edge of
	/// every track a client or in-process publisher sends. [`crate::cache::Cache::unbounded`] opts out of all
	/// of these but the idle window.
	pub cache: Option<crate::cache::Cache>,

	/// Stats publishing on the cluster's origin. Disabled by default.
	pub stats: crate::stats::Config,

	/// Holds the stats broadcasts unannounced until this resolves, or its sender drops, so
	/// a relay serving beside the one it replaces announces the node's broadcast only once
	/// that one is gone. `None` announces from the start. Counters are still drained
	/// meanwhile, and the first announced totals carry them; a bucket that empties leaves
	/// after its [`linger`](crate::stats::Config::linger) as it does once announced.
	pub stats_hold: Option<tokio::sync::oneshot::Receiver<()>>,

	/// The relay's drain, which every peer link this cluster dialed joins: once it
	/// starts, each link stops redialing and sends its peer a GOAWAY, and the drain
	/// holds it open until the peer leaves or the deadline passes. `None` closes
	/// dialed links only on [`Cluster::close`].
	pub shutdown: Option<crate::shutdown::Observer>,

	/// What peer dials go from in place of real sockets, for tests on `kio::clock::sim`;
	/// see [`moq_tokio::client::Sim`]. `None` dials over sockets.
	#[cfg(feature = "test-support")]
	pub sim: Option<moq_tokio::client::Sim>,
}

impl Options {
	/// Construct from cluster config, leaving the origin cache at its defaults.
	pub fn new(config: Config) -> Self {
		Self {
			config,
			..Default::default()
		}
	}

	/// Use this resolved cache when constructing the origin.
	pub fn with_cache(mut self, cache: crate::cache::Cache) -> Self {
		self.cache = Some(cache);
		self
	}

	/// Publish stats on the cluster's origin with this config.
	pub fn with_stats(mut self, stats: crate::stats::Config) -> Self {
		self.stats = stats;
		self
	}
}

/// The work a [`Cluster`] needs to serve: its origin's lifecycle driver, cache
/// governor, and stats publisher. Returned by [`Cluster::new`].
///
/// Nothing runs on its own: poll it, or await [`run`](Self::run), for as long as the
/// cluster serves. Dropping it tears the origin down, failing every later mutation.
#[must_use = "the origin makes no progress unless its driver is polled"]
pub struct Driver {
	work: kio::Tasks<Child<()>>,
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
	cluster: Cluster,
	/// Absent only when no dial template is attached.
	work: Option<Work>,
}

impl Started {
	/// True when no dial template is attached, so [`run`](Self::run) dials nothing.
	pub fn standalone(&self) -> bool {
		self.work.is_none()
	}

	/// Run the cluster's dials and peer sources on this task until they stop, or
	/// until one of them or a task the relay cannot serve without (its
	/// certificate reload) panics. The origin, cache governor, and
	/// stats publisher are the [`Driver`]'s work.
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

/// The shared cluster credential, read from [`Config::token`] at startup and
/// again whenever the file changes, so a rotated or renewed token reaches every
/// live peer session without a restart.
#[derive(Clone, Default)]
struct ClusterToken(Option<PathBuf>);

impl ClusterToken {
	/// The current token, or `None` when unset or the file is empty.
	fn read(&self) -> anyhow::Result<Option<String>> {
		let Some(path) = &self.0 else { return Ok(None) };
		let token = std::fs::read_to_string(path)
			.with_context(|| format!("failed to read cluster token {}", path.display()))?;
		let token = token.trim();
		Ok((!token.is_empty()).then(|| token.to_string()))
	}
}

/// The credential one peer dial presents, following its sources live: the peer's
/// own token, else the shared cluster token. A LAN dial presents neither; it
/// authenticates with its mDNS credential in the request path.
#[derive(Clone)]
struct Credential {
	peer: PeerTarget,
	/// `None` for a LAN dial, which never presents [`Config::token`].
	cluster: Option<ClusterTokens>,
}

impl Credential {
	/// What a dial of `peer` presents: its own token, else `cluster`.
	fn new(peer: PeerTarget, cluster: &ClusterTokens) -> Self {
		let lan = peer.borrow().lan;
		Self {
			peer,
			cluster: (!lan).then(|| cluster.clone()),
		}
	}

	/// How to dial the peer now. A change since the last [`Self::current`] still wakes
	/// [`Self::changed`].
	fn target(&self) -> DialTarget {
		self.peer.borrow().clone()
	}

	/// The tokens to present now, marking every source seen.
	fn current(&mut self) -> Vec<moq_net::auth::Token> {
		let own = self.peer.borrow_and_update().token.clone();
		let shared = self
			.cluster
			.as_mut()
			.and_then(|cluster| cluster.borrow_and_update().clone());
		// Both sources hold only non-empty tokens, which always parse.
		own.or(shared)
			.and_then(|token| token.parse().ok())
			.into_iter()
			.collect()
	}

	/// Resolve once the peer is to be dialed as `dialed` was not, its token aside.
	async fn moved(&mut self, dialed: &DialTarget) {
		if self.peer.wait_for(|next| !next.same_dial(dialed)).await.is_err() {
			std::future::pending::<()>().await;
		}
	}

	/// Resolve once a source changes, though its token may not have. A source whose sender is gone
	/// never changes again.
	async fn changed(&mut self) {
		async fn changed<T>(source: &mut tokio::sync::watch::Receiver<T>) {
			if source.changed().await.is_err() {
				std::future::pending::<()>().await;
			}
		}
		match &mut self.cluster {
			Some(cluster) => tokio::select! {
				() = changed(&mut self.peer) => {}
				() = changed(cluster) => {}
			},
			None => changed(&mut self.peer).await,
		}
	}
}

/// The resolved settings behind a [`Started`] that has work to do.
struct Work {
	/// The client reserved for static and API peers until run takes ownership.
	shared_client: Option<Box<moq_tokio::Client>>,
	node: Option<String>,
	token: ClusterToken,
	/// Watches [`Self::token`]'s file, when one is set.
	rotation: Option<moq_tokio::watch::Files>,
	http: Option<crate::http_client::CachedClient>,
	/// The live mDNS advertisement, bound by [`Cluster::start`].
	discovery: Option<moq_tokio::mdns::Discovery>,
}

/// The peer dials and the sources feeding them, all polled on the task running
/// [`Started::run`] rather than spawned.
struct Mesh {
	peers: kio::Watch<Registrations>,
	cluster: Cluster,
	/// The shared cluster token, for non-LAN dials with no token of their own.
	token: ClusterTokens,
	/// Every peer dial, however many sources want it.
	dialed: DialMap<Child<()>>,
	/// The `api.url` reconciler and LAN discovery, which feed `commands`.
	sources: kio::Tasks<Child<anyhow::Result<()>>>,
	commands: DialCommands,
}

impl Mesh {
	/// Drive the dials and their sources.
	///
	/// Resolves `Ok` once nothing is left to run: every dial ended and no source
	/// can add another. Resolves with an error once a source fails or any of it
	/// panics.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<anyhow::Result<()>> {
		let mut failed = None;
		// Sources first, so whatever a finishing source queued is applied below.
		let sources = self.sources.poll_each(waiter, |_, res| {
			if let Err(err) = res.and_then(|res| res) {
				failed.get_or_insert(err);
			}
		});
		while let Poll::Ready(Ok(command)) = self.commands.poll_pop(waiter) {
			self.apply(command);
		}
		let listening = self.cluster.shared.connect.is_some() && self.poll_handles(waiter).is_pending();
		// Each dial attempt contains its own panic, so one here is in the dial loop itself.
		let dials = self.dialed.tasks.poll_each(waiter, |_, res| {
			if let Err(err) = res {
				failed.get_or_insert(err);
			}
		});
		self.cluster.shared.dialers.poll_closing(waiter);

		if let Some(err) = failed {
			return Poll::Ready(Err(err));
		}
		match (sources, dials) {
			(Poll::Ready(()), Poll::Ready(())) if !listening => Poll::Ready(Ok(())),
			_ => Poll::Pending,
		}
	}

	/// Snapshot only on change and release the registry lock before touching dials.
	/// Registrations dropped before startup leave no queued work.
	fn poll_handles(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let mut desired = None;
		let closed = self
			.peers
			.poll(waiter, |peers| {
				if !peers.is_closed() {
					desired = Some(
						peers
							.iter()
							.filter_map(|(key, live)| Some((key.clone(), live.last()?.as_ref().clone())))
							.collect(),
					);
				}
				Poll::<()>::Pending
			})
			.map(drop);
		if let Some(desired) = desired {
			self.apply(DialCommand::Handles(desired));
		}
		closed
	}

	/// Apply one source's change to the dial set.
	fn apply(&mut self, command: DialCommand) {
		// Once the relay drains, the dial set is frozen: replacing or releasing a dial
		// would drop its link mid-drain, and a new one would only return at once.
		if self.cluster.shared.shutdown.deadline().is_some() {
			return;
		}
		let mut dial = dialer(&self.cluster, &self.token);
		match command {
			DialCommand::Api(desired) => {
				// A scope only the origin can refuse, such as overlapping mounts, rejects the
				// whole list like any other invalid entry.
				if let Some(err) = desired.values().find_map(|target| self.cluster.scoped(target).err()) {
					tracing::warn!(%err, "invalid cluster.api.url peer list; keeping current peers");
					return;
				}
				self.dialed.reconcile(DialSource::Api, &desired, &mut dial)
			}
			DialCommand::Handles(desired) => self.dialed.reconcile(DialSource::Handle, &desired, &mut dial),
			DialCommand::Found(target) => self.dialed.upsert(*target, DialSource::Mdns, &mut dial),
			DialCommand::Lost(peer) => self.dialed.release(&peer, DialSource::Mdns, &mut dial),
		}
		// A replaced dial keeps its peer's `/nodes` history; a peer that left the
		// dial set takes it along.
		self.cluster.shared.nodes.retain(|peer| self.dialed.contains(peer));
	}
}

impl Drop for Mesh {
	fn drop(&mut self) {
		self.cluster.shared.nodes.retain(|_| false);
	}
}

/// Dials a peer's sessions as one target says.
#[derive(Clone)]
struct Dialer {
	target: DialTarget,
	addrs: moq_tokio::Addrs,
	client: moq_tokio::Client,
	/// Keeps a client of the target's own until the last session it dialed closes.
	_held: Option<Arc<Held>>,
}

impl Dialer {
	/// Dial a session, listed as `conn` `id`, presenting `tokens`.
	fn connect(self, id: u64, tokens: Vec<moq_net::auth::Token>) -> Leg {
		let client = self.client.clone().with_credentials(tokens.clone());
		let connecting = client.connect(self.addrs.clone());
		let monitor = connecting.monitor();
		let observation = monitor.state();
		Leg {
			id,
			connecting,
			monitor,
			observation,
			granted: tokens,
			dialer: self,
		}
	}
}

/// One session a peer dial runs, with its latest observation.
struct Leg {
	/// The `conn` id `/nodes` lists it under.
	id: u64,
	connecting: moq_tokio::Connecting,
	monitor: moq_tokio::connection::Monitor,
	observation: moq_tokio::connection::Observation,
	/// The tokens it was dialed with, or the newest it was granted since.
	granted: Vec<moq_net::auth::Token>,
	/// What dialed it, which outlives the session.
	dialer: Dialer,
}

/// The peer's answer to tokens presented in band.
type Answer = futures::future::BoxFuture<'static, moq_net::Result<()>>;

impl Leg {
	/// Resolve once the observation changes, with an error once the connection ends.
	async fn changed(&mut self) -> moq_tokio::Result<()> {
		self.observation = self.monitor.state_changed(self.observation.revision).await?;
		Ok(())
	}

	/// Whether a session serves now, as opposed to having connected once.
	fn serving(&self) -> bool {
		use moq_tokio::connection::Phase;
		matches!(
			self.observation.phase,
			Phase::Connected { .. } | Phase::Migrating { .. }
		)
	}

	/// Present `tokens` on the live session and every redial of it, returning the peer's answer.
	/// `None` when only a new session can tell.
	///
	/// One that carries `tunnels` keeps what it was granted until the peer grants these. Tunnels
	/// last only as long as a token that covers them, and a refusal would leave them just the one
	/// the session was dialed with.
	fn present(&self, tokens: &[moq_net::auth::Token], tunnels: bool) -> Option<Answer> {
		let set = self.connecting.tokens();
		if tunnels {
			// A token the peer refused is presented anew only once the set let go of it.
			set.set(self.granted.clone());
			set.set([tokens, &self.granted].concat());
		} else {
			set.set(tokens.to_vec());
		}
		let token = tokens.first()?;
		// Only a session with an in-band grant can confirm a replacement.
		// Requests may succeed under the old grant indefinitely.
		set.handle().grant().peek()?;
		if !tunnels {
			return Some(async move { set.answered().await }.boxed());
		}
		// Of the new token alone: the ones kept may end at any time.
		let mut watch = set.watch(token);
		let answer = async move {
			loop {
				match watch.read().verdict {
					Some(verdict) => return verdict,
					None => watch.changed().await?,
				};
			}
		};
		Some(answer.boxed())
	}

	/// The peer granted `tokens`, so the ones before them may go.
	fn granted(&mut self, tokens: &[moq_net::auth::Token]) {
		self.granted = tokens.to_vec();
		self.connecting.tokens().set(self.granted.clone());
	}

	/// Drain a replaced session with an empty-URI GOAWAY, then clear it from `/nodes`.
	///
	/// It serves on until `successor`, if any, has heard all the peer claims, so nothing carried
	/// here loses its way in between.
	async fn retire(
		mut self,
		successor: Option<moq_tokio::connection::Monitor>,
		dial: &crate::nodes::Dial,
		timeout: Duration,
	) {
		let deadline = kio::clock::now().saturating_add(timeout);
		if let Some(successor) = successor {
			tokio::select! {
				biased;
				// Its successor may end first, which leaves nothing to wait for.
				_ = successor.synced() => {}
				() = async { while self.serving() && self.changed().await.is_ok() {} } => {}
				() = kio::clock::sleep_until(deadline) => {}
			}
		}
		let timeout = deadline.saturating_duration_since(kio::clock::now());
		if let Err(err) = self.connecting.drain(timeout).await {
			tracing::debug!(%err, "replaced session did not leave before its drain deadline");
		}
		dial.observe(self.id, &self.monitor.state());
		dial.retired(self.id);
	}
}

/// Where a peer dial stands in having its session present the newest tokens, dialed as the newest
/// target says.
enum Renewal {
	/// The live session is and does, or nothing has changed.
	Settled,
	/// The tokens are set on the live session, awaiting its first answer.
	Answering(Answer),
	/// A session dialed anew, which replaces the live one once it serves.
	Replacing(Box<Leg>),
	/// The last replacement failed; the next is tried when this sleep ends.
	Waiting(std::pin::Pin<Box<kio::clock::Sleep>>),
}

/// What moved a [`Renewal`] along.
enum Renewed {
	/// The replacement has a new observation, or ended with an error.
	Replacement(moq_tokio::Result<()>),
	/// The live session's answer to the tokens set on it.
	Answered(moq_net::Result<()>),
	/// A failed replacement may be tried again.
	Retry,
}

impl Renewal {
	/// The next event of the current phase; pending while settled.
	async fn next(&mut self) -> Renewed {
		match self {
			Self::Settled => std::future::pending().await,
			Self::Answering(answer) => Renewed::Answered(answer.await),
			Self::Replacing(next) => Renewed::Replacement(next.changed().await),
			Self::Waiting(sleep) => {
				sleep.await;
				Renewed::Retry
			}
		}
	}
}

/// Build the task that dials and redials one peer.
fn dialer<'a>(cluster: &'a Cluster, token: &'a ClusterTokens) -> impl FnMut(PeerTarget) -> Child<()> + 'a {
	move |peer| {
		let credential = Credential::new(peer, token);
		let target = credential.target();
		// Logged by key, never by the target's URL, so an inline query stays out of the logs.
		tracing::info!(peer = %target.key, lan = target.lan, "dialing cluster peer");
		// Registered now, so `/nodes` lists the peer before its first attempt.
		let dial = cluster.shared.nodes.dial(&target.key);
		Child::new("cluster dial", cluster.clone().supervise_remote(credential, dial))
	}
}

/// A relay cluster built around a single [`origin::Producer`].
///
/// Local sessions and remote cluster connections all publish into the same
/// origin. Loop prevention and route preference come from the hop list carried
/// on each announced route (see [`moq_net::origin::Route`]).
///
/// Construct with [`Cluster::new`]: its [`Options`] carry the limits, cache, and
/// stats ([`Options::with_stats`]), and [`Cluster::stats`] is the resulting
/// registry. Then attach a dial template with [`Cluster::with_connect`] and a LAN
/// advertisement with [`Cluster::with_advertise`]; neither rebuilds the origin. A
/// cluster without a dial template can serve local sessions but cannot dial
/// remote peers.
#[derive(Clone)]
pub struct Cluster {
	/// All broadcasts, local and remote. Downstream sessions read from here
	/// (filtered by their auth token) and remote dials both read and write here.
	pub origin: origin::Producer,

	/// Stats registry. One instance per relay; sessions pick a billing tier via
	/// [`stats::Registry::tier`](moq_net::stats::Registry::tier) at acceptance time
	/// (the default tier unless configured otherwise, or any label the auth API
	/// returns) so traffic classes land in separate counter sets. A disabled
	/// (no-op) registry unless [`Options::stats`] enabled collection.
	pub stats: moq_net::stats::Registry,

	pub(crate) shared: Arc<Shared>,
}

impl Cluster {
	/// The shared state to configure, copied first so no clone changes.
	pub(crate) fn shared_mut(&mut self) -> &mut Shared {
		Arc::make_mut(&mut self.shared)
	}
}

type UnlistedHandler = dyn Fn(origin::Request<origin::UnlistedClaim>) + Send + Sync + RefUnwindSafe;

/// The state a [`Cluster`] handle shares among its clones.
///
/// Held once because the handle is cloned for every connection and every task serving it,
/// and these fields are about a kilobyte.
#[derive(Clone)]
pub(crate) struct Shared {
	pub(crate) inspection: origin::Inspection,
	unlisted: Arc<Mutex<Option<Arc<UnlistedHandler>>>>,
	client_limits: moq_net::session::Limits,
	peer_limits: moq_net::session::Limits,
	peer_quic: crate::limits::Quic,
	config: Config,
	/// Dial template every peer dial is built from; see [`Cluster::peer_config`].
	/// The dial state sits behind `Arc`s because it is several KiB inline, and every
	/// clone and every future holding one would copy it, on the stack in debug builds.
	connect: Option<Arc<moq_tokio::connect::Config>>,
	quic: Option<Arc<moq_tokio::quic::Config>>,
	/// What peer dials go from in place of real sockets; see [`Options::sim`].
	#[cfg(feature = "test-support")]
	sim: Option<moq_tokio::client::Sim>,
	/// A successor cannot inherit a fixed dial port from its predecessor.
	pub(crate) handoff: bool,
	/// The listening socket every peer dial leaves from; see [`Cluster::with_dialer`].
	/// `None` binds the dial template's own.
	dialer: Option<moq_tokio::quic::Dialer>,
	/// Every dial client, shared by all clones, for [`Cluster::close`].
	dialers: Dialers,
	/// The drain each dialed link joins; see [`Options::shutdown`].
	shutdown: crate::shutdown::Observer,
	/// Bound listen port and optional generated-certificate fingerprint.
	advertise: Option<LanAdvertise>,
	/// Set by [`Cluster::start`] when LAN discovery is on, so inbound
	/// `/.cluster/<credential>` can be verified on every clone.
	lan_auth: Arc<std::sync::OnceLock<LanAuth>>,
	pub(crate) nodes: crate::nodes::Nodes,

	/// Sessions admission turned away, by reason. Shared by every listener and
	/// runtime so `/metrics` sees every refusal on the node.
	pub(crate) refusals: crate::refusals::Refusals,

	/// Hands out the `conn` id every session logs under, inbound and outbound
	/// alike, so one id space covers the whole process and an id in the `/nodes`
	/// view always points at the same session in the logs.
	connection_ids: Arc<AtomicU64>,

	/// Certificate reload: a panic stops
	/// [`Relay::run`](crate::Relay::run).
	pub(crate) critical: crate::critical::Critical,

	/// Keeps the stats publisher alive while any cluster handle lives and its
	/// driver runs. The publisher stops when the last [`moq_stats::Producer`] clone
	/// drops, and the driver holds only a `Weak` to this one; parking it here means
	/// serving and publishing end together. The driver finishes it sooner on a drain,
	/// once the accepted sessions have left.
	pub(crate) stats_producer: Arc<moq_stats::Producer>,

	/// Where the relay's own stats publisher writes, when enabled.
	stats_paths: Option<StatsPaths>,

	/// The tunnels it carries, when enabled.
	tunnels: Option<crate::kixel::Tunnels>,
}

/// Where a relay's stats live on its origin.
#[derive(Clone, Debug)]
pub(crate) struct StatsPaths {
	/// The top-level prefix. Only cluster peers may publish there; client sessions
	/// cannot, whatever their grant, since the registry leaves that subtree unmetered.
	pub prefix: Path,
	/// Whether each root's view is mounted read-only at `<root>/<prefix>`.
	pub roots: bool,
	pub named: bool,
}

impl StatsPaths {
	pub(crate) fn check_clustered(&self) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.named,
			"Publishing stats on a clustered relay requires --stats-node, so each node publishes its own stats"
		);
		Ok(())
	}
}

/// An accepted session admitted with its lease, scoped origins, stats, and limits,
/// from [`Cluster::scope`]. Run the session with [`serve`](Self::serve).
pub struct Admitted {
	// Only serve may use these origins: it installs the live grant before SETUP OK.
	session: Scoped,
	shutdown: crate::shutdown::Observer,
	own_node: moq_net::NodeId,
}

pub(crate) struct Scoped {
	transport: moq_auth::Transport,
	/// The live authorization that must be held for the session's lifetime.
	pub(crate) lease: auth::Lease,
	/// Where an admitted publisher writes its broadcasts.
	pub(crate) publisher: Option<origin::Producer>,
	/// Where an admitted subscriber reads broadcasts.
	pub(crate) subscriber: Option<origin::Consumer>,
	/// The session's root and tier attribution.
	pub(crate) stats: moq_net::stats::Session,
	/// The session limits: [`Options::peer`]'s for a grant that names a cluster
	/// link, [`Options::client`]'s otherwise.
	pub(crate) limits: moq_net::session::Limits,
	/// What carries its tunnels, where it shares a link with them.
	pub(crate) tunnels: Option<crate::kixel::Tunnels>,
}

impl Admitted {
	/// The session limits: [`Options::peer`]'s for a grant that names a cluster
	/// link, [`Options::client`]'s otherwise.
	pub fn limits(&self) -> moq_net::session::Limits {
		self.session.limits
	}

	/// Answers `handshake` and runs the session until it closes, as the relay runs
	/// the sessions it accepts itself.
	///
	/// Refuses a session declaring this relay's own identity, a dial of itself. Serves
	/// the session within both the admission and SETUP roles, clearing any default
	/// origins on the [`moq_net::Server`]. Each request is checked against the live
	/// grant, so lease updates and in-band AUTH can widen or narrow publish and
	/// subscribe prefixes without reconnecting. Counts the session before the SETUP
	/// reply in the external drain, or the [cluster drain](crate::Config::cluster_shutdown)
	/// for a link grant. Abandons a reply pending at that drain's deadline, then holds
	/// the session with [`supervise`](crate::supervise), which brings re-checks,
	/// revocation, and the drain's GOAWAY. Pass the `registration` from
	/// [`Registry::register`](crate::session::Registry::register) to have a push on the
	/// internal listener re-check it, or `None` for a session not in that table.
	pub async fn serve(
		self,
		handshake: moq_net::server::Handshake,
		registration: Option<crate::session::Registration>,
	) -> anyhow::Result<()> {
		let Self {
			mut session,
			shutdown,
			own_node,
		} = self;
		if let Some(id) = handshake.declared_node().filter(|id| *id == own_node) {
			handshake.close(moq_net::SessionError::Internal.into());
			anyhow::bail!("refused a session declaring this relay's own identity {id}");
		}

		// An embedder may have called scope before it read the SETUP.
		match handshake.role() {
			Some(moq_net::setup::Role::Publisher) => session.subscriber = None,
			Some(moq_net::setup::Role::Subscriber) => session.publisher = None,
			_ => {}
		}
		let request = crate::incoming::Accepted::new(handshake, session.transport);
		crate::connection::answer(request, session, registration, None, &shutdown)
			.await?
			.await
	}
}

impl std::fmt::Debug for Admitted {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Admitted")
			.field("root", &self.session.lease.granted().root)
			.field("limits", &self.session.limits)
			.finish_non_exhaustive()
	}
}

/// A cluster peer link this process dials itself, from [`Cluster::peer_link`].
///
/// Use [`run`](Self::run) to manage reconnects and shutdown automatically.
/// To drive the link manually, hand clones of [`publisher`](Self::publisher) to each session's
/// `with_publisher`, of [`subscriber`](Self::subscriber) to its `with_subscriber`,
/// and of the [`limits`](Self::limits) and [`stats`](Self::stats) likewise, on the
/// [`moq_net::Client`] the embedder dials with.
///
/// It counts in the relay's drain from the moment it is taken, as the relay's own
/// dialed links do, and the drain waits for that count with no deadline: one never
/// drained or dropped keeps [`Relay::run`](crate::Relay::run) from returning. Once
/// the [cluster drain](crate::Config::cluster_shutdown) starts (by default,
/// [`Relay::shutdown`](crate::Relay::shutdown)), stop redialing the link, then
/// pass the live session to [`drain`](Self::drain), or drop the link if no session is
/// up; a session redialed after that runs uncounted and is cut off when the relay
/// exits. When the peer drains, [`Session::draining`](moq_net::Session::draining)
/// signals its GOAWAY: dial a replacement and close the old session, or the peer's
/// drain holds it to its deadline and counts it as forced.
///
/// Keep the link whole and clone its fields: destructuring it, as in
/// `let PeerLink { publisher, .. } = cluster.peer_link(kind)`, drops the drain count
/// with the fields left behind, and the link can no longer be drained, so the drain
/// stops waiting for it and its session is cut off when the relay exits.
///
/// Never count a dialed link with
/// [`Observer::serve`](crate::shutdown::Observer::serve): the drain waits for such a
/// session to leave, and a neighbour never leaves a link, so every drain would run
/// to its deadline.
#[must_use = "the relay's drain waits until this is drained or dropped"]
#[non_exhaustive]
pub struct PeerLink {
	/// Every route this relay offers the peer, hidden ones included.
	publisher: origin::Consumer,
	/// Where the peer's routes enter the cluster, marked as learned on a peer link.
	subscriber: origin::Producer,
	/// The [`Options::peer`] session limits.
	limits: moq_net::session::Limits,
	/// The link's presence in the cluster's stats tier.
	stats: moq_net::stats::Session,
	/// The link's count in the relay's drain.
	serving: crate::shutdown::Serving,
}

#[derive(Clone, Debug, thiserror::Error)]
enum PeerError {
	#[error(transparent)]
	Dial(Arc<anyhow::Error>),
	#[error(transparent)]
	Session(#[from] moq_net::Error),
	#[error(transparent)]
	Policy(#[from] moq_net::reconnect::Failure),
}

/// Reconnection settings for [`PeerLink::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeerLinkConfig {
	/// Retry pacing and the limit on persistent failures, including at startup.
	pub backoff: moq_net::reconnect::Backoff,
	/// How long a draining peer can serve while its replacement connects.
	pub handover: Duration,
	/// How to handle every GOAWAY. Defaults to [`moq_net::reconnect::Restart::Handoff`].
	pub restart: moq_net::reconnect::Restart,
	/// Deadline for each dial and handshake. `None` waits indefinitely.
	pub timeout: Option<Duration>,
}

impl Default for PeerLinkConfig {
	fn default() -> Self {
		let config = moq_net::reconnect::Config::default();
		Self {
			backoff: config.backoff,
			handover: config.goaway.handover,
			restart: moq_net::reconnect::Restart::Handoff,
			timeout: config.timeout,
		}
	}
}

impl PeerLink {
	/// Borrow the routes this relay offers the peer.
	pub fn publisher(&self) -> &origin::Consumer {
		&self.publisher
	}
	/// Borrow the routes imported from the peer.
	pub fn subscriber(&self) -> &origin::Producer {
		&self.subscriber
	}
	/// Return the session limits for this link.
	pub fn limits(&self) -> moq_net::session::Limits {
		self.limits
	}
	/// Borrow the stats session for this link.
	pub fn stats(&self) -> &moq_net::stats::Session {
		&self.stats
	}
	/// Run this link until the [cluster drain](crate::Config::cluster_shutdown) or a terminal reconnect result.
	///
	/// Each dial receives the link's origins, limits, stats and a stable random peer ID.
	/// Override it with [`moq_net::Client::with_peer_node`] when the peer identity is known.
	/// Return a session with its driver already running. Timeout or shutdown may drop the dial.
	/// GOAWAY always refers to the same peer, even when it names a redirect URI.
	///
	/// Dial failures retry from startup so peers can start in either order. Set
	/// `config.backoff.timeout` to surface persistent errors. Returns an error for
	/// invalid configuration or exhaustion of the retry window.
	pub async fn run<F>(self, config: PeerLinkConfig, mut dial: impl FnMut(moq_net::Client) -> F) -> anyhow::Result<()>
	where
		F: Future<Output = anyhow::Result<moq_net::Session>>,
	{
		use moq_net::reconnect::{Action, Verdict};

		let mut shutdown = self.serving.shutdown.clone();
		let mut reconnect = moq_net::reconnect::Config::default();
		reconnect.backoff = config.backoff;
		reconnect.goaway.handover = config.handover;
		reconnect.restart = config.restart;
		reconnect.timeout = config.timeout;
		let mut policy = moq_net::Reconnect::<_, PeerError>::direct(reconnect, vec![()], kio::clock::now())?
			.with_retry_from_startup(true);
		let mut established = false;
		let client = moq_net::Client::new()
			.with_peer_node(moq_net::NodeId::random())
			.with_publisher(self.publisher)
			.with_subscriber(self.subscriber)
			.with_limits(self.limits)
			.with_stats(self.stats);
		let mut dialing: Option<Pin<Box<F>>> = None;
		loop {
			let action = tokio::select! {
				biased;
				() = shutdown.started() => break,
				action = kio::clock::drive(|now, waiter| match policy.poll(now, waiter) {
					Action::Wait(at) => Ok(at),
					action => Err(action),
				}) => action,
				Some(result) = futures::future::OptionFuture::from(dialing.as_mut()) => {
					dialing = None;
					let now = kio::clock::now();
					match result {
						Ok(session) => {
							established = false;
							policy.connected(now, session);
						}
						Err(err) => policy.failed(now, PeerError::Dial(Arc::new(err)), Verdict::Retry),
					}
					continue;
				}
			};
			match action {
				Action::Dial(_) => dialing = Some(Box::pin(dial(client.clone()))),
				Action::Abandon => dialing = None,
				Action::Done(result) => return Ok(result?),
				Action::Established(_) => established = true,
				Action::Retired => {}
				Action::Retrying(_) | Action::Offline(_) | Action::Migrating => {
					if let Action::Retrying(err) | Action::Offline(Some(err)) = action {
						tracing::warn!(%err, "retrying peer link");
					}
					// An immediately failed dial, closed session or GOAWAY can redial
					// without ever parking, starving the task that initiates shutdown.
					tokio::task::yield_now().await;
				}
				Action::Probe(_) => unreachable!("peer links never report a fallback"),
				Action::Wait(_) => unreachable!("handled by the clock"),
			}
		}

		drop(dialing);
		// Shutdown can win the same wake as acceptance. Process that answer
		// before deciding whether the live handshake still needs cancellation.
		while !established && policy.session().is_some() {
			match policy.poll(kio::clock::now(), &kio::Waiter::noop()) {
				Action::Established(_) => established = true,
				Action::Retired | Action::Offline(None) => {}
				_ => break,
			}
		}
		let live = match policy.session() {
			Some(session) if !established => {
				session.abort(moq_net::Error::Closed);
				None
			}
			live => live,
		};
		let live = live.cloned().map(crate::connection::Session::from);
		let old = (policy.predecessor()).map(|(old, until)| (crate::connection::Session::from(old.clone()), until));
		let old = old.as_ref().map(|(old, until)| (old, *until));
		self.serving.drain_dialed(live.as_ref(), old).await;
		Ok(())
	}

	/// Drains `session`, the link's live session, as the relay drains the links it
	/// dials itself.
	///
	/// Sends the peer a GOAWAY, then closes the session once every accepted session
	/// has left the relay and nothing reads through the link, so a neighbour whose
	/// only route is this link keeps the broadcasts of publishers still moving off
	/// this relay. Aborts the session at the drain's deadline. Returns once the
	/// session has closed.
	pub async fn drain(self, session: &moq_net::Session) {
		self.serving.drain_dialed(Some(&session.clone().into()), None).await;
	}
}

/// What every session of a dialed link runs with; see [`Cluster::dialed`].
struct Dialed {
	limits: moq_net::session::Limits,
	stats: moq_net::stats::Session,
	serving: crate::shutdown::Serving,
}

impl std::fmt::Debug for PeerLink {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PeerLink")
			.field("limits", &self.limits)
			.finish_non_exhaustive()
	}
}

impl Cluster {
	/// The request caps for an admitted session: only a `peer` grant gets the peer policy.
	pub(crate) fn limits(&self, lease: &auth::Lease) -> moq_net::session::Limits {
		if lease.granted().link.is_some() {
			self.shared.peer_limits
		} else {
			self.shared.client_limits
		}
	}

	/// The QUIC limits an admitted session runs under once it is answered: a `peer`
	/// grant's wider ones, and the lease's bitrate caps. A receive window left unset opens
	/// to the configured one.
	pub(crate) fn quic_limits(&self, lease: &auth::Lease) -> kuic::Limits {
		let mut limits = match lease.granted().link.is_some() {
			true => self.shared.peer_quic.limits(),
			false => kuic::Limits::default(),
		};
		let caps = lease.caps().limits();
		limits.receive_rate = caps.receive_rate;
		limits.send_rate = caps.send_rate;
		limits
	}

	/// Observe configured outbound peers as the running cluster applies changes.
	/// Read [the current snapshot](Peers::snapshot) or await [changes](Peers::changed).
	/// [Closing](Self::close) the cluster clears the snapshot and ends all observers.
	///
	/// Includes static, API, programmatic and LAN dials. Accepted sessions are excluded.
	pub fn peers(&self) -> Peers {
		self.shared.nodes.observer()
	}

	/// The tunnels this relay carries, to dial and accept some of its own, or `None` unless
	/// [`Options::kixel`] enables them.
	#[cfg(feature = "_kixel")]
	pub fn tunnels(&self) -> Option<&crate::kixel::Tunnels> {
		self.shared.tunnels.as_ref()
	}

	/// Whether a listener takes links.
	pub(crate) fn takes_links(&self) -> bool {
		self.shared.tunnels.is_some()
	}

	/// How a listener whose clients may send `window` bytes takes links, if it does.
	pub(crate) fn links(&self, window: u64) -> Option<moq_tokio::link::Config> {
		let tunnels = self.shared.tunnels.as_ref()?;
		Some(tunnels.listen(window, self.shared.peer_quic.receive_window))
	}

	/// The origin ID used by this relay on the wire.
	pub fn id(&self) -> u64 {
		self.origin.node().get()
	}

	/// Creates a cluster with one origin, using [`Options`] for identity, cache,
	/// and stats publishing.
	///
	/// Use [`with_connect`](Self::with_connect) to enable dialing remote peers
	/// (required when `config.connect` is non-empty). That builder does not
	/// rebuild the origin.
	///
	/// Returns the cluster with its [`Driver`]: the origin's lifecycle work, the
	/// cache governor, and the stats publisher. They run only while the owner polls
	/// it. Poll it for as long as the cluster serves, whether or not
	/// [`start`](Self::start) (the mesh half) is ever called;
	/// [`Relay::run`](crate::Relay::run) does. Dropping it tears the origin down
	/// and stops publishing stats, which a drain of [`Options::shutdown`] also does once
	/// every accepted session has left. A stats publisher panic ends the driver like
	/// its other work. Needs no Tokio runtime.
	///
	/// The origin takes a fresh random Hop ID on every call.
	///
	/// Errors if the `peer.quic` receive window does not fit a QUIC varint,
	/// `config.tier` is not a valid stats tier, a LAN option is set without
	/// `--cluster-lan`, the stats config is invalid, or, with no
	/// [`Options::cache`], system memory cannot be read or watched for the default
	/// cache governor.
	pub fn new(options: Options) -> anyhow::Result<(Self, Driver)> {
		let Options {
			config,
			kixel,
			implementation,
			cache,
			client,
			peer,
			stats,
			stats_hold,
			shutdown,
			#[cfg(feature = "test-support")]
			sim,
		} = options;
		let deprecated = config.deprecated();
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		// Reject a repeated static identity with conflicting policy up front,
		// matching the `--cluster-api-url` validation, instead of silently
		// keeping the first entry when dials spawn.
		let statics = parse_peer_list(config.connect.clone()).context("invalid --cluster-connect peer list")?;
		if let Some(tier) = &config.tier {
			moq_auth::tier::validate(tier).context("invalid --cluster-tier")?;
		}
		crate::configured_tier(config.tier.clone()).context("invalid --cluster-tier")?;
		peer.quic.validate()?;
		config.lan.validate()?;
		config.check_dials()?;
		let stats_paths = stats.check(&config)?;
		let mut work = kio::Tasks::new();
		let mut origin_config = origin::Config::default();
		if let Some(max) = config.max_hops {
			origin_config.max_hops = NonZeroUsize::new(max)
				.filter(|max| max.get() <= 32)
				.context("--cluster-max-hops must be from 1 to 32")?;
		}
		let cache = match cache {
			Some(cache) => cache,
			None => crate::cache::Config::default().init()?,
		};
		origin_config.pool = cache.pool;
		if let Some(governor) = cache.governor {
			work.push(Child::new("cache governor", governor));
		}
		// A relay carries every peer's traffic to every other (moq-lite-07).
		origin_config.proxy = true;
		origin_config.standby = config.standby;
		let (origin, driver) = origin::Producer::new(origin_config);
		let inspection = driver.inspection();
		work.push(Child::new("origin driver", async move {
			moq_net::clock::run(driver).await;
		}));
		// Publish through the same origin cluster peers read from.
		let (stats_producer, publisher) = stats.build(origin.clone())?;
		let stats_producer = Arc::new(stats_producer);
		let shutdown = shutdown.unwrap_or_else(crate::shutdown::Observer::disabled);
		if let Some(mut publisher) = publisher {
			let producer = Arc::downgrade(&stats_producer);
			let accepted_left = shutdown.clone().accepted_left();
			let held = stats_hold.map(|release| (publisher.hold(), release));
			work.push(Child::new("stats publisher", async move {
				let mut publishing = std::pin::pin!(async move {
					// Runs from the start even while held: the publisher is what prunes the registry.
					let mut running = std::pin::pin!(publisher.run());
					if let Some((hold, release)) = held {
						tokio::select! {
							biased;
							() = &mut running => return,
							// A dropped sender releases it as well as a send.
							_ = release => drop(hold),
						}
					}
					running.await;
				});
				tokio::select! {
					biased;
					() = &mut publishing => return,
					() = accepted_left => {}
				}
				// A neighbour's collector reads these stats over a dialed link, which the
				// drain holds while anything reads through it.
				if let Some(producer) = producer.upgrade() {
					producer.finish();
				}
				publishing.await;
			}));
		}
		let tunnels = match crate::kixel::Tunnels::new(
			&kixel,
			origin.node(),
			shutdown.clients().drain_timeout,
			implementation.as_deref(),
		)? {
			Some((tunnels, routing)) => {
				work.push(Child::new("tunnel routing", routing));
				Some(tunnels)
			}
			None => None,
		};
		let stats = stats_producer.registry().clone();
		let nodes = crate::nodes::Nodes::default();
		tracing::info!(hop_id = %origin.node(), "cluster initialized");
		let refusals = crate::refusals::Refusals::new(&stats);
		let cluster = Cluster {
			origin,
			stats,
			shared: Arc::new(Shared {
				inspection,
				unlisted: Default::default(),
				client_limits: client.resolve()?,
				peer_limits: peer.resolve()?,
				peer_quic: peer.quic,
				config,
				connect: None,
				quic: None,
				#[cfg(feature = "test-support")]
				sim,
				handoff: false,
				dialer: None,
				dialers: Dialers::new(),
				shutdown,
				advertise: None,
				lan_auth: Arc::new(std::sync::OnceLock::new()),
				nodes,
				refusals,
				connection_ids: Arc::default(),
				critical: Default::default(),
				stats_paths,
				stats_producer,
				tunnels,
			}),
		};
		for target in statics.values() {
			cluster
				.configured(target)
				.with_context(|| format!("invalid --cluster-connect peer {}", target.key))?;
		}
		Ok((cluster, Driver { work }))
	}

	/// Admit a gateway session and scope both origin directions from its grant.
	///
	/// Waits on the decider for as long as the caller does; the caller owns the
	/// deadline, as for [`auth::Auth::admit`].
	#[cfg(test)]
	pub(crate) async fn admit(&self, auth: &auth::Auth, request: moq_auth::Request) -> Result<Scoped, auth::Error> {
		let result = async {
			if !matches!(request.event, moq_auth::Event::Connect) {
				return Err(auth::Error::Request("admission requires a connect event".into()));
			}
			let lease = auth.admit(request.clone()).await?;
			self.scope_fixed(lease, &request)
		}
		.await;
		result.inspect_err(|err| self.shared.refusals.record_auth(err, &request))
	}

	/// Network sessions enforce changing grants in AUTH, within a fixed root and SETUP role.
	pub(crate) async fn admit_session(
		&self,
		auth: &auth::Auth,
		request: moq_auth::Request,
		pacer: Option<auth::Pacer>,
	) -> Result<Scoped, auth::Error> {
		let result = async {
			let lease = auth.admit_paced(request.clone(), pacer).await?;
			self.scope_session(lease, &request)
		}
		.await;
		result.inspect_err(|err| self.shared.refusals.record_auth(err, &request))
	}

	/// Handle unlisted claims on subsequently admitted client sessions across
	/// all listeners. Peers never consult this handler. See [`origin::Consumer::with_unlisted`].
	pub fn on_unlisted(
		&self,
		handler: impl Fn(origin::Request<origin::UnlistedClaim>) + Send + Sync + RefUnwindSafe + 'static,
	) {
		let previous = self
			.shared
			.unlisted
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.replace(Arc::new(handler));
		drop(previous);
	}

	fn scope_session(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Scoped, auth::Error> {
		let mut admitted = self.scope_fixed(lease, request)?;
		let mut bound = admitted.lease.granted().clone();
		bound.publish.path = moq_net::Prefixes::all();
		bound.subscribe.path = moq_net::Prefixes::all();
		if request.role != Some(moq_auth::Role::Subscriber) {
			admitted.publisher = self
				.publisher(&bound)
				.map(|origin| origin.with_stats(admitted.stats.clone()));
		}
		if request.role != Some(moq_auth::Role::Publisher) {
			admitted.subscriber = self.subscriber(&bound).map(|origin| {
				let consumer = origin
					.consume()
					.with_hidden(bound.link.is_some())
					.with_stats(admitted.stats.clone());
				if bound.link.is_none()
					&& let Some(handler) = self
						.shared
						.unlisted
						.lock()
						.unwrap_or_else(PoisonError::into_inner)
						.as_ref()
				{
					let handler = handler.clone();
					return consumer.with_unlisted(move |request| handler(request));
				}
				consumer
			});
		}
		Ok(admitted)
	}

	/// Returns the origin handles, stats, and limits for a session accepted under
	/// `lease`, scoped to its grant and to the SETUP role in `request`.
	///
	/// For a session the embedder accepts itself, such as one on a transport the
	/// relay has no listener for: take the lease from [`auth::Auth::admit`], or from
	/// [`auth::Lease::new`] for a grant the embedder decided, such as a `peer` grant
	/// for a cluster peer it authenticated, then run the session with
	/// [`Admitted::serve`].
	///
	/// Admission fixes the root, mounts, hidden exclusions, link and requested role.
	/// [`Admitted::serve`] enforces the current grant within those bounds, including
	/// prefixes added by a lease re-check or, with [`auth::Auth::admit`], in-band AUTH.
	///
	/// Fails with [`auth::Error::Forbidden`] when the grant does not allow the role
	/// `request` asks for or, without one, either direction or a tunnel.
	pub fn scope(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Admitted, auth::Error> {
		let shutdown = match lease.granted().link {
			Some(_) => &self.shared.shutdown,
			None => self.shared.shutdown.clients(),
		};
		Ok(Admitted {
			session: self.scope_session(lease, request)?,
			shutdown: shutdown.clone(),
			own_node: self.origin.node(),
		})
	}

	/// Returns where a session accepted under `lease` reads and where it publishes, on an
	/// endpoint that serves only `serves`, relative to the session's root. `None` is a
	/// direction the grant and the endpoint do not both allow.
	///
	/// For an endpoint that answers the SETUP itself and serves less than the relay does, such
	/// as `moq --listen`, which may only publish or only subscribe. Hand the first to the
	/// request's `with_publisher` and the second to its `with_subscriber`, and hold the
	/// session with [`supervise`](crate::supervise). Call it before answering the SETUP, with
	/// the request's auth `handle`, so the peer hears what it can use rather than what its
	/// credential allows elsewhere. `lease` stays within `serves` through every re-check.
	///
	/// Use [`scope`](Self::scope) to serve everything the grant allows. It also answers
	/// in-band AUTH, which `serves` does not restrict.
	pub fn scope_within(
		&self,
		lease: &mut auth::Lease,
		handle: &moq_net::auth::Handle,
		serves: moq_net::auth::Grant,
	) -> (Option<origin::Consumer>, Option<origin::Producer>) {
		lease.restrict(serves.clone());
		let token = lease.granted();
		let subscriber = self
			.subscriber(token)
			.map(|origin| origin.consume().with_hidden(token.link.is_some()));
		let publisher = self.publisher(token);
		// An attached origin bounds what the peer is told it may publish, but a session with
		// none reads as allowed anywhere, on a re-check that adds publishing too. Only that needs
		// the limit: under one, a moq-transport announce repeating the connection's token is
		// refused, since nothing here verifies it.
		if publisher.is_none() {
			lease.restrict(serves.with_publish(moq_net::Prefixes::default()));
			handle.authorize(&lease.granted().wire());
		}
		(subscriber, publisher)
	}

	/// Callers without per-request authorization stay within the initial grant.
	fn scope_fixed(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Scoped, auth::Error> {
		let token = lease.granted();
		let publisher = self.publisher(token);
		let subscriber = self.subscriber(token);
		let allowed = match request.role {
			Some(moq_auth::Role::Publisher) => publisher.is_some(),
			Some(moq_auth::Role::Subscriber) => subscriber.is_some(),
			// A direction this relay does not know admits nothing.
			Some(_) => false,
			// Tunnel rights alone admit too, unless the origin refused the grant's mounts.
			None => publisher.is_some() || subscriber.is_some() || (token.tunnels() && self.mounted(token).is_some()),
		};
		if !allowed {
			let wanted = match request.role {
				Some(moq_auth::Role::Publisher) => "publisher",
				Some(moq_auth::Role::Subscriber) => "subscriber",
				Some(_) => "an unknown kind of",
				None => "any",
			};
			return Err(auth::Error::Forbidden(format!(
				"grant does not allow {wanted} access to {}",
				token.root
			)));
		}

		let stats = self.stats.tier(token.tier.clone()).session(
			moq_net::stats::SessionInfo::new(&token.label)
				.with_root(token.root.clone())
				.with_endpoint(crate::refusals::endpoint(request)),
		);
		tracing::info!(transport = %request.transport, ?request.role, tier = %token.tier, root = ?token.root,
			publish = ?publisher.as_ref().map(origin::Producer::allowed),
			subscribe = ?subscriber.as_ref().map(origin::Producer::allowed),
			dial = ?token.dial, accept = ?token.accept,
			"session accepted");
		let publisher = match request.role {
			Some(moq_auth::Role::Subscriber) => None,
			_ => publisher.map(|origin| origin.with_stats(stats.clone())),
		};
		// A cluster peer (a `peer` grant, which the LAN credential also gets) discovers
		// hidden routes whether or not it asks. A peer that predates the hidden opt-in
		// (below moq-lite-07, or moq-transport without MoQ Hidden) would otherwise
		// lose every dot path during a rolling upgrade. A client certificate alone is a
		// fact for the auth server, never this exemption.
		// TODO: drop the exemption once deployed peers all opt in.
		let subscriber = match request.role {
			Some(moq_auth::Role::Publisher) => None,
			_ => subscriber.map(|origin| {
				origin
					.consume()
					.with_hidden(token.link.is_some())
					.with_stats(stats.clone())
			}),
		};
		Ok(Scoped {
			transport: request.transport,
			limits: self.limits(&lease),
			lease: lease.with_stats(stats.clone()),
			publisher,
			subscriber,
			stats,
			tunnels: self.shared.tunnels.clone(),
		})
	}

	/// Attach the dial template every peer dial is built from, with the
	/// [`Options::peer`] QUIC limits. Static and API peers share a client. Every
	/// redial reuses the [`dialer`](Self::with_dialer)'s socket or a fixed bind
	/// port. An ephemeral bind can change after failed attempts. Without a dialer,
	/// each LAN dial takes its own ephemeral port.
	///
	/// A peer is handed only `cluster.token` or its own `token`.
	///
	/// Required when any peer is configured; [`start`](Self::start) returns an
	/// error otherwise.
	pub fn with_connect(mut self, connect: moq_tokio::connect::Config, quic: moq_tokio::quic::Config) -> Self {
		self.shared_mut().connect = Some(Arc::new(connect));
		self.shared_mut().quic = Some(Arc::new(quic));
		self
	}

	/// Dial a peer while its handle lives, before or after starting the cluster.
	///
	/// Requires [a dial template](Self::with_connect), attached by [Relay::load](crate::Relay::load).
	/// Validates the URL and policy now. Connections run asynchronously and skip this node.
	/// The newest live handle for a canonical URL supplies its policy. Dropping it restores
	/// the previous one. The first source to dial keeps control until it leaves, then
	/// static configuration, API, handles and LAN take precedence in that order.
	/// A peer without a token inherits `cluster.token`, which still requires static
	/// or API peers. With handles alone, set [the peer token](Peer::with_token).
	/// A fixed dial port stays bound until [close](Self::close) and cannot be used
	/// with relay handoff. Ephemeral registrations open no sockets here.
	/// When publishing stats, set a distinct `stats.node` before registering peers.
	pub fn connect(&self, peer: Peer) -> anyhow::Result<Dial> {
		let target = Arc::new(DialTarget::from_peer(&peer)?);
		self.configured(&target)?;
		anyhow::ensure!(self.shared.shutdown.deadline().is_none(), "cluster draining");
		let config = self.peer_config(false, None)?;
		let own = self.shared.config.node.as_deref().map(PeerKey::canonicalize).as_ref() == Some(&target.key);
		if !own {
			if let Some(stats) = &self.shared.stats_paths {
				stats.check_clustered()?;
			}
			config.dialable(&target.url)?;
		}
		// Serialize registration with close, always taking state before peers.
		let mut phase = self.shared.dialers.lock();
		let DialersPhase::Open(state) = &mut *phase else {
			anyhow::bail!("cluster closed")
		};
		if own {
			return Ok(Dial {
				peers: kio::Weak::new(),
				target,
			});
		}
		// Static/API peers reserve their socket at startup. An idle embedder may
		// already use the configured port for a different client.
		if config.connect.resolve().bind.port() != 0 && !self.shared.config.dials_statics() {
			anyhow::ensure!(
				!self.shared.handoff,
				"handoff.socket cannot hand on the cluster's dial socket: give --connect-bind port 0"
			);
			if state.shared_client.is_none() {
				state.shared_client = Some(config.init()?);
			}
		}
		let peers = &self.shared.dialers.peers;
		peers
			.write()
			.map_err(|_| anyhow::anyhow!("cluster closed"))?
			.entry(target.key.clone())
			.or_default()
			.push(target.clone());
		Ok(Dial {
			peers: peers.downgrade(),
			target,
		})
	}

	/// Dial every peer from this listening socket, so a peer sees each dial come from
	/// the address it would dial to reach this node, the one a NAT admits replies to.
	///
	/// Leave the dial template’s `bind` unset. Both [`start`](Self::start) with configured
	/// peers and [`connect`](Self::connect) reject a conflicting bind.
	pub fn with_dialer(mut self, dialer: moq_tokio::quic::Dialer) -> Self {
		self.shared_mut().dialer = Some(dialer);
		self
	}

	/// Advertise this bound listener on the LAN.
	///
	/// Required when `--cluster-lan` is on; [`start`](Self::start) returns an
	/// error otherwise. The fingerprint is set when the certificate was
	/// generated or supplied in-memory, so peers can pin it.
	pub fn with_advertise(mut self, advertise: LanAdvertise) -> Self {
		self.shared_mut().advertise = Some(advertise);
		self
	}

	/// Reserve the next `conn` id, the handle a session is logged under.
	///
	/// One counter serves inbound accepts and outbound cluster dials, so an id in
	/// the internal `/nodes` view names exactly one session in the logs. Pass it to
	/// [`Connection::with_id`](crate::Connection::with_id) for every request you
	/// accept, rather than counting separately.
	pub fn next_connection_id(&self) -> u64 {
		self.shared.connection_ids.fetch_add(1, Ordering::Relaxed)
	}

	/// Billing tier cluster-peer traffic records under (`--cluster-tier`).
	/// An absent or empty label selects the default unprefixed tier.
	fn cluster_tier(&self) -> Tier {
		crate::configured_tier(self.shared.config.tier.clone()).expect("validated by Cluster::new")
	}

	/// Returns an [`origin::Producer`] scoped to this session's subscribe permissions.
	///
	/// Passed by reference to [`moq_net::Server::with_publisher`] (or the
	/// equivalent per-request setter), which derives the read handle. On an
	/// upstream grant that handle never sees a route learned from another upstream.
	pub fn subscriber(&self, token: &auth::Granted) -> Option<origin::Producer> {
		self.mounted(token)?.scope(&token.root, &token.subscribe.path).ok()
	}

	/// Returns an [`origin::Producer`] scoped to this session's publish permissions,
	/// linked as [`origin::Link::Peer`] when the grant names a cluster peer and
	/// [`origin::Link::Upstream`] when that peer is upstream.
	/// Nothing is published beneath the grant's mounts, nor a hidden path beneath its
	/// hidden exclusions.
	pub fn publisher(&self, token: &auth::Granted) -> Option<origin::Producer> {
		let mut origin = self.mounted(token)?;
		if let Some(stats) = self.shared.stats_paths.as_ref().filter(|_| token.link.is_none()) {
			origin = origin.exclude(&stats.prefix).ok()?;
		}
		for prefix in &token.exclude_hidden {
			origin = origin.exclude_hidden(token.root.join(prefix).ok()?).ok()?;
		}
		origin.scope(&token.root, &token.publish.path).ok()
	}

	/// Returns the origin handles, limits, stats, and drain count of a cluster peer
	/// link this process dials itself, as the relay's own dials run with.
	///
	/// For a link over a session the embedder dials on a transport the relay has no
	/// dialer for. The embedder decides that the remote end is a cluster peer: the
	/// link reads every broadcast, hidden ones included, and publishes anywhere. A
	/// [`Link::Upstream`](moq_auth::Link::Upstream) link is never offered a route
	/// learned on another upstream link, as with [`Peer::with_upstream`]. A session
	/// the embedder accepts goes through [`scope`](Self::scope) instead, under a
	/// grant naming the link.
	///
	/// Each call starts a new presence in the stats and a new count in the drain;
	/// take one per link and keep it across the link's reconnects.
	///
	/// Pin the session's peer node with
	/// [`Client::with_peer_node`](moq_net::Client::with_peer_node), derived from the
	/// identity the transport authenticated, so reconnects and redundant links to the
	/// same relay count as one peer and routes never loop between them.
	pub fn peer_link(&self, link: moq_auth::Link) -> PeerLink {
		let granted = PeerScope::default()
			.granted(link)
			.expect("an unscoped link is a valid grant");
		let (import, export) = self
			.handles(&granted, origin::Priority::default())
			.expect("an unscoped link exchanges both ways");
		let Dialed { limits, stats, serving } = self.dialed(&granted);
		PeerLink {
			publisher: export.expect("an unscoped link exports"),
			subscriber: import.expect("an unscoped link imports"),
			limits,
			stats,
			serving,
		}
	}

	/// The origin marked with the grant's link and with its mounts applied,
	/// before it is scoped to the session. A mount the origin refuses
	/// (overlapping another) admits nothing.
	fn mounted(&self, token: &auth::Granted) -> Option<origin::Producer> {
		let mut origin = match token.link {
			Some(moq_auth::Link::Upstream) => self.origin.clone().with_link(origin::Link::Upstream),
			Some(moq_auth::Link::Peer) => self.origin.clone().with_link(origin::Link::Peer),
			None => self.origin.clone(),
		};
		for (at, target) in &token.mounts {
			let mounted = token.root.join(at).map_err(moq_net::Error::from);
			origin = match mounted.and_then(|at| origin.mount(at, target)) {
				Ok(origin) => origin,
				Err(err) => {
					tracing::warn!(root = ?token.root, ?at, ?target, ?err, "grant mount refused");
					return None;
				}
			};
		}
		if let Some(stats) = self.shared.stats_paths.as_ref().filter(|stats| stats.roots)
			&& !token.root.is_empty()
		{
			origin = Self::mount_stats(origin, &token.root, &stats.prefix)?;
		}
		Some(origin)
	}

	/// Present `root`'s own stats at `<root>/<prefix>`, read-only, so nothing a session
	/// under the root publishes there is mistaken for them or read unmetered. When the
	/// mount is refused, such as when a grant's mount overlaps it or the root is too
	/// long to nest, the subtree is excluded instead. `None` if that fails too.
	fn mount_stats(origin: origin::Producer, root: &Path, prefix: &Path) -> Option<origin::Producer> {
		let at = root.join(prefix).ok()?;
		let mounted = moq_stats::root_prefix(prefix, root)
			.map_err(moq_net::Error::from)
			.and_then(|target| origin.mount(&at, target));
		match mounted {
			Ok(origin) => Some(origin),
			Err(err) => {
				tracing::debug!(?root, ?err, "root stats mount refused, excluding it");
				origin.exclude(at).ok()
			}
		}
	}

	/// Whether `--cluster-lan` asked this relay to discover peers over mDNS.
	fn lan(&self) -> bool {
		self.shared.config.lan.enabled
	}

	/// The credential a LAN path carries, if `path` is `/.cluster/<credential>`.
	///
	/// `/.cluster` and `/.cluster/` with no credential, and a path that merely
	/// starts with those letters (`/.clusterish`), yield `None`.
	pub(crate) fn lan_credential(path: &str) -> Option<&str> {
		let rest = path.strip_prefix(CLUSTER_PATH)?;
		match rest.strip_prefix('/') {
			Some(credential) if !credential.is_empty() => Some(credential),
			_ => None,
		}
	}

	/// Whether `path` is the LAN mesh marker, with or without a credential.
	pub fn is_lan_path(path: &str) -> bool {
		path == CLUSTER_PATH || path.starts_with(concat!("/.cluster", "/"))
	}

	/// Verify a presented `/.cluster/<credential>` against the live advertisement.
	///
	/// `None` means this cluster has no LAN discovery, so the path must be
	/// refused rather than routed through JWT or public prefixes.
	pub(crate) fn verify_lan_credential(&self, presented: &str) -> Option<bool> {
		self.shared
			.lan_auth
			.get()
			// Constant time, so the comparison leaks nothing of the credential through timing.
			.map(|auth| rind::constant_time::verify(auth.credential.as_bytes(), presented.as_bytes()).is_ok())
	}

	/// The grant a LAN peer gets once its membership proof checks out: everything,
	/// billed under `--cluster-tier`. The proof is a secret this relay minted for
	/// itself, so no auth server is asked.
	///
	/// It is advertised to whoever is on the network, unless a shared secret keeps it from hosts
	/// that are not relays. Without one, none is believed about who dials, so none carries tunnels.
	pub(crate) fn lan_peer_grant(&self) -> moq_auth::Grant {
		let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		if self.shared.tunnels.is_some() && self.shared.config.lan.secret.is_some() {
			grant.dial = moq_net::Prefixes::all();
			grant.accept = moq_net::Prefixes::all();
		}
		grant.tier = self.shared.config.tier.clone().filter(|tier| !tier.is_empty());
		grant.link = Some(moq_auth::Link::Peer);
		grant
	}

	/// What a dialed link scoped as `granted` runs with beside its [`handles`](Self::handles): its
	/// limits, stats, and count in the drain. The relay's own dials and [`Self::peer_link`] both
	/// take theirs from here.
	fn dialed(&self, granted: &auth::Granted) -> Dialed {
		// Cluster dials use their configured stats tier and record under the link's
		// root, as an accepted peer with the same grant does, with an empty label.
		// The link is one presence across reconnects: each session it dials records how it
		// ended, and the last one to end decides whether the link failed.
		let stats = self
			.stats
			.tier(self.cluster_tier())
			.session(moq_net::stats::SessionInfo::new(Path::empty()).with_root(granted.root.clone()));
		Dialed {
			limits: self.shared.peer_limits,
			stats,
			// Counted before the first dial, so a drain that starts while the session
			// connects still waits for it.
			serving: self.shared.shutdown.serve_link(),
		}
	}

	/// Check that the origin accepts `target`'s scope, such as mounts that do not
	/// overlap, without starting a link.
	fn scoped(&self, target: &DialTarget) -> anyhow::Result<()> {
		self.handles(&target.granted()?, target.priority).map(drop)
	}

	/// [`scoped`](Self::scoped), for a peer this relay's own configuration names. A list from
	/// `api.url` may be shared with relays that do carry tunnels.
	fn configured(&self, target: &DialTarget) -> anyhow::Result<()> {
		anyhow::ensure!(
			self.shared.tunnels.is_some() || (target.scope.dial.is_none() && target.scope.accept.is_none()),
			"cluster peer names `dial` or `accept`, which needs --kixel"
		);
		self.scoped(target)
	}

	/// The origin handles of a dialed link: where the peer's routes land, ranked at `priority`, and
	/// what ours are offered from, scoped as `granted` would scope the peer dialing in. A direction
	/// the link exchanges nothing in has none.
	///
	/// The peer's routes entered the cluster elsewhere, and an upstream peer is never
	/// offered another upstream's. A peer that predates the hidden opt-in still
	/// discovers our hidden routes; see [`Self::scope`].
	fn handles(
		&self,
		granted: &auth::Granted,
		priority: origin::Priority,
	) -> anyhow::Result<(Option<origin::Producer>, Option<origin::Consumer>)> {
		// Tunnels are routed by the node and the priority the link takes from its handles, so with
		// them on, one that exchanges nothing has handles that reach nothing.
		let nothing = || match &self.shared.tunnels {
			Some(_) => {
				let origin = self.mounted(granted).context("cluster peer mounts refused")?;
				Ok(Some(origin.scope(&granted.root, &moq_net::Prefixes::all())?.empty()))
			}
			None => anyhow::Ok(None),
		};
		let import = match granted.publish.path.is_empty() {
			true => nothing()?,
			false => Some(self.publisher(granted).context("cluster peer import scope refused")?),
		};
		let export = match granted.subscribe.path.is_empty() {
			true => nothing()?,
			false => Some(self.subscriber(granted).context("cluster peer export scope refused")?),
		};
		Ok((
			import.map(|origin| origin.with_priority(priority)),
			export.map(|origin| origin.consume().with_hidden(true)),
		))
	}

	/// Scope an accepted LAN peer, its routes ranked at `--cluster-lan-priority` as a dialed
	/// one's are.
	pub(crate) fn scope_lan(&self, lease: auth::Lease, request: &moq_auth::Request) -> Result<Scoped, auth::Error> {
		let mut admitted = self.scope_fixed(lease, request)?;
		let priority = self.shared.config.lan.priority();
		admitted.publisher = admitted.publisher.map(|origin| origin.with_priority(priority));
		Ok(admitted)
	}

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
					connect.versions().iter().any(moq_net::Version::has_request_path),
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
				.tls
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

		// Built here, so a bad template fails startup rather than every dial, and
		// last, so a start that fails earlier never binds a fixed `[connect]` port.
		// Static and API peers share a client. An idle mesh needs no socket.
		let shared_client = if statics || lan {
			let client = self
				.peer_config(!statics, None)?
				.init()
				.context("cluster peers configured but the dial template is unusable")?;
			// A static peer no transport carries would only be redialed forever; refuse it here.
			// Named by key, never by URL, so an inline `?jwt=` stays out of the error.
			let own = node.as_deref().map(PeerKey::canonicalize);
			let undialable = self.shared.config.connect.iter().find_map(|peer| {
				let target = DialTarget::from_peer(peer).ok()?;
				let err = client.dialable(&target.url).err()?;
				(own.as_ref() != Some(&target.key)).then_some((target.key, err))
			});
			if let Some((key, err)) = undialable {
				// Closed, not dropped, so a corrected start can bind a fixed `[connect]` port again.
				client.close().await;
				return Err(anyhow::Error::new(err).context(format!("--cluster-connect peer {key} can't be dialed")));
			}
			statics.then(|| Box::new(client))
		} else {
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

	/// The dials and peer sources for the work [`start`](Self::start) resolved:
	/// the static peers dialed at once, and the `api.url` reconciler and LAN
	/// discovery queued to feed the same dial set.
	fn mesh(self, work: Work) -> anyhow::Result<Mesh> {
		let Work {
			shared_client: _,
			http,
			node,
			token,
			rotation,
			discovery,
		} = work;

		let (rotated, current) = tokio::sync::watch::channel(token.read()?);
		let commands = DialCommands::default();
		let mut mesh = Mesh {
			peers: self.shared.dialers.peers.consume().into(),
			cluster: self.clone(),
			token: current,
			dialed: DialMap::new(node.as_deref().map(PeerKey::canonicalize)),
			sources: kio::Tasks::new(),
			commands: commands.clone(),
		};

		for peer in &self.shared.config.connect {
			let target = DialTarget::from_peer(peer).context("invalid --cluster-connect peer URL")?;
			if !mesh.dialed.contains(&target.key) {
				let mut dial = dialer(&mesh.cluster, &mesh.token);
				mesh.dialed.upsert(target, DialSource::Static, &mut dial);
			}
		}

		if let Some(rotation) = rotation {
			// Ends once the relay drains, when the dial set is frozen.
			let shutdown = self.shared.shutdown.clone();
			mesh.sources.push(Child::new("cluster token watch", async move {
				Self::run_token_rotation(token, rotation, rotated, shutdown).await;
				Ok(())
			}));
		}

		if let Some(source) = self.shared.config.api.url.clone() {
			let commands = commands.clone();
			// Its ending is ordinary: it only stops when updates are disabled.
			mesh.sources.push(Child::new("cluster.api.url reconciler", async move {
				Self::run_connect_api(source, node, commands, http).await;
				Ok(())
			}));
		}

		if let Some(discovery) = discovery {
			// A dial ending is ordinary (that peer went away), but discovery ending is
			// the relay going blind, so `run_mdns` only returns an error.
			let lan = self.shared.config.lan.clone();
			mesh.sources
				.push(Child::new("LAN discovery", Self::run_mdns(commands, discovery, lan)));
		}

		Ok(mesh)
	}

	/// Dial every process that advertises itself on the LAN.
	///
	/// Each candidate is [`Peer::urls`](moq_tokio::mdns::Peer::urls) in order
	/// (node first) on `/.cluster/<credential>`, with the advertised fingerprint
	/// pinned. The lower discovery id dials; the other waits inbound. A LAN dial
	/// never carries `?jwt=`: [`Config::token`] is for non-LAN peers
	/// only. A node URL without verified TLS is skipped.
	async fn run_mdns(
		commands: DialCommands,
		mut discovery: moq_tokio::mdns::Discovery,
		lan: LanConfig,
	) -> anyhow::Result<()> {
		use moq_tokio::mdns::Event;

		let mut adverts = lan::Adverts::default();
		while let Some(event) = discovery.recv().await {
			match event {
				Event::Found(peer) => {
					if !discovery.should_dial(&peer.id) {
						continue;
					}
					let target = match DialTarget::from_lan_peer(&peer, &lan) {
						Ok(target) => target,
						Err(err) => {
							tracing::warn!(%err, "invalid LAN peer advertisement; skipping");
							continue;
						}
					};
					let _ = commands.try_push(adverts.found(peer.id, target));
				}
				Event::Lost(id) => {
					if let Some(command) = adverts.lost(&id) {
						let _ = commands.try_push(command);
					}
				}
				_ => continue,
			}
		}

		// Discovery only ends if the daemon or its channel died. The relay would
		// otherwise keep serving, still reporting ready, while permanently blind to
		// LAN peers. Startup refuses to come up without mDNS, so losing it later is
		// the same failure arriving late.
		anyhow::bail!("LAN discovery stopped unexpectedly");
	}

	/// Drive `--cluster-api-url`: an http(s) URL is polled, a local path (or
	/// `file://` URL) is watched for changes. Either way the source yields a JSON
	/// array of peers that's reconciled into the shared dial map.
	async fn run_connect_api(
		source: String,
		node: Option<String>,
		commands: DialCommands,
		http: Option<crate::http_client::CachedClient>,
	) {
		match Url::parse(&source) {
			Ok(url) if matches!(url.scheme(), "http" | "https") => {
				let http = http.expect("http(s) connect_api client built at startup");
				Self::run_connect_api_http(url, node, commands, http).await;
			}
			Ok(url) if url.scheme() == "file" => match url.to_file_path() {
				Ok(path) => Self::run_connect_api_file(path, commands).await,
				Err(()) => tracing::error!(%source, "cluster.api.url file URL is not a valid local path"),
			},
			// Anything that isn't a URL we recognize is treated as a filesystem path.
			_ => Self::run_connect_api_file(PathBuf::from(&source), commands).await,
		}
	}

	/// Poll an http(s) endpoint for the peer list on a fixed cadence
	/// ([`CONNECT_API_POLL_INTERVAL`]). Freshness and conditional revalidation are
	/// handled by the single-URL cache owned by `http`.
	/// Fails static: a failed fetch logs and keeps the current dials rather than
	/// tearing the cluster down.
	async fn run_connect_api_http(
		url: Url,
		node: Option<String>,
		commands: DialCommands,
		http: crate::http_client::CachedClient,
	) {
		let mut tick = kio::clock::interval(CONNECT_API_POLL_INTERVAL);
		// A slow fetch must not bank missed ticks into a catch-up burst; just resume
		// the cadence from the next whole interval.
		tick.set_missed_tick_behavior(kio::clock::MissedTickBehavior::Skip);
		loop {
			tick.tick().await;

			let mut req_url = url.clone();
			if let Some(node) = &node {
				req_url.query_pairs_mut().append_pair("node", node);
			}

			match Self::fetch_peer_list(&http, req_url).await {
				Ok(list) => Self::apply_peer_list(list, &commands),
				Err(err) => tracing::warn!(%err, "cluster.api.url fetch failed; keeping current peers"),
			}
		}
	}

	/// Publish the cluster token to `rotated` whenever its file changes, until the
	/// relay drains. An unreadable or empty file keeps the last token, so a rotation
	/// caught mid-write never strands a peer, and the next change reads it again.
	async fn run_token_rotation(
		token: ClusterToken,
		mut files: moq_tokio::watch::Files,
		rotated: tokio::sync::watch::Sender<Option<String>>,
		mut shutdown: crate::shutdown::Observer,
	) {
		loop {
			tokio::select! {
				biased;
				() = shutdown.started() => return,
				() = files.changed() => {}
			}
			Self::reload_token(&token, &rotated);
		}
	}

	/// Publish the cluster token file's current token to `rotated`, if it changed.
	///
	/// Only a token replaces a token. A rewrite that truncates before it writes
	/// (`echo $JWT > token`) reads empty in between, which no read can tell apart from
	/// a file left empty on purpose, and taking it as a removal would replace every
	/// peer session with one presenting nothing, then again once the write lands.
	fn reload_token(token: &ClusterToken, rotated: &tokio::sync::watch::Sender<Option<String>>) {
		match token.read() {
			Ok(Some(current)) => {
				rotated.send_if_modified(|token| {
					let changed = token.as_deref() != Some(current.as_str());
					*token = Some(current);
					changed
				});
			}
			Ok(None) => tracing::debug!("the cluster token file is empty; keeping the current token"),
			Err(err) => tracing::warn!(err = format!("{err:#}"), "keeping the current cluster token"),
		}
	}

	/// Watch a local peer-list file, reconciling whenever it changes. Backed by
	/// [`moq_tokio::watch::Files`] (OS notifications with a polling fallback).
	/// Fails static: a missing or malformed file keeps the current dials, and the
	/// next change triggers a fresh attempt.
	async fn run_connect_api_file(path: PathBuf, commands: DialCommands) {
		Self::reload_connect_api_file(&path, &commands);

		let mut watcher = match moq_tokio::watch::Files::new(std::slice::from_ref(&path)) {
			Ok(watcher) => watcher,
			Err(err) => {
				tracing::error!(%err, ?path, "failed to watch cluster.api.url file; updates disabled");
				return;
			}
		};

		loop {
			watcher.changed().await;
			Self::reload_connect_api_file(&path, &commands);
		}
	}

	/// Re-read the peer-list file and reconcile. Any read/parse error keeps the
	/// current dials; the [`Files`](moq_tokio::watch::Files) only
	/// re-invokes this on a real change, so a malformed file isn't re-warned on a
	/// loop.
	fn reload_connect_api_file(path: &std::path::Path, commands: &DialCommands) {
		match std::fs::read_to_string(path) {
			Ok(body) => match serde_json::from_str::<Vec<Peer>>(&body) {
				Ok(list) => Self::apply_peer_list(list, commands),
				Err(err) => {
					tracing::warn!(%err, ?path, "cluster.api.url file is not a JSON array of peers; keeping current peers")
				}
			},
			Err(err) => tracing::warn!(%err, ?path, "failed to read cluster.api.url file; keeping current peers"),
		}
	}

	/// Fetch and parse the peer list from the cache-backed HTTP client.
	async fn fetch_peer_list(http: &crate::http_client::CachedClient, url: Url) -> anyhow::Result<Vec<Peer>> {
		let response = http.get(url).await?;
		anyhow::ensure!(
			response.status.is_success(),
			"cluster.api.url returned {}",
			response.status
		);
		serde_json::from_slice(&response.body).context("cluster.api.url response is not a JSON array of peers")
	}

	/// Queue a freshly fetched peer list for the dial map to reconcile: dial peers
	/// that are new and drop API peers that disappeared. An invalid list queues
	/// nothing, keeping the current dials.
	fn apply_peer_list(list: Vec<Peer>, commands: &DialCommands) {
		// Dedupe on stable identity, while retaining the full dial configuration so a
		// cost or credential update replaces the existing session.
		let desired = match parse_peer_list(list) {
			Ok(desired) => desired,
			Err(err) => {
				tracing::warn!(%err, "invalid cluster.api.url peer list; keeping current peers");
				return;
			}
		};

		let _ = commands.try_push(DialCommand::Api(desired));
	}

	/// Keeps a session with a peer. A change to how the peer is dialed drops the session for another,
	/// whose readers resubscribe. A tunnel cannot, so with them on [`Self::run_remote_session`]
	/// replaces the session itself, once another serves.
	///
	/// Boxed as `dyn Send`, as is each session in [`Self::run_remote_once`]: proving
	/// the nested dial futures `Send` in one piece exceeds rustc's recursion limit.
	fn supervise_remote(
		self,
		credential: Credential,
		mut dial: crate::nodes::Dial,
	) -> Pin<Box<dyn Future<Output = ()> + Send>> {
		Box::pin(async move {
			let dialers = self.shared.dialers.clone();
			dialers
				.supervise(async move {
					let mut peer = credential.clone();
					loop {
						let target = peer.target();
						let session = async {
							if let Err(err) = self.clone().run_remote(target.clone(), credential.clone(), &dial).await {
								tracing::warn!(%err, peer = %target.key, "cluster peer connection ended");
							}
						};
						tokio::select! {
							biased;
							() = peer.moved(&target), if self.shared.tunnels.is_none() => {}
							() = session => return,
						}
						tracing::info!(peer = %target.key, "dialing cluster peer anew");
						dial = self.shared.nodes.dial(&target.key);
					}
				})
				.await;
		})
	}

	#[tracing::instrument("remote", skip_all, err, fields(remote = %target.key))]
	async fn run_remote(
		self,
		mut target: DialTarget,
		mut credential: Credential,
		dial: &crate::nodes::Dial,
	) -> anyhow::Result<()> {
		let tunnels = self.shared.tunnels.is_some();
		let granted = target.granted()?;
		if !tunnels && granted.publish.path.is_empty() && granted.subscribe.path.is_empty() {
			tracing::warn!(peer = %target.key, "cluster peer carries only tunnels, which need --kixel; skipping it");
			return Ok(());
		}
		let mut redial = Redial::default();
		let mut shutdown = self.shared.shutdown.clone();

		loop {
			// A draining relay dials nothing new: its peers would only be drained again.
			if shutdown.deadline().is_some() {
				return Ok(());
			}
			let mut connected = false;
			let result = self
				.run_remote_once(&target, &mut credential, dial, &mut connected)
				.await;
			dial.disconnected();

			// An attempt ends in an error, its own reconnects having given up, or drained or undialable.
			let err = match result {
				Ok(()) => return Ok(()),
				Err(err) => err,
			};
			tracing::warn!(%err, peer = %target.key, "cluster peer error; will retry");

			let wait = redial.next(connected, &mut kio::clock::rng());
			tokio::select! {
				biased;
				() = shutdown.started() => return Ok(()),
				// Without tunnels, this dial is dropped for another.
				() = credential.moved(&target), if tunnels => {
					target = credential.target();
					redial = Redial::default();
				}
				() = kio::clock::sleep(wait) => {}
			}
		}
	}

	/// One session to the peer, dialed as `target` says and presenting `credential` as it changes.
	/// It runs until the session gives up, or until the relay's drain has drained it, and
	/// sets `connected` once the peer has accepted it.
	async fn run_remote_once(
		&self,
		target: &DialTarget,
		credential: &mut Credential,
		dial: &crate::nodes::Dial,
		connected: &mut bool,
	) -> anyhow::Result<()> {
		// Each attempt is its own session, so it gets its own id. Matches the span an
		// accepted connection runs under, so both directions log the same way.
		let id = self.next_connection_id();
		// A panic fails this attempt like any other error, so the peer is redialed.
		let session: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>> =
			Box::pin(self.run_remote_session(id, target, credential, dial, connected));
		moq_tokio::panic::isolate(session)
			.instrument(tracing::info_span!("conn", id))
			.await
			.context("cluster peer session panicked")?
	}

	/// With tunnels on, a change to how the peer is dialed is followed here, by a session that
	/// replaces the live one as it does for a token the live one cannot take.
	async fn run_remote_session(
		&self,
		id: u64,
		target: &DialTarget,
		credential: &mut Credential,
		dial: &crate::nodes::Dial,
		connected: &mut bool,
	) -> anyhow::Result<()> {
		let tunnels = self.shared.tunnels.is_some();
		let mut target = target.clone();
		let link = self.dialed(&target.granted()?);
		// One node for every session this attempt dials, so a replacement is the same peer
		// reconnecting: routes learned on either stay off both.
		let node = moq_net::NodeId::random();
		let Some(dialer) = self.dialer(&target, &link, node)? else {
			return Ok(());
		};

		let mut presented = credential.current();
		let mut live = dialer.connect(id, presented.clone());
		let mut renewal = Renewal::Settled;
		// Spaces out replacements that keep failing, while the live session serves.
		let mut retry = Redial::default();
		let mut retiring = futures::stream::FuturesUnordered::new();
		let mut shutdown = self.shared.shutdown.clone();
		loop {
			dial.serving(live.id, &live.observation);
			*connected |= live.observation.connects > 0;
			// Whether the live session needs a replacement, dialed at the end of this turn.
			let replace = tokio::select! {
				biased;
				() = shutdown.started() => break,
				changed = live.changed() => {
					if let Err(err) = changed {
						// The live session gave up: a replacement already dialed carries on.
						let Renewal::Replacing(next) = std::mem::replace(&mut renewal, Renewal::Settled) else {
							return Err(err.into());
						};
						live = *next;
					}
					false
				}
				renewed = renewal.next() => match renewed {
					Renewed::Replacement(changed) => {
						let Renewal::Replacing(next) = &renewal else { unreachable!("only a replacement changes") };
						match changed {
							Ok(()) if next.serving() => {
								let Renewal::Replacing(next) = std::mem::replace(&mut renewal, Renewal::Settled) else {
									unreachable!("checked above");
								};
								let old = std::mem::replace(&mut live, *next);
								tracing::info!("a session replacing the live one connected; draining the old one");
								let successor = tunnels.then(|| live.monitor.clone());
								retiring.push(old.retire(successor, dial, shutdown.clients().drain_timeout));
								retry = Redial::default();
							}
							Ok(()) => dial.observe(next.id, &next.observation),
							Err(err) => {
								let wait = retry.next(false, &mut kio::clock::rng());
								tracing::warn!(%err, ?wait, "the peer refused a session replacing the live one, which serves until a retry");
								renewal = Renewal::Waiting(Box::pin(kio::clock::sleep(wait)));
							}
						}
						false
					}
					Renewed::Answered(Ok(())) => {
						tracing::info!("the peer accepted the new token on the live session");
						live.granted(&presented);
						renewal = Renewal::Settled;
						false
					}
					// Refused, or a session that carries no token in band (before lite-07):
					// either way, a new session presenting it is the only way to renew it.
					Renewed::Answered(Err(err)) => {
						tracing::info!(%err, "the live session did not take the new token; dialing a replacement");
						true
					}
					// The peer may take by now what it refused, and tunnels would rather stay.
					Renewed::Retry => match tunnels && live.dialer.target.same_dial(&target) {
						true => match live.present(&presented, tunnels) {
							Some(answer) => {
								renewal = Renewal::Answering(answer);
								false
							}
							None => true,
						},
						false => true,
					},
				},
				() = credential.changed() => {
					let tokens = credential.current();
					let rotated = tokens != presented;
					presented = tokens;
					// Without tunnels, this session is dropped for another.
					let next = tunnels.then(|| credential.target()).filter(|next| !next.same_dial(&target));
					if !rotated && next.is_none() {
						continue;
					}
					target = next.unwrap_or(target);
					retry = Redial::default();
					// Every later dial presents them, and the live session tries them in band.
					let answer = rotated.then(|| live.present(&presented, tunnels)).flatten();
					let stays = live.dialer.target.same_dial(&target);
					match (answer, &renewal) {
						// Back to what the live session is and has.
						_ if tunnels && stays && live.granted == presented => {
							renewal = Renewal::Settled;
							false
						}
						// In band only adds a token: a session's connection credential lasts as long
						// as it does, so dropping every token takes a session dialed without one. So
						// does a replacement under way, which presents what it was dialed with.
						(Some(answer), Renewal::Settled | Renewal::Answering(_)) if stays => {
							renewal = Renewal::Answering(answer);
							false
						}
						_ => true,
					}
				}
				() = async { retiring.next().await; }, if !retiring.is_empty() => false,
			};
			if replace {
				let dialer = match live.dialer.target.same_dial(&target) {
					true => Ok(Some(live.dialer.clone())),
					false => self.dialer(&target, &link, node),
				};
				renewal = match dialer {
					Ok(Some(dialer)) => {
						Renewal::Replacing(Box::new(dialer.connect(self.next_connection_id(), presented.clone())))
					}
					Ok(None) => return Ok(()),
					Err(err) => {
						let wait = retry.next(false, &mut kio::clock::rng());
						tracing::warn!(%err, ?wait, "no way to dial a session replacing the live one, which serves until a retry");
						Renewal::Waiting(Box::pin(kio::clock::sleep(wait)))
					}
				};
			}
		}
		// A replacement that published its session before the drain decides gets a GOAWAY
		// too; one still connecting just stops.
		if let Renewal::Replacing(leg) = renewal {
			retiring.push(leg.retire(None, dial, shutdown.clients().drain_timeout));
		}
		// Drained like an accepted session, so the peer hears GOAWAY and moves its
		// routes before this relay goes, rather than seeing the link drop as a crash.
		tokio::join!(
			// A first dial still running just stops, and a session published before the
			// drain's stop decision gets the GOAWAY too.
			async {
				link.serving.drain_link(live.connecting).await;
				// The monitor may still be live until the aborted reconnect task exits.
				dial.serving_drained(live.id);
			},
			// Rotation uses the normal grace, bounded by the final shutdown deadline.
			shutdown.until_deadline(async { while retiring.next().await.is_some() {} })
		);
		Ok(())
	}

	/// How to dial `target` for sessions of `link`, whose peer is `node`. `None` once the cluster
	/// closes, or when its client can never reach it.
	fn dialer(&self, target: &DialTarget, link: &Dialed, node: moq_net::NodeId) -> anyhow::Result<Option<Dialer>> {
		let addrs = moq_tokio::Addrs::collect(target.addrs()).context("peer advertised no reachable address")?;
		let Some((client, held)) = self.peer_client(&addrs, target)? else {
			return Ok(None);
		};
		let granted = target.granted()?;
		let (import, export) = self.handles(&granted, target.priority)?;
		let mut client = client
			.with_stats(link.stats.clone())
			.with_limits(link.limits)
			.with_peer_node(node);
		if let Some(export) = export {
			client = client.with_publisher(export);
		}
		if let Some(import) = import {
			client = client.with_subscriber(import);
		}
		if let Some(cost) = target.cost {
			client = client.with_cost(cost);
		}
		if let Some(tunnels) = &self.shared.tunnels {
			client = client.with_link(tunnels.dialed(&granted));
		}
		// The GOAWAY lifecycle lives in the reconnect loop: on an upstream GOAWAY it
		// dials the replacement while the old session keeps serving, so the old
		// routes stay attached and the origin hands live tracks over at a group
		// boundary. A peer that redirects us straight after the handshake counts as
		// a failed attempt, so an A-redirects-to-B-redirects-to-A loop escalates
		// through backoff and eventually gives up instead of migrating forever.
		// Downstream sessions never see a GOAWAY of their own.
		//
		// Forced on, whatever the template client says: a cluster peer link that
		// stopped following GOAWAY would break rolling handoff, redialing the drained
		// URL after the old session finally closed instead of migrating to the
		// replacement.
		//
		// A GOAWAY naming no URI is a relay draining to restart. A peer URL names
		// that one node, so the loop redials it once: a node that hands its port to
		// a replacement serving beside it (see `handoff`) is reached that way, and
		// the drained session leaves within its handover. A redial that reaches the
		// draining process again is drained at once, and serves on until the node
		// closes it rather than redialing for the rest of its window; its routes
		// already rank as draining, below the replacement's once those are eligible in the
		// same claim, and the redial after that close finds the replacement.
		let client = client.with_reconnect(true).with_restart(moq_tokio::Restart::Handoff);
		Ok(Some(Dialer {
			target: target.clone(),
			addrs,
			client,
			_held: held.map(Arc::new),
		}))
	}

	/// The client to dial `target` with, and its hold on a client of its own. `None` once the
	/// cluster closes, or when the client can never reach it.
	fn peer_client(
		&self,
		addrs: &moq_tokio::Addrs,
		target: &DialTarget,
	) -> anyhow::Result<Option<(moq_tokio::Client, Option<Held>)>> {
		// LAN peers need their own fingerprint, even on a shared listener.
		let shared_client = match &*self.shared.dialers.lock() {
			DialersPhase::Open(state) if !target.lan => state.shared_client.clone(),
			DialersPhase::Open(_) => None,
			DialersPhase::Closing(_) => return Ok(None),
		};
		let (client, held) = match shared_client {
			Some(shared) => (shared, None),
			None => {
				let client = self.peer_config(true, Some(target))?.init()?;
				let held = self.shared.dialers.hold(&client)?;
				(client, Some(held))
			}
		};

		// Startup refuses such a static peer. One from `api.url` or the LAN arrives later and
		// would fail every redial alike, so it is logged once and left undialed.
		let dialable = addrs
			.as_slice()
			.iter()
			.map(|addr| client.dialable(addr.url()))
			.reduce(Result::or);
		if let Some(Err(err)) = dialable {
			tracing::warn!(%err, "cluster peer can't be dialed; skipping it");
			return Ok(None);
		}
		Ok(Some((client, held)))
	}

	/// Peer settings from the dial template, with the [`Options::peer`] QUIC
	/// limits, since every dial is a peer. It dials from the [`dialer`](Cluster::with_dialer)
	/// when there is one.
	///
	/// Every peer client's reconnect loop gives up eventually: an unset or `none`
	/// backoff timeout, which would retry forever, takes [`PEER_RETRY`] instead. The
	/// redial loop already retries forever, resolving the peer's addresses again.
	///
	/// A LAN `target` keeps only request-path versions, and without a dialer binds an
	/// ephemeral port beside the static peers' socket. A `target` fingerprint is
	/// pinned on a clean TLS config, so the relay's CA roots cannot combine with it.
	fn peer_config(&self, ephemeral: bool, target: Option<&DialTarget>) -> anyhow::Result<moq_tokio::client::Config> {
		let mut connect = self
			.shared
			.connect
			.as_deref()
			.cloned()
			.context("cluster dial without a dial template (call Cluster::with_connect)")?;
		let lan = target.is_some_and(|target| target.lan);
		// LAN-only startup validates the template on the same kind of ephemeral
		// socket as the actual LAN dials, leaving a configured fixed port alone.
		if self.shared.dialer.is_none() && ephemeral {
			let mut bind = connect.resolve().bind;
			bind.set_port(0);
			connect.bind = Some(bind);
		}
		if connect.backoff.timeout().is_none() {
			connect.backoff.timeout = Some(PEER_RETRY.into());
		}
		if lan {
			connect.version = connect
				.versions()
				.iter()
				.filter(|version| version.has_request_path())
				.copied()
				.collect();
		}
		if let Some(fingerprint) = target.and_then(|target| target.fingerprint.as_deref()) {
			let mut pinned = moq_tokio::tls::Connect::default();
			pinned.provider = connect.tls.provider;
			pinned.fingerprint = vec![fingerprint.to_string()];
			connect.tls = pinned;
		}
		let mut quic = self.shared.quic.as_deref().cloned().unwrap_or_default();
		self.shared.peer_quic.dial(&mut quic);
		let mut config = moq_tokio::client::Config::default();
		config.connect = connect;
		config.quic = quic;
		config.dialer = self.shared.dialer.clone();
		#[cfg(feature = "test-support")]
		{
			config.sim = self.shared.sim.clone();
		}
		Ok(config)
	}

	/// Start a reconnecting LAN session from discovered details. Tests wire this
	/// without multicast.
	#[cfg(test)]
	fn dial_lan_target(&self, target: &DialTarget) -> anyhow::Result<moq_tokio::Connecting> {
		let addrs = moq_tokio::Addrs::collect(target.addrs()).context("peer advertised no reachable address")?;
		let origin = self.origin.clone().with_link(origin::Link::Peer);
		let mut client = self
			.peer_config(true, Some(target))?
			.init()?
			.with_publisher(&origin)
			.with_subscriber(origin);
		if let Some(cost) = target.cost {
			client = client.with_cost(cost);
		}
		Ok(client.connect(addrs))
	}

	#[cfg(test)]
	fn set_lan_credential(&self, credential: impl Into<String>) {
		let _ = self.shared.lan_auth.set(LanAuth {
			credential: credential.into(),
		});
	}
}

/// Advertise this listener on the LAN: fingerprint when the certificate was
/// generated, node URL when configured, secret when shared.
async fn lan_discovery(
	advertise: &LanAdvertise,
	node: Option<Url>,
	secret: Option<&std::path::Path>,
	app: moq_tokio::mdns::App,
) -> anyhow::Result<moq_tokio::mdns::Discovery> {
	let mut config = moq_tokio::mdns::Config::new(app, advertise.port);
	if let Some(fingerprint) = &advertise.fingerprint {
		config = config.with_fingerprint(fingerprint.clone());
	}
	if let Some(url) = node {
		lan_verified(&url).context("invalid --cluster-node")?;
		// The advertisement is multicast in the clear. The secret authenticates the
		// record, it does not hide it, so anything in the query is handed to every
		// listener on the network.
		//
		// An allowlist rather than a `jwt` denylist: `cost` is the only query param a
		// peer needs off the advertised URL, and listing what may go out means the
		// next credential-bearing param is refused the day it is added instead of
		// leaking until someone remembers to ban it.
		let published: Vec<String> = url
			.query_pairs()
			.map(|(key, _)| key.into_owned())
			.filter(|key| key != "cost")
			.collect();
		anyhow::ensure!(
			published.is_empty(),
			"`--cluster-node` carries query parameters that `--cluster-lan` would broadcast in the clear ({}). \
			 Only `?cost=` may be advertised; pass credentials with `--cluster-token` instead.",
			published.join(", ")
		);
		// Every LAN peer skips an advertised cost that is malformed or 0, so refuse it here.
		take_cost(&mut url.clone()).context("invalid --cluster-node")?;
		config = config.with_node(url);
	}
	if let Some(secret) = secret {
		let secret = moq_tokio::secret::Secret::read(secret).context("invalid --cluster-lan-secret")?;
		config = config.with_secret(secret);
	}
	Ok(config.advertise().await?)
}

/// Extract and remove the `cost` query param from a peer URL.
///
/// The param is dial-side configuration, not something the peer reads off the
/// URL (it rides SETUP instead), so it is stripped before connecting. An
/// unparseable value is an error rather than a silent default: a mispriced link
/// skews routing for every broadcast crossing it. So is 0: route selection
/// converges only because every link costs something, so extending a route never
/// leaves it as cheap as the one it came from.
fn take_cost(url: &mut Url) -> anyhow::Result<Option<u64>> {
	let Some(value) = url
		.query_pairs()
		.find_map(|(key, value)| (key == "cost").then(|| value.into_owned()))
	else {
		return Ok(None);
	};
	let cost: u64 = value
		.parse()
		.with_context(|| format!("invalid cost {value:?} on cluster peer URL"))?;
	anyhow::ensure!(
		cost > 0,
		"cost 0 on cluster peer URL; a link costs at least 1, the price of an unpriced link"
	);

	let remaining: Vec<(String, String)> = url
		.query_pairs()
		.filter(|(key, _)| key != "cost")
		.map(|(key, value)| (key.into_owned(), value.into_owned()))
		.collect();
	url.set_query(None);
	if !remaining.is_empty() {
		let mut pairs = url.query_pairs_mut();
		for (key, value) in &remaining {
			pairs.append_pair(key, value);
		}
	}

	Ok(Some(cost))
}

/// Drop `?jwt=` so a dial never presents [`Config::token`] in its URL.
fn strip_jwt(url: &mut Url) {
	let remaining: Vec<(String, String)> = url
		.query_pairs()
		.filter(|(key, _)| key != "jwt")
		.map(|(key, value)| (key.into_owned(), value.into_owned()))
		.collect();
	url.set_query(None);
	if !remaining.is_empty() {
		let mut pairs = url.query_pairs_mut();
		for (key, value) in &remaining {
			pairs.append_pair(key, value);
		}
	}
}

/// The http(s) URL a `--cluster-api-url` source names, or `None` for a local
/// file path, which needs no TLS client.
fn connect_api_url(source: &str) -> anyhow::Result<Option<Url>> {
	let Ok(url) = Url::parse(source) else { return Ok(None) };
	if url.scheme() == "http" {
		anyhow::ensure!(
			moq_net::loopback::contains(&url),
			"--cluster-api-url requires HTTPS except on loopback"
		);
	}
	Ok(matches!(url.scheme(), "http" | "https").then_some(url))
}

/// Resolve a cluster peer to the URL we dial.
///
/// The modern form is a full URL, e.g. `https://host/?jwt=TOKEN`, which is used
/// verbatim. A bare host or `host:port` is wrapped in `https://.../` for
/// `--cluster-api-url` lists; user-supplied `--cluster-connect` entries
/// refuse that form through [`Config::deprecated`].
fn peer_url(peer: &str) -> anyhow::Result<Url> {
	// A full URL has a scheme separator; a bare host or `host:port` does not
	// (and `Url::parse` would otherwise mis-read `host:port` as scheme `host`).
	if peer.contains("://") {
		return Url::parse(peer).context("invalid cluster peer URL");
	}

	Url::parse(&format!("https://{peer}/")).context("invalid cluster peer host")
}

/// Only discovery can supply a LAN credential, separately from the peer identity.
fn configured_url(peer: &str) -> anyhow::Result<Url> {
	let mut url = peer_url(peer)?;
	normalize_peer(&mut url)?;
	Ok(url)
}

fn normalize_peer(url: &mut Url) -> anyhow::Result<()> {
	key::normalize(url);
	anyhow::ensure!(
		!Cluster::is_lan_path(url.path()),
		"the /.cluster path is reserved for LAN discovery"
	);
	Ok(())
}

/// Whether a peer string uses the released bare-host / `host:port` form rather
/// than a full URL. Used so [`Config::deprecated`] can refuse
/// `--cluster-connect` entries that still use it.
fn is_legacy_peer(peer: &str) -> bool {
	!peer.contains("://")
}

/// The wait between dials of one cluster peer: exponential with full jitter, so a
/// mesh recovering from one outage spreads its redials instead of sending them in
/// lockstep, and capped low enough that a peer back from a long outage is picked
/// up within tens of seconds.
struct Redial {
	/// The longest the next wait may be.
	ceiling: std::time::Duration,
}

impl Redial {
	const FIRST: std::time::Duration = std::time::Duration::from_secs(1);
	const CAP: std::time::Duration = std::time::Duration::from_secs(30);

	/// A wait drawn uniformly below the ceiling, which then doubles up to [`Self::CAP`].
	/// An attempt that `connected` starts over at [`Self::FIRST`]: the peer was reachable,
	/// so what ended it is new, not the outage the ceiling grew through.
	fn next(&mut self, connected: bool, rng: &mut impl rand::RngExt) -> std::time::Duration {
		if connected {
			*self = Self::default();
		}
		let wait = self.ceiling.mul_f64(rng.random());
		self.ceiling = (self.ceiling * 2).min(Self::CAP);
		wait
	}
}

impl Default for Redial {
	fn default() -> Self {
		Self { ceiling: Self::FIRST }
	}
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

#[cfg(test)]
impl Cluster {
	/// [`Self::new`] with its [`Driver`] spawned onto the ambient runtime, the way a
	/// test edge runs it. A failed driver panics its task.
	///
	/// With no cache given, it uses [`crate::cache::Cache::unbounded`] rather than the
	/// governed default, so a test's evictions never depend on the host's free memory.
	pub(crate) fn spawn(mut options: Options) -> anyhow::Result<Self> {
		options.cache.get_or_insert_with(crate::cache::Cache::unbounded);
		let (cluster, driver) = Self::new(options)?;
		tokio::spawn(crate::task::boxed(async move {
			if let Err(err) = driver.run().await {
				panic!("cluster driver failed: {err:#}");
			}
		}));
		Ok(cluster)
	}
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod peer_test;

#[cfg(all(test, feature = "test-support"))]
mod links_test;

#[cfg(test)]
mod tests;
