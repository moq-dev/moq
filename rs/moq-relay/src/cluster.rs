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
use reqwest_middleware::ClientWithMiddleware;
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
/// HTTP cache middleware suppresses the actual network round-trip while the cached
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
	http: Option<ClientWithMiddleware>,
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
		http: Option<ClientWithMiddleware>,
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
	/// ([`CONNECT_API_POLL_INTERVAL`]). Freshness is the HTTP cache middleware's job:
	/// while the cached list is still fresh, `send` is served from cache with no
	/// network round-trip; once it's stale the middleware issues a conditional GET
	/// (`ETag` / `Last-Modified`) and serves the cached body if revalidation fails.
	/// Fails static: a failed fetch logs and keeps the current dials rather than
	/// tearing the cluster down.
	async fn run_connect_api_http(url: Url, node: Option<String>, commands: DialCommands, http: ClientWithMiddleware) {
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

	/// Fetch and parse the peer list. Caching, conditional revalidation, and
	/// stale-if-error are handled by the HTTP cache middleware on `http`, so this
	/// just issues the request and parses the (possibly cache-served) body.
	async fn fetch_peer_list(http: &ClientWithMiddleware, url: Url) -> anyhow::Result<Vec<Peer>> {
		let response = http.get(url).send().await.context("cluster.api.url request failed")?;
		anyhow::ensure!(
			response.status().is_success(),
			"cluster.api.url returned {}",
			response.status()
		);
		let body = response.text().await.context("failed to read cluster.api.url body")?;

		serde_json::from_str(&body).context("cluster.api.url response is not a JSON array of peers")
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
mod tests {
	use super::*;
	use crate::Config as RelayConfig;
	use moq_net::frame::Frame;

	#[tokio::test]
	async fn scoped_sessions_drain_by_grant() {
		let (stop, external) = crate::shutdown::Observer::new(Duration::ZERO);
		let (finish, peers) = crate::shutdown::Observer::new(Duration::ZERO);
		let options = Options {
			shutdown: Some(peers.with_external(&external)),
			..Default::default()
		};
		let (cluster, _driver) = Cluster::new(options).unwrap();
		let scope = |link| {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			grant.link = link;
			let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
			let request = moq_auth::Request::new("embedder", moq_auth::Transport::Quic, "/");
			cluster.scope(lease, &request).unwrap().shutdown
		};
		let client = scope(None);
		let peer = scope(Some(moq_auth::Link::Peer));
		stop.start();
		assert!(client.deadline().is_some());
		assert!(peer.deadline().is_none());
		finish.start();
		assert!(peer.deadline().is_some());
	}

	#[test]
	fn programmatic_peers_require_named_stats() {
		for node in [None, Some(""), Some("west")] {
			let mut options = Options::default();
			options.stats.mode = Some(crate::stats::Mode::Full);
			options.stats.node = node.map(str::to_owned);
			let (cluster, _driver) = Cluster::new(options).unwrap();
			let cluster = cluster.with_connect(Default::default(), Default::default());
			let dial = cluster.connect(Peer::new("https://peer.example"));
			assert_eq!(dial.is_ok(), node == Some("west"), "{node:?}");
		}
	}

	#[test]
	fn register_peer_without_runtime() {
		let (cluster, _driver) = Cluster::new(Options::default()).unwrap();
		let traces = tempfile::tempdir().unwrap();
		let mut quic = moq_tokio::quic::Config::default();
		quic.qlog = Some(traces.path().to_owned());
		let cluster = cluster.with_connect(Default::default(), quic);
		let dial = cluster.connect(Peer::new("https://peer.example?jwt=secret")).unwrap();
		assert!(traces.path().read_dir().unwrap().next().is_none());
		assert_eq!(format!("{dial:?}"), r#"Dial(PeerKey("https://peer.example/"))"#);
	}

	/// Exercise policy takeover without polling a network attempt.
	#[tokio::test]
	async fn peer_handles_restore_policy_and_respect_other_sources() {
		moq_tokio::crypto::install_default();
		let config = Config {
			node: Some("https://self.example".into()),
			connect: vec![Peer::new("https://static.example").with_cost(2)],
			..Default::default()
		};
		let cluster = Cluster::spawn(Options::new(config)).unwrap();
		let peer = Peer::new("https://peer.example").with_cost(3);
		assert!(cluster.connect(peer.clone()).is_err());
		let cluster = cluster.with_connect(Default::default(), Default::default());
		let _own = cluster.connect(Peer::new("https://SELF.example:443/")).unwrap();
		let static_peer = cluster
			.connect(Peer::new("https://static.example").with_cost(1))
			.unwrap();
		let old = cluster.connect(peer.clone()).unwrap();
		let latest = cluster.connect(peer.clone().with_cost(4)).unwrap();
		let started = cluster.clone().start().await.unwrap();
		let mut mesh = started.cluster.mesh(started.work.unwrap()).unwrap();
		let waiter = kio::Waiter::noop();
		let key = PeerKey::canonicalize(peer.url());
		let active_cost = |mesh: &Mesh, key: &PeerKey| {
			let entry = &mesh.dialed.entries[key];
			entry.sources.get(entry.active).unwrap().cost
		};
		assert!(mesh.poll_handles(&waiter).is_pending());
		assert_eq!(mesh.dialed.tasks.len(), 2);
		assert_eq!(active_cost(&mesh, &key), Some(4));
		let seeded = PeerKey::canonicalize("https://static.example");
		assert_eq!(active_cost(&mesh, &seeded), Some(2));
		drop(static_peer);
		drop(latest);
		assert!(mesh.poll_handles(&waiter).is_pending());
		assert_eq!(active_cost(&mesh, &key), Some(3));
		assert_eq!(active_cost(&mesh, &seeded), Some(2));
		mesh.apply(DialCommand::Found(Box::new(
			DialTarget::from_peer(&peer.clone().with_cost(5)).unwrap(),
		)));
		assert_eq!(active_cost(&mesh, &key), Some(3));
		drop(old);
		assert!(mesh.poll_handles(&waiter).is_pending());
		assert_eq!(active_cost(&mesh, &key), Some(5));
		mesh.apply(DialCommand::Lost(key));
		assert_eq!(mesh.dialed.tasks.len(), 1);
		cluster.close().await;
		assert!(cluster.connect(peer).is_err());
		assert!(cluster.connect(Peer::new("https://self.example")).is_err());
		assert!(mesh.poll_handles(&waiter).is_ready());
	}

	/// An ordinary CLI client or handoff predecessor can already own the fixed port.
	#[tokio::test]
	async fn idle_mesh_leaves_a_fixed_bind_to_its_owner() {
		kio::clock::host_time();
		moq_tokio::crypto::install_default();
		let owner = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
		let mut connect = moq_tokio::connect::Config::default();
		connect.bind = Some(owner.local_addr().unwrap());
		let mut cluster = Cluster::spawn(Options::new(Config::default()))
			.unwrap()
			.with_connect(connect, Default::default());
		let started = cluster.clone().start().await.unwrap();
		let peer = Peer::new("https://peer.example");
		assert!(cluster.connect(peer.clone()).is_err());
		drop(owner);
		cluster.shared_mut().handoff = true;
		assert!(cluster.connect(peer.clone()).is_err());
		cluster.shared_mut().handoff = false;
		assert!(cluster.connect(Peer::new("ftp://peer.example")).is_err());
		let _first = cluster.connect(peer.clone()).unwrap();
		let _second = cluster.connect(peer).unwrap();
		drop(started);
		cluster.close().await;
	}

	#[tokio::test]
	async fn session_limits_follow_the_admitted_grant() {
		let mut options = Options::default();
		options.client.announces = 2;
		options.peer.announces = 20;
		let cluster = Cluster::spawn(options).unwrap();
		for (link, expected) in [
			(None, 2),
			(Some(moq_auth::Link::Peer), 20),
			(Some(moq_auth::Link::Upstream), 20),
		] {
			let mut grant = moq_auth::Grant::new(moq_net::Prefix::all(), moq_net::Prefix::all());
			grant.link = link;
			let (_producer, consumer) = moq_auth::lease::Producer::new(grant);
			// A cluster-looking path alone never selects the peer policy.
			let lease = auth::Lease::new("/.cluster/untrusted", consumer).unwrap();
			let limits = cluster.limits(&lease);
			assert_eq!(limits.announces, expected);
		}
	}

	/// A verified certificate is a fact for the auth server: only a `peer` grant
	/// discovers hidden routes without asking, on both scoping paths.
	#[tokio::test]
	async fn only_a_peer_grant_discovers_hidden_routes() {
		let cluster = new_cluster(Config::default()).expect("cluster");
		let _hidden = cluster
			.origin
			.route(".stats/node", moq_net::origin::RouteOptions::default());
		let _visible = cluster.origin.route("room", moq_net::origin::RouteOptions::default());
		let mut request = moq_auth::Request::new("test", moq_auth::Transport::Quic, "/");
		request.tls = Some({
			let mut peer = moq_auth::Peer::new("edge0", "ab".repeat(32));
			peer.chain = vec!["ab".repeat(32)];
			peer.issuer = "CN=cluster".into();
			peer
		});
		for peer in [false, true] {
			for session in [false, true] {
				let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
				grant.link = peer.then_some(moq_auth::Link::Peer);
				let lease = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
				let admitted = match session {
					true => cluster.scope_session(lease, &request),
					false => cluster.scope_fixed(lease, &request),
				}
				.expect("admitted");
				let mut announced = admitted.subscriber.expect("subscribe grant").routes();
				let mut seen = Vec::new();
				while let Some(route) = try_next_announced(&mut announced) {
					seen.push(route.prefix.to_string());
				}
				let expected: &[&str] = if peer { &[".stats/node", "room"] } else { &["room"] };
				assert_eq!(seen, expected, "peer={peer}, session={session}");
			}
		}
	}

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	/// The next route and whether it is active.
	async fn next_update(announced: &mut moq_net::origin::Routes) -> Option<(moq_net::announce::Announce, bool)> {
		match announced.next().await? {
			moq_net::origin::RouteEvent {
				kind:
					moq_net::origin::RouteKind::Start
					| moq_net::origin::RouteKind::Update
					| moq_net::origin::RouteKind::Restart,
				announce: route,
				..
			} => Some((route, true)),
			moq_net::origin::RouteEvent {
				kind: moq_net::origin::RouteKind::End | moq_net::origin::RouteKind::Offline,
				announce: route,
				..
			} => Some((route, false)),
			other => panic!("unexpected route event {other:?}"),
		}
	}

	/// The next announcement without blocking.
	fn try_next_announced(announced: &mut moq_net::origin::Routes) -> Option<moq_net::announce::Announce> {
		match announced.try_next()? {
			moq_net::origin::RouteEvent {
				kind: moq_net::origin::RouteKind::Start,
				announce: route,
				..
			} => Some(route),
			other => panic!("expected an announcement: got {other:?}"),
		}
	}

	fn new_cluster(config: Config) -> anyhow::Result<Cluster> {
		Cluster::spawn(Options::new(config))
	}

	/// A grant's mount reaches the target for subscribe and refuses publish, both
	/// named from the session's root.
	#[tokio::test]
	async fn session_handles_apply_grant_mounts() {
		let cluster = new_cluster(Config::default()).expect("cluster");
		let everything = || moq_net::Prefixes::all();
		let mut grant = moq_auth::Grant::new(everything(), everything());
		grant.mounts.insert(".svc".into(), ".svc/pid".into());
		let token = auth::Granted::new("/pid", &grant).unwrap();

		let _worker = cluster
			.origin
			.route(".svc/pid/foo", moq_net::origin::RouteOptions::default())
			.expect("publish at the fleet path");
		let subscriber = cluster.subscriber(&token).expect("subscribe grant").consume();
		let broadcast = subscriber
			.request(".svc/foo", None)
			.await
			.expect("resolves through the mount");
		assert_eq!(broadcast.info().path.as_str(), ".svc/foo");

		let publisher = cluster.publisher(&token).expect("publish grant");
		assert!(
			publisher
				.route(".svc/foo", moq_net::origin::RouteOptions::hidden())
				.is_err()
		);
		let _cam = publisher
			.route("cam", moq_net::origin::RouteOptions::hidden())
			.expect("publish outside the mount");

		// A mount the origin refuses admits nothing rather than half a grant.
		grant.mounts.insert(".svc/x".into(), ".other".into());
		let token = auth::Granted::new("/pid", &grant).unwrap();
		assert!(cluster.subscriber(&token).is_none());
		assert!(cluster.publisher(&token).is_none());
	}

	/// A grant's hidden exclusion, named from the session's root, keeps the publisher off
	/// the hidden paths beneath it, while its plain paths, and hidden ones elsewhere, publish.
	#[tokio::test]
	async fn session_handles_apply_grant_hidden_exclusions() {
		let cluster = new_cluster(Config::default()).expect("cluster");
		let everything = || moq_net::Prefixes::all();
		let mut grant = moq_auth::Grant::new(everything(), everything());
		grant.publish.exclude_hidden = "robot/d".parse::<moq_net::Prefix>().unwrap().into();
		let token = auth::Granted::new("/pid", &grant).unwrap();
		let publisher = cluster.publisher(&token).expect("publish grant");
		let options = moq_net::origin::RouteOptions::hidden;
		assert!(publisher.route("robot/d/cam/.server", options()).is_err());
		let _cam = publisher.route("robot/d/cam", options()).expect("a plain path beneath");
		let _role = publisher
			.route("robot/.server/d", options())
			.expect("a hidden path elsewhere");
	}

	/// A grant whose mounts chain, or whose mount point is a wildcard, admits
	/// nothing. Mounts apply in key order, so the chain is written with the
	/// mount point on the target sorting last.
	#[tokio::test]
	async fn session_handles_refuse_invalid_grant_mounts() {
		let cluster = new_cluster(Config::default()).expect("cluster");
		let everything = || moq_net::Prefixes::all();
		let invalid: [&[(&str, &str)]; 2] = [&[(".a", "pid/.z"), (".z", "secret")], &[("*", ".svc/pid")]];
		for mounts in invalid {
			let mut grant = moq_auth::Grant::new(everything(), everything());
			for (at, target) in mounts {
				grant.mounts.insert((*at).into(), (*target).into());
			}
			let token = auth::Granted::new("/pid", &grant).unwrap();
			assert!(cluster.subscriber(&token).is_none(), "{mounts:?}");
			assert!(cluster.publisher(&token).is_none(), "{mounts:?}");
		}
	}

	fn with_stats() -> Options {
		Options::default().with_stats(crate::stats::Config {
			mode: Some(crate::stats::Mode::Full),
			..Default::default()
		})
	}

	#[test]
	fn stats_build_without_a_runtime() {
		let (cluster, driver) = Cluster::new(with_stats()).unwrap();
		assert!(cluster.stats.is_enabled());
		drop((cluster, driver));
	}

	#[test]
	fn invalid_stats_config_errors() {
		let options = Options::default().with_stats(crate::stats::Config {
			mode: Some(crate::stats::Mode::Full),
			interval: Some(Duration::ZERO.into()),
			..Default::default()
		});
		let err = Cluster::new(options).err().expect("a zero interval is refused");
		assert!(format!("{err}").contains("stats.interval"), "got: {err}");
	}

	#[kio::test]
	async fn stats_end_with_the_driver() {
		let (cluster, driver) = Cluster::new(with_stats()).unwrap();
		let consumer = cluster.origin.consume();
		let path = Path::from_static(".stats/node");
		let announced = async {
			consumer
				.follow(&path, None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap()
		};
		let futures::future::Either::Right((broadcast, driver)) =
			futures::future::select(Box::pin(driver.run()), Box::pin(announced)).await
		else {
			panic!("the driver stopped before publishing stats");
		};
		assert!(!broadcast.is_closed());
		drop(driver);
		assert!(broadcast.is_closed(), "dropping the driver stopped the publisher");
		drop(cluster);
	}

	/// A relay serving beside its predecessor drains its registry from the start, so a row that
	/// ended is pruned, and announces the node's stats only once released.
	#[kio::test]
	async fn held_stats_drain_before_they_are_announced() {
		let (release, hold) = tokio::sync::oneshot::channel();
		let mut options = with_stats();
		options.stats_hold = Some(hold);
		let (cluster, driver) = Cluster::new(options).unwrap();
		let check = async {
			let ingress = cluster.origin.clone().with_stats(
				cluster
					.stats
					.tier(Tier::default())
					.session(moq_net::stats::SessionInfo::new(Path::empty())),
			);
			drop(ingress.route("room", moq_net::origin::RouteOptions::default()).unwrap());
			kio::clock::sleep(Duration::from_secs(3)).await;
			let mut report = moq_net::stats::Report::default();
			cluster.stats.report(&mut report, kio::clock::now());
			assert!(report.traffic.is_empty(), "nothing drained the registry while held");

			let path = Path::from_static(".stats/node");
			let consumer = cluster.origin.consume();
			let mut node = consumer.follow(&path, None).unwrap();
			assert!(
				futures::FutureExt::now_or_never(node.available()).is_none(),
				"announced while held"
			);
			release.send(()).unwrap();
			node.available().await.unwrap().unwrap();
		};
		let futures::future::Either::Right(_) = futures::future::select(Box::pin(driver.run()), Box::pin(check)).await
		else {
			panic!("the driver stopped before publishing stats");
		};
	}

	/// Only cluster peers publish under the stats prefix: a client grant of everything
	/// can neither route nor announce there, yet still reads the relay's stats.
	#[kio::test]
	async fn only_peers_publish_under_the_stats_prefix() {
		let (cluster, driver) = Cluster::new(with_stats()).unwrap();
		let options = || moq_net::origin::RouteOptions::default();
		for link in [None, Some(moq_auth::Link::Peer), Some(moq_auth::Link::Upstream)] {
			let peer = link.is_some();
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			grant.link = link;
			let token = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
			let publisher = cluster.publisher(token.granted()).expect("publish grant");
			assert!(publisher.route("room", options()).is_ok());
			for path in [".stats", ".stats/node", ".stats/node/evil"] {
				assert_eq!(
					publisher.route(path, options()).is_ok(),
					peer,
					"route {path}, peer={peer}"
				);
				assert_eq!(
					publisher.claim(path, options()).is_ok(),
					peer,
					"claim {path}, peer={peer}"
				);
			}
			assert!(publisher.route(".statsish", options()).is_ok());
		}

		let grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		let token = auth::Lease::new("/", moq_auth::lease::Consumer::fixed(grant)).unwrap();
		let consumer = cluster.subscriber(token.granted()).expect("subscribe grant").consume();
		let path = Path::from_static(".stats/node");
		let read = async {
			consumer
				.follow(&path, None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap()
		};
		let futures::future::Either::Right(_) = futures::future::select(Box::pin(driver.run()), Box::pin(read)).await
		else {
			panic!("the driver stopped before publishing stats");
		};
	}

	/// With root stats on, a client scoped to a root reads that root's view at
	/// `.stats/node` under it, cannot publish there, and generates no traffic row.
	#[tokio::test(start_paused = true)]
	async fn a_root_reads_its_own_stats() {
		let mut config = crate::stats::Config {
			mode: Some(crate::stats::Mode::Full),
			roots: true,
			..Default::default()
		};
		let direct = config
			.registry
			.track_excluded_egress(".stats".parse().unwrap(), Tier::default());
		let mounted = config
			.registry
			.track_excluded_egress("a/.stats".parse().unwrap(), Tier::default());
		let cluster = Cluster::spawn(Options::default().with_stats(config)).expect("cluster");
		let grant = || moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
		let lease = |root| auth::Lease::new(root, moq_auth::lease::Consumer::fixed(grant())).unwrap();
		let (a, b) = (lease("/a"), lease("/b"));
		let session = |lease: &auth::Lease| {
			cluster.stats.tier(lease.granted().tier.clone()).session(
				moq_net::stats::SessionInfo::new(&lease.granted().label).with_root(lease.granted().root.clone()),
			)
		};
		let (session_a, session_b) = (session(&a), session(&b));

		let options = moq_net::origin::RouteOptions::default;
		let publisher = cluster.publisher(a.granted()).expect("publish grant");
		let _live = publisher
			.route("live", options())
			.expect("a client publishes in its root");
		for path in [".stats", ".stats/node", ".stats/node/evil"] {
			assert!(publisher.route(path, options()).is_err(), "route {path}");
		}

		// Read both mounts so the unregistered one still exercises automatic exclusion.
		for (lease, session) in [(&b, session_b), (&a, session_a)] {
			let consumer = cluster
				.subscriber(lease.granted())
				.expect("subscribe grant")
				.consume()
				.with_stats(session);
			let broadcast = consumer
				.follow(".stats/node", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let stats = moq_stats::Consumer::new(broadcast);
			let mut totals = stats.totals().expect("totals");
			let frame = kio::wait(|waiter| totals.poll_next(waiter)).await.unwrap().unwrap();
			assert_eq!(frame[""].sessions.sessions_started, 1, "only the root's own session");
		}
		assert!(mounted.bytes() > 0);
		assert_eq!(direct.bytes(), 0, "the mount bills the requested path");

		let mut report = moq_net::stats::Report::default();
		cluster.stats.report(&mut report, moq_net::clock::Instant::now());
		assert!(
			report.traffic.iter().all(|row| !row.path.as_str().contains(".stats")),
			"reading root stats generated traffic: {:?}",
			report.traffic
		);
	}

	/// Stats end with the last accepted session of the final drain: an external drain
	/// ahead of it ends nothing, nor does the final one while either still has a session.
	#[tokio::test(start_paused = true)]
	async fn stats_end_once_the_final_drain_has_no_accepted_session() {
		use futures::FutureExt;

		let (trigger, external) = crate::shutdown::Observer::new(Duration::from_secs(600));
		let (final_trigger, peers) = crate::shutdown::Observer::new(Duration::from_secs(600));
		let peers = peers.with_external(&external);
		let options = Options {
			stats: crate::stats::Config {
				mode: Some(crate::stats::Mode::Full),
				node: Some("test".to_string()),
				..Default::default()
			},
			shutdown: Some(peers.clone()),
			..Default::default()
		};
		let cluster = Cluster::spawn(options).expect("cluster");
		let mut follow = cluster.origin.consume().follow(".stats/node/test", None).unwrap();
		let stats = moq_stats::Consumer::new(follow.available().await.unwrap().expect("announced"));
		let mut totals = stats.totals().unwrap();
		let mut ended = async || {
			// Several intervals, so stats still running have ticked.
			kio::clock::sleep(Duration::from_secs(5)).await;
			std::iter::from_fn(|| totals.next().now_or_never()).any(|frame| frame.unwrap().is_none())
		};

		let _link = peers.serve_link();
		trigger.start();
		assert!(!ended().await, "the external drain alone ended the stats");
		let client = external.serve();
		let peer = peers.serve();
		final_trigger.start();
		assert!(!ended().await);
		drop(peer);
		assert!(!ended().await, "a client was still accepted");
		drop(client);
		assert!(ended().await, "the stats outlived the accepted sessions");
	}

	/// The publish task ends once every clone of its producer drops, so it stops when the
	/// last `moq_stats::Producer` clone drops. The cluster must therefore hold the
	/// producer itself: a relay that keeps serving while silently publishing
	/// nothing is exactly the class of failure this rules out.
	///
	/// Asserts the broadcast is still live AFTER a few publish intervals, not
	/// merely that one appeared: the task publishes once before it can notice its
	/// producer is gone, so a first announcement races through either way and
	/// proves nothing.
	#[tokio::test(start_paused = true)]
	async fn stats_publishing_lasts_with_the_cluster() {
		let config = crate::stats::Config {
			mode: Some(crate::stats::Mode::Full),
			node: Some("test".to_string()),
			..Default::default()
		};

		let cluster = Cluster::spawn(Options::default().with_stats(config)).expect("cluster");

		let path = moq_net::Path::from_static(".stats/node/test");
		let consumer = cluster.origin.consume();
		let broadcast = kio::clock::timeout(
			std::time::Duration::from_secs(5),
			consumer.follow(&path, None).unwrap().available(),
		)
		.await
		.expect("stats broadcast announced within 5s")
		.expect("stats broadcast resolves")
		.unwrap();
		assert!(broadcast.info().identity.is_some(), "stats announce under an identity");

		// Several publish intervals (1s each by default) later, the task is still
		// running and its broadcast still announced: a request refuses a front whose
		// route retracted.
		kio::clock::sleep(std::time::Duration::from_millis(2500)).await;
		let still_live = consumer.request(&path, None).await;
		assert!(
			still_live.is_ok(),
			"stats broadcast unannounced after the producer handle was dropped: \
			 the publish task stopped while the cluster kept serving"
		);
		drop(broadcast);
	}

	/// Each wait is drawn across the whole range below a ceiling that doubles to the
	/// cap, so peers that failed together spread out instead of redialing in step.
	#[test]
	fn redial_waits_spread_below_a_doubling_capped_ceiling() {
		use rand::SeedableRng;
		let mut rng = rand::rngs::StdRng::seed_from_u64(0x7265_6469_616c);
		let ceilings = [1, 2, 4, 8, 16, 30, 30].map(std::time::Duration::from_secs);
		let mut redials: Vec<Redial> = (0..1000).map(|_| Redial::default()).collect();
		for ceiling in ceilings {
			let waits: Vec<_> = redials.iter_mut().map(|redial| redial.next(false, &mut rng)).collect();
			assert!(waits.iter().all(|wait| *wait <= ceiling), "a wait passed {ceiling:?}");
			// Uniform over the range: every tenth of it is hit, so none is a lockstep.
			for tenth in 0..10 {
				let (low, high) = (ceiling * tenth / 10, ceiling * (tenth + 1) / 10);
				assert!(
					waits.iter().any(|wait| (low..high).contains(wait)),
					"no wait in {low:?}..{high:?} below {ceiling:?}"
				);
			}
		}
	}

	/// A peer that was reachable redials from the first ceiling, so a flap after a
	/// long outage does not wait out the 30 s the outage grew it to.
	#[test]
	fn redial_resets_after_an_attempt_that_connected() {
		use rand::SeedableRng;
		let mut rng = rand::rngs::StdRng::seed_from_u64(1);
		let mut redial = Redial::default();
		for _ in 0..8 {
			redial.next(false, &mut rng);
		}
		assert_eq!(redial.ceiling, Redial::CAP);
		assert!(redial.next(true, &mut rng) <= Redial::FIRST);
		assert_eq!(redial.ceiling, Redial::FIRST * 2);
	}

	/// `?cost=` is read and stripped (it rides SETUP, not the URL), other
	/// query params survive, and a garbage value is an error rather than a
	/// silent default.
	#[test]
	fn cost_param_is_consumed() {
		let mut url = Url::parse("https://peer.example/?jwt=abc&cost=1").unwrap();
		assert_eq!(take_cost(&mut url).unwrap(), Some(1));
		assert_eq!(url.as_str(), "https://peer.example/?jwt=abc");

		let mut url = Url::parse("https://peer.example/").unwrap();
		assert_eq!(take_cost(&mut url).unwrap(), None);
		assert_eq!(url.as_str(), "https://peer.example/");

		let mut url = Url::parse("https://peer.example/?cost=cheap").unwrap();
		assert!(take_cost(&mut url).is_err());
	}

	#[tokio::test]
	async fn cluster_tier_defaults_to_unprefixed() {
		let cluster = new_cluster(Config::default()).expect("cluster");
		assert_eq!(cluster.cluster_tier(), Tier::default());

		let cluster = new_cluster(Config {
			tier: Some("region/sjc".to_string()),
			..Default::default()
		})
		.expect("cluster");
		assert_eq!(
			cluster.cluster_tier(),
			Tier::new(moq_net::Path::from_static("region/sjc"))
		);

		let quoted = new_cluster(Config {
			tier: Some("region\"".to_string()),
			..Default::default()
		});
		let err = quoted.err().expect("a tier a metrics label would escape is refused");
		assert!(format!("{err:#}").contains("--cluster-tier"), "{err:#}");
	}

	/// Stand-in dial task: never makes progress.
	type Placeholder = Box<dyn FnMut(&kio::Waiter) -> Poll<()>>;

	/// Follows `target`, as a live dial does.
	fn placeholder(target: PeerTarget) -> Placeholder {
		Box::new(move |_| {
			let _ = &target;
			Poll::Pending
		})
	}

	/// Dials nothing: fails the test if the dial map starts a dial.
	fn no_dial(target: PeerTarget) -> Placeholder {
		panic!("must not dial {}", target.borrow().key)
	}

	/// Records each dial the map starts.
	fn recording(dialed: &mut Vec<DialTarget>) -> impl FnMut(PeerTarget) -> Placeholder + '_ {
		|target| {
			dialed.push(target.borrow().clone());
			placeholder(target)
		}
	}

	fn key(peer: &str) -> PeerKey {
		PeerKey::canonicalize(peer)
	}

	/// A token source that holds no token and never changes.
	fn no_token() -> ClusterTokens {
		tokio::sync::watch::Sender::new(None).subscribe()
	}

	/// `target`, which never changes.
	fn fixed(target: &DialTarget) -> PeerTarget {
		tokio::sync::watch::Sender::new(target.clone()).subscribe()
	}

	fn target(peer: &str) -> DialTarget {
		DialTarget {
			key: key(peer),
			url: Url::parse(&format!("https://{peer}/")).expect("test URL"),
			urls: Vec::new(),
			cost: None,
			fingerprint: None,
			lan: false,
			upstream: false,
			priority: Default::default(),
			scope: PeerScope::default(),
			token: None,
		}
	}

	fn desired(peers: &[&str]) -> HashMap<PeerKey, DialTarget> {
		peers.iter().map(|peer| (key(peer), target(peer))).collect()
	}

	/// Seed a dial for `target` under `source`.
	fn seeded(dialed: &mut DialMap<Placeholder>, target: DialTarget, source: DialSource) {
		dialed.upsert(target, source, &mut placeholder);
	}

	/// A peer wanted by both a static seed and the API survives losing either
	/// source: the dial is only torn down once the last source releases it.
	#[test]
	fn multi_source_peer_survives_until_last_release() {
		let mut dialed = DialMap::new(None);
		// Seeded first, then also appears in the API list.
		seeded(&mut dialed, target("both:4443"), DialSource::Static);
		dialed.reconcile(DialSource::Api, &desired(&["both:4443"]), &mut no_dial);

		// Dropped from the API list -> still wanted by the seed.
		dialed.reconcile(DialSource::Api, &HashMap::new(), &mut no_dial);
		assert!(dialed.contains(&key("both:4443")), "the seed still wants it");
		assert_eq!(dialed.tasks.len(), 1);

		dialed.release(&key("both:4443"), DialSource::Static, &mut no_dial);
		assert!(!dialed.contains(&key("both:4443")));
		assert!(dialed.tasks.is_empty(), "the abandoned dial is cancelled");
	}

	/// A second source for an already-dialed peer merges onto the existing entry
	/// rather than opening a second dial.
	#[test]
	fn upsert_merges_redundant_dial() {
		let mut dialed = DialMap::new(None);
		seeded(&mut dialed, target("p:4443"), DialSource::Static);
		dialed.upsert(target("p:4443"), DialSource::Api, &mut no_dial);
		assert_eq!(dialed.tasks.len(), 1);

		// Dropping the API source leaves the static source holding the dial.
		dialed.reconcile(DialSource::Api, &HashMap::new(), &mut no_dial);
		assert!(dialed.contains(&key("p:4443")), "static source still holds the dial");
	}

	/// API reconciliation drops API dials missing from the desired set, dials the
	/// newly desired ones, and never touches Static dials (even when they're absent
	/// from the API list).
	#[test]
	fn reconcile_api_adds_and_removes_only_api() {
		let mut dialed = DialMap::new(None);
		seeded(&mut dialed, target("static:4443"), DialSource::Static);
		seeded(&mut dialed, target("api-keep:4443"), DialSource::Api);
		seeded(&mut dialed, target("api-drop:4443"), DialSource::Api);

		// Desired: keep one existing API peer, drop the other, add a new one.
		// The static peer is not in the list but must survive.
		let mut added = Vec::new();
		dialed.reconcile(
			DialSource::Api,
			&desired(&["api-keep:4443", "api-new:4443"]),
			&mut recording(&mut added),
		);

		let added: Vec<_> = added.into_iter().map(|target| target.key).collect();
		assert_eq!(added, [key("api-new:4443")]);
		assert!(dialed.contains(&key("api-keep:4443")));
		assert!(
			!dialed.contains(&key("api-drop:4443")),
			"dropped API peer must be removed"
		);
		assert!(
			dialed.contains(&key("static:4443")),
			"static peer must survive reconcile"
		);
		assert_eq!(dialed.tasks.len(), 3, "the dropped dial is cancelled");
	}

	/// A peer already dialed via another source is not dialed again, so the API
	/// reconcile can't open a duplicate connection.
	#[test]
	fn reconcile_api_dedupes_against_other_sources() {
		let mut dialed = DialMap::new(None);
		seeded(&mut dialed, target("shared:4443"), DialSource::Static);

		dialed.reconcile(DialSource::Api, &desired(&["shared:4443"]), &mut no_dial);
		assert!(dialed.contains(&key("shared:4443")));
	}

	/// A secondary source can update its target without disturbing the source that
	/// opened the session. If the active source disappears, the live dial follows its latest
	/// fallback configuration.
	#[test]
	fn inactive_source_update_applies_on_takeover() {
		let mut dialed = DialMap::new(None);
		let seed = DialTarget::parse("https://peer.example/?cost=1").unwrap();
		let api = DialTarget::parse("https://peer.example/?cost=3").unwrap();
		seeded(&mut dialed, seed.clone(), DialSource::Static);
		let live = dialed.entries[&seed.key].target.subscribe();

		let desired = [(api.key.clone(), api.clone())].into_iter().collect();
		dialed.reconcile(DialSource::Api, &desired, &mut no_dial);
		assert!(*live.borrow() == seed, "an inactive source changed the dial");

		dialed.release(&seed.key, DialSource::Static, &mut no_dial);
		assert!(*live.borrow() == api);
		assert_eq!(dialed.tasks.len(), 1);
	}

	/// If the fallback source requests the same target, ownership transfers without
	/// interrupting the healthy session.
	#[test]
	fn identical_fallback_takeover_keeps_task() {
		let mut dialed = DialMap::new(None);
		let target = DialTarget::parse("https://peer.example/?cost=1").unwrap();
		seeded(&mut dialed, target.clone(), DialSource::Static);
		let task = dialed.entries[&target.key].task;

		let desired = [(target.key.clone(), target.clone())].into_iter().collect();
		dialed.reconcile(DialSource::Api, &desired, &mut no_dial);
		dialed.release(&target.key, DialSource::Static, &mut no_dial);

		let entry = dialed.entries.get(&target.key).expect("current dial");
		assert_eq!(entry.task, task, "healthy dial must be preserved");
		assert_eq!(entry.active, DialSource::Api);
		assert!(entry.sources.get(entry.active) == Some(&target));
		assert_eq!(dialed.tasks.len(), 1);
	}

	/// Replacing `old` with `new` through the API redials exactly once and cancels
	/// the old dial.
	fn assert_api_replaces(old: DialTarget, new: DialTarget) {
		assert_eq!(old.key, new.key);
		let mut dialed = DialMap::new(None);
		seeded(&mut dialed, old.clone(), DialSource::Api);
		let old_task = dialed.entries[&old.key].task;

		let desired = [(new.key.clone(), new.clone())].into_iter().collect();
		let mut spawned = Vec::new();
		dialed.reconcile(DialSource::Api, &desired, &mut recording(&mut spawned));

		assert!(dialed.tasks.remove(old_task).is_none(), "old dial must be cancelled");
		assert_eq!(dialed.tasks.len(), 1);
		assert_eq!(spawned.len(), 1);
		assert!(spawned[0] == new);
	}

	/// An API update to what the peer may exchange replaces the live task, which has rights it
	/// just lost.
	#[test]
	fn reconcile_api_replaces_a_changed_scope() {
		let old = DialTarget::parse("https://peer.example/").unwrap();
		let less = Peer::new("https://peer.example/").with_import(moq_net::Prefixes::new());
		assert_api_replaces(old, DialTarget::from_peer(&less).unwrap());
	}

	/// The live task follows any other update, and one that gave up is dialed again.
	#[test]
	fn reconcile_api_reprices_the_live_dial() {
		let mut dialed = DialMap::new(None);
		let [first, second, third] =
			[1, 2, 3].map(|cost| DialTarget::parse(&format!("https://peer.example/?cost={cost}")).unwrap());
		let mut live = None;
		dialed.upsert(first.clone(), DialSource::Api, &mut |target| {
			live = Some(target.clone());
			placeholder(target)
		});
		let task = dialed.entries[&first.key].task;
		dialed.upsert(second.clone(), DialSource::Api, &mut no_dial);
		assert_eq!(dialed.entries[&first.key].task, task);
		assert!(*live.take().unwrap().borrow() == second);

		drop(dialed.tasks.remove(task));
		let mut spawned = Vec::new();
		dialed.upsert(third.clone(), DialSource::Api, &mut recording(&mut spawned));
		assert!(spawned == [third]);
	}

	/// An identical API render keeps the live task, avoiding connection churn.
	#[test]
	fn reconcile_api_identical_target_is_noop() {
		let mut dialed = DialMap::new(None);
		let target = DialTarget::parse("https://peer.example/?cost=2&jwt=secret").unwrap();
		seeded(&mut dialed, target.clone(), DialSource::Api);
		let task = dialed.entries[&target.key].task;
		let desired = [(target.key.clone(), target.clone())].into_iter().collect();

		dialed.reconcile(DialSource::Api, &desired, &mut no_dial);
		assert_eq!(dialed.entries[&target.key].task, task, "live dial must be preserved");
		assert_eq!(dialed.tasks.len(), 1);
	}

	/// A token-only API update keeps the live dial and hands it the new token, which
	/// it renews on its running session instead of redialing.
	#[test]
	fn reconcile_api_renews_a_rotated_token_in_place() {
		let mut dialed: DialMap<Placeholder> = DialMap::new(None);
		let mut tokens = Vec::new();
		let old = DialTarget::parse("https://peer.example/?jwt=old").unwrap();
		dialed.upsert(old.clone(), DialSource::Api, &mut |target| {
			tokens.push(target.clone());
			placeholder(target)
		});
		let task = dialed.entries[&old.key].task;

		let new = DialTarget::parse("https://peer.example/?jwt=new").unwrap();
		assert!(old.same_dial(&new) && old != new);
		dialed.reconcile(
			DialSource::Api,
			&[(new.key.clone(), new)].into_iter().collect(),
			&mut no_dial,
		);
		assert_eq!(dialed.entries[&old.key].task, task, "the live dial is kept");
		let [token] = &mut tokens[..] else {
			panic!("one dial");
		};
		assert!(token.has_changed().unwrap());
		assert_eq!(token.borrow_and_update().token.as_deref(), Some("new"));
	}

	/// Falling back to another source whose target differs only in its token keeps
	/// the live dial too.
	#[test]
	fn release_to_a_token_only_fallback_keeps_the_dial() {
		let mut dialed: DialMap<Placeholder> = DialMap::new(None);
		let seed = DialTarget::parse("https://peer.example/?jwt=seed").unwrap();
		let api = DialTarget::parse("https://peer.example/?jwt=api").unwrap();
		let mut tokens = Vec::new();
		dialed.upsert(api.clone(), DialSource::Api, &mut |target| {
			tokens.push(target.clone());
			placeholder(target)
		});
		seeded(&mut dialed, seed.clone(), DialSource::Static);
		let task = dialed.entries[&api.key].task;

		dialed.release(&api.key, DialSource::Api, &mut no_dial);
		assert_eq!(dialed.entries[&api.key].task, task, "the live dial is kept");
		assert_eq!(tokens[0].borrow().token.as_deref(), Some("seed"));
	}

	/// A malformed replacement is rejected before reconciliation, so it cannot
	/// tear down or reconfigure the last-known-good dial set.
	#[test]
	fn malformed_peer_list_preserves_current_dial() {
		let commands = DialCommands::default();
		Cluster::apply_peer_list(vec![Peer::new("https://peer.example/?cost=invalid")], &commands);
		assert!(commands.is_empty(), "an invalid list must not reach the dial map");

		Cluster::apply_peer_list(vec![Peer::new("https://peer.example/?cost=1")], &commands);
		assert_eq!(commands.len(), 1, "a valid list is queued");
	}

	/// The same identity cannot appear twice with different SETUP inputs because
	/// input ordering must not choose which configuration wins.
	#[test]
	fn peer_list_rejects_conflicting_duplicate() {
		let Err(err) = parse_peer_list(vec![
			Peer::new("https://peer.example/?cost=1"),
			Peer::new("https://peer.example/?cost=2"),
		]) else {
			panic!("conflicting duplicate must fail");
		};
		assert!(format!("{err:#}").contains("conflicting configurations"));
	}

	/// The peer-list wire format is a JSON array of bare URL strings and/or
	/// objects, parsed by the same type static config uses.
	#[test]
	fn peer_list_parses_as_string_array() {
		let body = r#"["a.pop.example", "b.pop.example:4443"]"#;
		let list: Vec<Peer> = serde_json::from_str(body).expect("parse peer list");
		assert_eq!(list, vec![Peer::new("a.pop.example"), Peer::new("b.pop.example:4443")]);
	}

	/// A bare URL keeps working, and an equivalent object normalizes to the same
	/// dial target, so the two forms dedupe instead of conflicting.
	#[test]
	fn peer_object_form_matches_bare_url() {
		let from_url = DialTarget::from_peer(&Peer::new("https://peer.example/?cost=2")).unwrap();
		let object: Peer =
			serde_json::from_str(r#"{"url": "https://peer.example/", "cost": 2}"#).expect("parse object peer");
		let from_object = DialTarget::from_peer(&object).unwrap();
		assert_eq!(from_url, from_object);

		let desired =
			parse_peer_list(vec![Peer::new("https://peer.example/?cost=2"), object]).expect("equivalent forms dedupe");
		assert_eq!(desired.len(), 1);
		assert_eq!(desired.values().next().expect("one peer"), &from_url);
	}

	/// An object `token` and an inline `?jwt=` are the same per-peer credential,
	/// which the identity and the dial URL both drop.
	#[test]
	fn peer_object_token_matches_inline_credential() {
		let inline = DialTarget::from_peer(&Peer::new("https://peer.example/?jwt=secret")).unwrap();
		let object: Peer =
			serde_json::from_str(r#"{"url": "https://peer.example/", "token": "secret"}"#).expect("parse object peer");
		let from_object = DialTarget::from_peer(&object).unwrap();
		assert_eq!(inline, from_object);
		assert_eq!(inline.key, key("https://peer.example/"));
		assert_eq!(inline.token.as_deref(), Some("secret"));
		assert_eq!(
			inline.url.query(),
			None,
			"the dial presents it through its tokens, not its URL"
		);
	}

	/// `upstream` is object-only policy: it round-trips, reaches the dial target,
	/// and flipping it is a different configuration, so the API redials.
	#[test]
	fn peer_object_upstream() {
		let object: Peer =
			serde_json::from_str(r#"{"url": "https://core.example/", "upstream": true}"#).expect("parse upstream peer");
		assert_eq!(object, Peer::new("https://core.example/").with_upstream(true));
		assert_eq!(
			serde_json::to_string(&object).unwrap(),
			r#"{"url":"https://core.example/","upstream":true}"#
		);
		let upstream = DialTarget::from_peer(&object).unwrap();
		assert!(upstream.upstream);
		let plain = DialTarget::from_peer(&Peer::new("https://core.example/")).unwrap();
		assert_eq!(upstream.key, plain.key);
		assert_ne!(upstream, plain);
		assert_eq!(
			serde_json::to_string(&Peer::new("https://core.example/")).unwrap(),
			r#""https://core.example/""#
		);
	}

	/// A peer's priority and scope round-trip through the object form, reach the dial
	/// target, and change the dial, not just its credential.
	#[test]
	fn peer_object_priority_and_scope() {
		let json = r#"{"url":"https://cdn.example/","upstream":true,"priority":-1,"root":"tenant-a","mounts":{"shared":"global/shared"},"import":["live"],"export":["cams"],"dial":["svc"],"accept":["rpc"]}"#;
		let object: Peer = serde_json::from_str(json).expect("parse scoped peer");
		let prefixes =
			|prefix: &str| -> moq_net::Prefixes { [prefix.parse::<moq_net::Prefix>().unwrap()].into_iter().collect() };
		let built = Peer::new("https://cdn.example/")
			.with_upstream(true)
			.with_priority(-1)
			.with_root("tenant-a")
			.with_mount("shared", "global/shared")
			.with_import(prefixes("live"))
			.with_export(prefixes("cams"))
			.with_dial(prefixes("svc"))
			.with_accept(prefixes("rpc"));
		assert_eq!(object, built);
		assert_eq!(
			(object.dial(), object.accept()),
			(Some(&prefixes("svc")), Some(&prefixes("rpc")))
		);
		assert_eq!(serde_json::to_string(&object).unwrap(), json);

		let scoped = DialTarget::from_peer(&object).unwrap();
		assert_eq!(scoped.priority, origin::Priority::new(-1));
		let granted = scoped.granted().unwrap();
		assert_eq!(granted.root, Path::new("tenant-a").unwrap());
		assert_eq!(granted.link, Some(moq_auth::Link::Upstream));
		let plain = DialTarget::from_peer(&Peer::new("https://cdn.example/").with_upstream(true)).unwrap();
		assert!(!scoped.same_dial(&plain), "a scope change redials");
		assert!(
			!DialTarget::from_peer(&Peer::new("https://cdn.example/").with_priority(1))
				.unwrap()
				.same_dial(&DialTarget::from_peer(&Peer::new("https://cdn.example/")).unwrap()),
			"a priority change redials"
		);
	}

	/// A scope that names an invalid path, or exchanges nothing, is refused when the list
	/// parses; one only the origin refuses, such as overlapping mounts, when the cluster is built.
	#[test]
	fn peer_scope_refusals() {
		let parse = |json: &str| DialTarget::from_peer(&serde_json::from_str::<Peer>(json).unwrap());
		let err = parse(r#"{"url":"https://cdn.example/","root":"a//b"}"#).unwrap_err();
		assert!(format!("{err:#}").contains("empty segment"), "{err:#}");
		let err = parse(r#"{"url":"https://cdn.example/","import":[],"export":[]}"#).unwrap_err();
		assert!(format!("{err:#}").contains("nothing"), "{err:#}");
		parse(r#"{"url":"https://cdn.example/","import":[]}"#).expect("an export-only link");

		let tunnels = r#"{"url":"https://cdn.example/","import":[],"export":[],"accept":["svc"]}"#;
		parse(tunnels).expect("a link for tunnels alone");
		// A list from `api.url` may be shared with relays that do carry them, but this relay's own
		// configuration is not.
		for (kixel, taken) in [(false, false), (true, true)] {
			let mut options = Options::new(Config {
				connect: vec![serde_json::from_str(tunnels).unwrap()],
				..Default::default()
			});
			options.kixel.enabled = kixel;
			let err = Cluster::new(options).err().map(|err| format!("{err:#}"));
			assert_eq!(err.is_none(), taken, "{err:?}");
			assert!(err.is_none_or(|err| err.contains("--kixel")));
		}

		let config = Config {
			connect: vec![
				Peer::new("https://cdn.example/")
					.with_mount("a", "b")
					.with_mount("a/c", "d"),
			],
			..Default::default()
		};
		let err = Cluster::new(Options::new(config))
			.err()
			.expect("overlapping mounts are refused");
		assert!(format!("{err:#}").contains("cdn.example"), "{err:#}");
	}

	/// Object policy and URL params each get one home. Setting both is rejected
	/// rather than given a precedence a migration could silently get wrong.
	#[test]
	fn peer_mixed_policy_is_rejected() {
		let cost_mix: Peer =
			serde_json::from_str(r#"{"url": "https://peer.example/?cost=1", "cost": 1}"#).expect("parse mixed peer");
		assert!(DialTarget::from_peer(&cost_mix).is_err());

		let token_mix: Peer = serde_json::from_str(r#"{"url": "https://peer.example/?jwt=secret", "token": "secret"}"#)
			.expect("parse mixed peer");
		assert!(DialTarget::from_peer(&token_mix).is_err());
	}

	/// Unknown object fields reject the entry, so a typo keeps the last-good
	/// topology instead of dialing with a silently dropped policy. The error
	/// names the field rather than a generic shape mismatch.
	#[test]
	fn peer_unknown_field_is_rejected() {
		let err = serde_json::from_str::<Vec<Peer>>(r#"[{"url": "https://peer.example/", "cosst": 1}]"#)
			.expect_err("unknown field must fail");
		assert!(err.to_string().contains("cosst"), "error must name the field: {err}");

		#[derive(Debug, serde::Deserialize)]
		struct Doc {
			#[expect(dead_code, reason = "the test only checks that deserializing fails")]
			connect: Vec<Peer>,
		}
		let err = toml::from_str::<Doc>("connect = [{ url = \"https://peer.example/\", cost = \"cheap\" }]")
			.expect_err("wrong type must fail");
		assert!(err.to_string().contains("cost"), "error must name the field: {err}");
	}

	/// `Config::load` traces the whole resolved config, so `Peer` redacts its
	/// credential from `Debug` instead of printing it into logs.
	#[test]
	fn peer_debug_redacts_token() {
		for peer in [
			Peer::new("https://peer.example/").with_cost(2).with_token("secret"),
			Peer::new("https://user:secret@peer.example/?jwt=secret#secret"),
			Peer::new("https://peer.example:bad/?jwt=secret"),
		] {
			let debug = format!("{peer:?}");
			assert!(!debug.contains("secret"), "Debug must not leak the credential: {debug}");
			if peer_url(peer.url()).is_ok() {
				assert!(
					debug.contains("https://peer.example/"),
					"Debug keeps the address: {debug}"
				);
			}
		}
	}

	/// Static `--cluster-connect` entries get the same all-or-nothing
	/// validation as `--cluster-api-url` lists: a repeated identity with
	/// conflicting policy fails construction instead of silently keeping the
	/// first entry, while equivalent entries dedupe.
	#[tokio::test]
	async fn static_conflicting_peers_fail_at_construction() {
		let conflicting = Config {
			connect: vec![
				Peer::new("https://peer.example/?cost=1"),
				Peer::new("https://peer.example/?cost=2"),
			],
			..Default::default()
		};
		let Err(err) = new_cluster(conflicting) else {
			panic!("conflicting static peers must fail");
		};
		assert!(
			format!("{err:#}").contains("conflicting configurations"),
			"refusal must say so: {err:#}"
		);

		let equivalent = Config {
			connect: vec![
				Peer::new("https://peer.example/?cost=2"),
				serde_json::from_str(r#"{"url": "https://peer.example/", "cost": 2}"#).expect("parse object peer"),
			],
			..Default::default()
		};
		new_cluster(equivalent).expect("equivalent static peers dedupe");
	}

	fn test_mesh() -> (Mesh, DialCommands) {
		let commands = DialCommands::default();
		let cluster = new_cluster(Config::default()).expect("cluster");
		let mesh = Mesh {
			peers: cluster.shared.dialers.peers.consume().into(),
			cluster,
			token: tokio::sync::watch::Sender::new(None).subscribe(),
			dialed: DialMap::new(None),
			sources: kio::Tasks::new(),
			commands: commands.clone(),
		};
		(mesh, commands)
	}

	/// A peer source feeds the dial set through the mesh's queue, on the mesh's own
	/// poll, and a source failing ends the mesh with its error.
	#[tokio::test]
	async fn mesh_dials_what_a_source_queues_and_fails_with_it() {
		let (mut mesh, commands) = test_mesh();
		let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
		mesh.sources.push(Child::new("test source", async move {
			Cluster::apply_peer_list(vec![Peer::new("https://peer.example/")], &commands);
			let _ = stopped.await;
			anyhow::bail!("source stopped")
		}));

		let waiter = kio::Waiter::noop();
		assert!(mesh.poll(&waiter).is_pending());
		assert!(
			mesh.dialed.contains(&key("https://peer.example/")),
			"the queued peer is dialed"
		);
		assert_eq!(mesh.dialed.tasks.len(), 1);

		drop(stop);
		let Poll::Ready(Err(err)) = mesh.poll(&waiter) else {
			panic!("a failed source must end the mesh");
		};
		assert_eq!(err.to_string(), "source stopped");
	}

	/// `/nodes` lists a peer from the moment it is configured, keeps its connect
	/// history when a new cost or credential replaces its dial, and forgets it only
	/// once the peer leaves the dial set.
	#[tokio::test]
	async fn mesh_keeps_peer_history_until_the_peer_is_removed() {
		let (mut mesh, commands) = test_mesh();
		let api = |peer: &str| {
			let target = DialTarget::parse(peer).unwrap();
			DialCommand::Api(HashMap::from([(target.key.clone(), target)]))
		};
		let mut peers = mesh.cluster.peers();
		let logs = crate::connection::logs::Logs::default();
		let _capture = logs.capture();
		mesh.apply(api("https://peer.example/?cost=1"));
		let snapshot = peers.changed().await.unwrap();
		assert_eq!(snapshot.peers.len(), 1, "listed before its first attempt");
		assert!(snapshot.peers[0].last_connected.is_none());

		// Stand in for the dial task's own session, which these unpolled tasks never open.
		let session = mesh.cluster.shared.nodes.dial(&key("https://peer.example/"));
		session.observe(
			0,
			&moq_tokio::connection::Observation::connected(moq_tokio::Transport::Quic, moq_net::Version::ALL[0]),
		);
		drop(session);

		mesh.apply(api("https://peer.example/?cost=2"));
		assert_eq!(mesh.dialed.tasks.len(), 1, "the cost change replaced the dial");
		assert!(
			peers.changed().await.unwrap().peers[0].last_connected.is_some(),
			"a replaced dial keeps its history"
		);

		Cluster::apply_peer_list(
			vec![
				Peer::new("https://new.example"),
				Peer::new("https://peer.example//.cluster/private"),
			],
			&commands,
		);
		assert!(commands.is_empty());
		assert!(peers.changed().now_or_never().is_none());
		assert_eq!(peers.snapshot().peers[0].url, "https://peer.example/");
		assert!(logs.text().contains("invalid cluster.api.url peer list"));
		assert!(!logs.text().contains("private"));
		mesh.apply(DialCommand::Api(HashMap::new()));
		assert!(
			peers.changed().await.unwrap().peers.is_empty(),
			"a removed peer takes its history"
		);
	}

	/// Once the relay drains, no source change replaces, releases, or adds a dial, so
	/// each link's own task finishes its drain.
	#[tokio::test]
	async fn mesh_freezes_its_dials_once_the_relay_drains() {
		let (trigger, shutdown) = crate::shutdown::Observer::new(Duration::from_secs(10));
		let mut options = Options::new(Config::default());
		options.shutdown = Some(shutdown);
		let cluster = Cluster::spawn(options).expect("cluster");
		let mut mesh = Mesh {
			peers: cluster.shared.dialers.peers.consume().into(),
			cluster,
			token: tokio::sync::watch::Sender::new(None).subscribe(),
			dialed: DialMap::new(None),
			sources: kio::Tasks::new(),
			commands: DialCommands::default(),
		};
		let api = |peers: &[&str]| {
			DialCommand::Api(
				peers
					.iter()
					.map(|peer| {
						let target = DialTarget::parse(peer).unwrap();
						(target.key.clone(), target)
					})
					.collect(),
			)
		};
		mesh.apply(api(&["https://a.example/?cost=1", "https://b.example/"]));
		let task = mesh.dialed.entries[&key("https://a.example/")].task;

		trigger.start();
		mesh.apply(api(&["https://a.example/?cost=2", "https://c.example/"]));
		assert_eq!(
			mesh.dialed.entries[&key("https://a.example/")].task,
			task,
			"a changed target must not replace a draining dial"
		);
		assert!(
			mesh.dialed.contains(&key("https://b.example/")),
			"a removed peer must keep draining"
		);
		assert!(
			!mesh.dialed.contains(&key("https://c.example/")),
			"a draining relay dials nothing new"
		);
		assert_eq!(mesh.dialed.tasks.len(), 2);
	}

	/// A dial task's panic ends the mesh with it, rather than unwinding the task
	/// polling the mesh.
	#[tokio::test]
	async fn mesh_reports_a_dial_panic() {
		let (mut mesh, _commands) = test_mesh();
		mesh.dialed
			.tasks
			.insert(Child::new("cluster dial", async { panic!("injected") }));

		let Poll::Ready(Err(err)) = mesh.poll(&kio::Waiter::noop()) else {
			panic!("a dial panic must end the mesh");
		};
		assert_eq!(err.to_string(), "cluster dial panicked: injected");
	}

	/// With every source finished and no dial left, the mesh has nothing to run.
	#[tokio::test]
	async fn mesh_finishes_once_nothing_is_left() {
		let (mut mesh, _commands) = test_mesh();
		mesh.sources.push(Child::new("test source", async { Ok(()) }));
		assert!(matches!(mesh.poll(&kio::Waiter::noop()), Poll::Ready(Ok(()))));
	}

	/// A cluster given no cache governs its pool toward a memory target, as the relay
	/// binary does, so an embedder's publishers cannot grow it without bound; the
	/// unbounded pool is an explicit opt-out.
	#[tokio::test(start_paused = true)]
	async fn default_cache_is_governed() {
		/// The origin pool's byte target once the driver has run its first turns.
		async fn capacity(options: Options) -> Option<u64> {
			let (cluster, driver) = Cluster::new(options).expect("cluster");
			tokio::spawn(driver.run());
			for _ in 0..16 {
				tokio::task::yield_now().await;
			}
			cluster.origin.config().pool.capacity()
		}

		assert!(
			capacity(Options::default()).await.is_some(),
			"the default pool is unbounded"
		);
		assert_eq!(
			capacity(Options::default().with_cache(crate::cache::Cache::unbounded())).await,
			None
		);
	}

	/// Cache settings land on the one origin serving and stats share. A handle
	/// cloned at construction stays on that origin.
	#[tokio::test(start_paused = true)]
	async fn constructed_origin_keeps_cache_and_handles() {
		let duration = Duration::from_secs(5);
		let cache = crate::cache::Config {
			duration: Some(duration.into()),
			..Default::default()
		};
		let cache = cache.init().expect("cache");
		let pool = cache.pool.clone();

		let cluster = Cluster::spawn(Options::new(Config::default()).with_cache(cache).with_stats(
			crate::stats::Config {
				mode: Some(crate::stats::Mode::Full),
				node: Some("test".to_string()),
				..Default::default()
			},
		))
		.expect("cluster");

		let origin = cluster.origin.clone();
		assert_eq!(origin.config().pool.expiry(), Some(duration));
		#[expect(deprecated, reason = "The relay must leave the legacy freshness ceiling unset")]
		let ceiling = origin.config().cache_duration;
		assert_eq!(ceiling, None);

		let broadcast = origin
			.route("cam", moq_net::origin::RouteOptions::default())
			.expect("create");
		let age = Duration::from_secs(60);
		let info = timed().with_max_age(age);
		let track = broadcast.broadcast().create_track("data", info.clone()).expect("track");
		let upstream = track.requests();
		let mut subscriber =
			track.subscribe(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]));
		let first = || Frame::new(moq_net::Timestamp::ZERO, b"hello");
		track.append_group(first()).unwrap().finish().unwrap();
		let mut reader = subscriber.recv_group().await.unwrap().unwrap();
		assert_eq!(track.info().max_age, Some(age));
		assert!(pool.used() > 0, "writes charge the constructed cache pool");
		track
			.append_group(Frame::new(moq_net::Timestamp::from_millis(1).unwrap(), b"next"))
			.unwrap()
			.finish()
			.unwrap();
		// Date the last access, then sweep past the idle window while the group is fresh.
		let now = moq_net::clock::Instant::now();
		pool.poll(now, &kio::Waiter::noop());
		pool.poll(now.saturating_add(duration * 2), &kio::Waiter::noop());
		let mut read = Box::pin(reader.read_frame());
		let initial = (&mut read).now_or_never();
		assert!(initial.is_none(), "expected a flight, got {initial:?}");
		let fill = upstream.requested_fill().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(fill.start().group, 0);
		let mut refill = fill.accept(0, info).unwrap().unwrap();
		refill.write_frame(first()).unwrap();
		refill.finish().unwrap();
		assert_eq!(&read.await.unwrap().unwrap().payload[..], b"hello");

		let consumer = cluster.origin.consume();
		kio::clock::timeout(Duration::from_secs(2), consumer.request("cam", None))
			.await
			.expect("broadcast resolves")
			.expect("broadcast present");

		let stats_path = moq_net::Path::from_static(".stats/node/test");
		kio::clock::timeout(
			Duration::from_secs(5),
			consumer.follow(&stats_path, None).unwrap().available(),
		)
		.await
		.expect("stats announced")
		.expect("stats present")
		.unwrap();
	}

	/// A link costs at least 1, so a static peer priced at 0 stops startup, in the
	/// URL or the object form.
	#[test]
	fn zero_cost_peer_errors() {
		for peer in [
			Peer::new("https://peer.example/?cost=0"),
			Peer::new("https://peer.example/").with_cost(0),
		] {
			let config = Config {
				connect: vec![peer.clone()],
				..Default::default()
			};
			assert!(new_cluster(config).is_err(), "{peer:?} was accepted");
		}
	}

	#[tokio::test]
	async fn cluster_standby_reaches_the_shared_origin() {
		assert!(!new_cluster(Config::default()).unwrap().origin.config().standby);
		let config = Config {
			standby: true,
			..Default::default()
		};
		assert!(new_cluster(config).unwrap().origin.config().standby);
	}

	#[tokio::test]
	async fn cluster_hop_limit_reaches_the_shared_origin() {
		assert_eq!(
			new_cluster(Config::default()).unwrap().origin.config().max_hops.get(),
			32
		);
		for cap in [1, 6, 32] {
			let cluster = new_cluster(Config {
				max_hops: Some(cap),
				..Default::default()
			})
			.unwrap();
			assert_eq!(cluster.origin.config().max_hops.get(), cap);
		}
		for cap in [0, 33, usize::MAX] {
			let err = new_cluster(Config {
				max_hops: Some(cap),
				..Default::default()
			})
			.err()
			.unwrap();
			assert!(err.to_string().contains("--cluster-max-hops"), "{err}");
		}
	}

	/// Static config accepts the object form beside bare URLs, through the same
	/// type the connect API parses.
	#[test]
	fn cluster_connect_object_form_round_trip() {
		let toml = "[cluster]\nconnect = [\"https://a.example/?cost=1\", { url = \"https://b.example/\", cost = 2, token = \"secret\", upstream = true }]\n";
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("cluster-connect-object-toml.toml");
		std::fs::write(&path, toml).unwrap();

		let args = vec![std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
		let config = RelayConfig::parse(args).expect("config load");
		assert_eq!(
			config.cluster.connect,
			vec![
				Peer::new("https://a.example/?cost=1"),
				Peer::new("https://b.example/")
					.with_cost(2)
					.with_token("secret")
					.with_upstream(true),
			]
		);
		// The object normalizes exactly like its URL spellings.
		let desired = parse_peer_list(config.cluster.connect).expect("static peers parse");
		assert_eq!(desired.len(), 2);
	}

	/// A peer object still setting the removed `egress` field is refused, not
	/// silently ignored.
	#[test]
	fn peer_egress_field_is_refused() {
		let err = serde_json::from_str::<Peer>(r#"{"url": "https://peer.example/", "cost": 2, "egress": 2}"#)
			.expect_err("egress is no longer a field");
		assert!(err.to_string().contains("egress"), "error must name the field: {err}");
	}

	/// `--cluster-connect` accepts a full URL verbatim (preserving its `?jwt=`)
	/// and falls back to wrapping a bare host / `host:port` in `https://.../`.
	#[test]
	fn peer_url_full_url_and_legacy_host() {
		// Full URL used verbatim, including its jwt query.
		assert_eq!(
			peer_url("https://cdn.example.com/?jwt=abc").unwrap().as_str(),
			"https://cdn.example.com/?jwt=abc"
		);
		// Bare host (legacy) wrapped in https://.../.
		assert_eq!(
			peer_url("cdn.example.com").unwrap().as_str(),
			"https://cdn.example.com/"
		);
		// `host:port` (legacy) is NOT mis-parsed as scheme `host`.
		assert_eq!(peer_url("localhost:4443").unwrap().as_str(), "https://localhost:4443/");

		assert!(is_legacy_peer("cdn.example.com"));
		assert!(is_legacy_peer("localhost:4443"));
		assert!(!is_legacy_peer("https://cdn.example.com/?jwt=abc"));
	}

	/// A bare `--cluster-connect` host still parses so the process can name what
	/// replaced it, but it configures nothing and must stop a run.
	#[test]
	fn released_cluster_spellings_are_reported_not_applied() {
		let config = Config {
			connect: vec![Peer::new("root.example.com:4443")],
			..Default::default()
		};
		let reported = config.deprecated().to_string();
		assert!(
			reported.contains("a full URL like https://host/?jwt=TOKEN"),
			"{reported}"
		);
		assert!(new_cluster(config).is_err());
	}

	/// A malformed URL may contain a credential, so parse errors must not echo the
	/// raw input into logs.
	#[test]
	fn peer_url_error_redacts_inline_credential() {
		let err = peer_url("https://peer.example:bad/?jwt=top-secret").unwrap_err();
		assert!(!format!("{err:#}").contains("top-secret"));
	}

	/// Spellings of one relay that differ in query, userinfo, or slashes share one
	/// dial, and this relay's own node is never dialed, whichever source names it.
	#[test]
	fn one_relay_one_dial_and_never_itself() {
		let mut dialed = DialMap::new(Some(key("https://self.example/")));
		seeded(
			&mut dialed,
			DialTarget::parse("https://user:pw@host:4443//?jwt=abc").unwrap(),
			DialSource::Static,
		);
		dialed.reconcile(DialSource::Api, &desired(&["host:4443"]), &mut no_dial);
		assert!(dialed.contains(&key("host:4443")));
		assert_eq!(dialed.tasks.len(), 1);

		let own = DialTarget::parse("https://SELF.example:443/?jwt=x").unwrap();
		dialed.upsert(own, DialSource::Static, &mut no_dial);
		dialed.reconcile(DialSource::Api, &desired(&["host:4443", "self.example"]), &mut no_dial);
		assert!(!dialed.contains(&key("self.example")));
		assert_eq!(dialed.tasks.len(), 1);
	}

	/// A `cluster.connect` list shared by every node names this one too; the mesh
	/// dials the others and never itself.
	#[tokio::test]
	async fn static_peers_skip_this_relays_own_node() {
		let config = Config {
			connect: vec![
				Peer::new("https://a.example/"),
				Peer::new("https://b.example:443//?jwt=x"),
			],
			node: Some("https://B.example".to_string()),
			..Default::default()
		};
		let cluster = new_cluster(config).expect("cluster");
		let mesh = cluster
			.mesh(Work {
				shared_client: None,
				node: Some("https://B.example".to_string()),
				token: ClusterToken::default(),
				rotation: None,
				http: None,
				discovery: None,
			})
			.expect("mesh");
		assert!(mesh.dialed.contains(&key("https://a.example/")));
		assert!(!mesh.dialed.contains(&key("https://b.example/")));
		assert_eq!(mesh.dialed.tasks.len(), 1);
	}

	/// A path-capable client version that the listener does not offer cannot
	/// negotiate, so start-up must refuse it rather than retry forever.
	#[test]
	fn lan_versions_must_overlap_on_a_path_capable_version() {
		let lite04: moq_net::Version = "moq-lite-04".parse().unwrap();
		let lite05: moq_net::Version = "moq-lite-05".parse().unwrap();

		let mut client = moq_tokio::connect::Config::default();
		client.version = vec![lite04, lite05];
		let mut server = moq_tokio::listen::Config::default();
		server.version = vec![lite04];
		let err = Cluster::validate_lan_versions(&client, &server)
			.expect_err("lite-05 client vs lite-04 listener")
			.to_string();
		assert!(
			err.contains("--connect-version") || err.contains("--listen-version"),
			"{err}"
		);

		server.version = vec![lite05];
		Cluster::validate_lan_versions(&client, &server).expect("shared lite-05");
	}

	/// A LAN mesh without a node URL still starts when the listener has a
	/// generated certificate to advertise.
	#[tokio::test]
	async fn lan_without_node_needs_a_fingerprint() {
		let config = Config {
			lan: LanConfig {
				enabled: true,
				..Default::default()
			},
			..Default::default()
		};
		let err = new_cluster(config.clone())
			.unwrap()
			.start()
			.await
			.expect_err("--cluster-lan without advertise must fail");
		let msg = format!("{err}");
		assert!(msg.contains("with_advertise") || msg.contains("--cluster-lan"), "{msg}");

		let err = new_cluster(config)
			.unwrap()
			.with_advertise(LanAdvertise::new(4443))
			.with_connect(Default::default(), Default::default())
			.start()
			.await
			.expect_err("neither node nor fingerprint");
		let msg = format!("{err}");
		assert!(msg.contains("--cluster-node") || msg.contains("generated"), "{msg}");
	}

	/// The secret is optional: without one the mesh is open, and start-up does
	/// not refuse it. Binding mDNS is skipped here by not attaching a client;
	/// the missing-fingerprint/node check still runs first.
	#[tokio::test]
	async fn lan_without_a_secret_is_open() {
		let config = Config {
			node: Some("https://us-west.example.com".to_string()),
			lan: LanConfig {
				enabled: true,
				secret: None,
				..Default::default()
			},
			..Default::default()
		};
		let err = new_cluster(config)
			.unwrap()
			.with_advertise(LanAdvertise::new(4443))
			.start()
			.await
			.expect_err("open LAN still needs with_connect");
		let msg = format!("{err}");
		assert!(msg.contains("with_connect"), "{msg}");
		assert!(
			!msg.contains("--cluster-lan-secret"),
			"an open mesh must not demand a secret: {msg}"
		);
	}

	/// A secret or app without the mesh is an error, not a silently ignored flag.
	#[test]
	fn lan_secret_and_app_require_the_mesh() {
		assert!(
			LanConfig {
				enabled: false,
				secret: Some("cluster.key".into()),
				..Default::default()
			}
			.validate()
			.unwrap_err()
			.to_string()
			.contains("--cluster-lan=true")
		);
		assert!(
			LanConfig {
				enabled: false,
				app: Some("custom".parse().expect("valid app")),
				..Default::default()
			}
			.validate()
			.unwrap_err()
			.to_string()
			.contains("--cluster-lan-app")
		);
		assert!(
			LanConfig {
				enabled: false,
				priority: Some(1),
				..Default::default()
			}
			.validate()
			.unwrap_err()
			.to_string()
			.contains("--cluster-lan-priority")
		);
	}

	#[test]
	fn lan_credential_rotation_keeps_the_advertised_identity() {
		let id = "https://relay.example.com/anon?jwt=secret&cost=2";
		for credential in ["first", "second"] {
			let mut urls = [Url::parse(id).unwrap()];
			let (key, cost) = lan_addresses(id, &mut urls, credential).unwrap();
			assert_eq!(key.to_string(), "https://relay.example.com/anon");
			assert_eq!(cost, Some(2));
			assert_eq!(urls[0].path(), format!("/.cluster/{credential}"));
			assert!(urls[0].query().is_none());
		}
	}

	/// A LAN peer is dialed only where TLS verifies it. A pinned fingerprint admits nothing
	/// else, and the dial's `insecure` is no input here.
	#[test]
	fn lan_peers_need_a_verified_scheme() {
		for (scheme, verified) in LAN_SCHEME_CASES {
			for fingerprint in [None, Some("ab".repeat(32))] {
				let node = Url::parse(&format!("{scheme}://relay.example.com/")).unwrap();
				let peer = moq_tokio::mdns::Peer::for_test(node, fingerprint.clone(), "proof");
				let target = DialTarget::from_lan_peer(&peer, &LanConfig::default());
				assert_eq!(target.is_ok(), verified, "{scheme}, fingerprint {fingerprint:?}");
				if let Ok(target) = target {
					assert_eq!(target.url.scheme(), scheme);
					assert_eq!(target.fingerprint, fingerprint);
				}
			}
		}
	}

	const LAN_SCHEME_CASES: [(&str, bool); 10] = [
		("https", true),
		("moqt", true),
		("moql", true),
		("wss", true),
		("tls", true),
		("http", false),
		("ws", false),
		("tcp", false),
		("unix", false),
		("ftp", false),
	];

	/// A node URL every LAN peer would skip fails startup, even beside a fingerprint to pin.
	#[tokio::test]
	async fn lan_discovery_refuses_an_unverified_node_scheme() {
		for (scheme, _) in LAN_SCHEME_CASES.into_iter().filter(|(_, verified)| !verified) {
			for fingerprint in [None, Some("ab".repeat(32))] {
				let mut advertise = LanAdvertise::new(4443);
				advertise.fingerprint = fingerprint;
				let node = Url::parse(&format!("{scheme}://relay.example.com/")).unwrap();
				let Err(err) = lan_discovery(&advertise, Some(node), None, Default::default()).await else {
					panic!("advertised {scheme}://");
				};
				let err = format!("{err:#}");
				assert!(err.contains("--cluster-node") && err.contains(scheme), "{err}");
			}
		}
	}

	#[test]
	fn lan_credential_is_the_path_segment_after_the_marker() {
		assert_eq!(Cluster::lan_credential("/.cluster/abc"), Some("abc"));
		assert_eq!(Cluster::lan_credential("/.cluster"), None);
		assert_eq!(Cluster::lan_credential("/.cluster/"), None);
		assert_eq!(Cluster::lan_credential("/.clusterish/abc"), None);
		assert_eq!(Cluster::lan_credential("/room"), None);
		assert!(Cluster::is_lan_path("/.cluster"));
		assert!(Cluster::is_lan_path("/.cluster/abc"));
		assert!(!Cluster::is_lan_path("/.clusterish/abc"));
		assert!(!Cluster::is_lan_path("/room"));
	}

	/// mDNS is just another wanter: a peer also reached by a static seed keeps
	/// its dial when the advertisement goes away, and only the last release
	/// tears it down.
	#[test]
	fn mdns_release_respects_the_other_sources() {
		let mut dialed = DialMap::new(None);
		let peer = target("peer:4443");
		seeded(&mut dialed, peer.clone(), DialSource::Mdns);
		dialed.upsert(peer.clone(), DialSource::Static, &mut no_dial);

		// The static seed wants the same target, so the takeover reuses the dial.
		dialed.release(&peer.key, DialSource::Mdns, &mut no_dial);
		assert!(dialed.contains(&peer.key), "the static seed still wants it");

		dialed.release(&peer.key, DialSource::Static, &mut no_dial);
		assert!(!dialed.contains(&peer.key), "the last release abandons the dial");
		assert!(dialed.tasks.is_empty(), "the abandoned dial is cancelled");

		// Releasing an unknown peer is a no-op, not a panic.
		dialed.release(&key("never-dialed"), DialSource::Mdns, &mut no_dial);
	}

	/// A removed cluster ID still parses, from the flag, the variable, or the file, so
	/// the process can say why it stops instead of refusing an unknown setting.
	#[test]
	fn a_removed_cluster_id_is_reported() {
		let flagged = Config {
			removed_id: Some("7".into()),
			..Default::default()
		};
		let reported = flagged.deprecated().to_string();
		assert!(
			reported.contains("--cluster-id / MOQ_CLUSTER_ID -> removed"),
			"{reported}"
		);
		assert!(new_cluster(flagged).is_err());

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("cluster-id.toml");
		std::fs::write(&path, "[cluster]\nid = 7\n").unwrap();
		let args = vec![std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
		let Err(err) = RelayConfig::parse(args) else {
			panic!("a removed cluster ID loaded");
		};
		assert!(format!("{err:#}").contains("[cluster] id -> removed"), "{err:#}");
	}

	#[tokio::test]
	async fn remote_plaintext_api_refuses_startup() {
		moq_tokio::crypto::install_default();
		for url in ["http://api.example.com/", "http://192.0.2.1/", "http://[2001:db8::1]/"] {
			let mut config = Config::default();
			config.api.url = Some(url.into());
			let result = new_cluster(config)
				.unwrap()
				.with_connect(Default::default(), Default::default())
				.start()
				.await;
			let Err(err) = result else { panic!("accepted {url}") };
			assert!(err.to_string().contains("loopback"), "{err}");
		}
	}

	#[test]
	fn cluster_api_supports_loopback_http_and_local_files() {
		for source in [
			"http://localhost/",
			"http://127.0.0.2/",
			"http://[::1]/",
			"https://api.example.com/",
		] {
			assert!(connect_api_url(source).unwrap().is_some(), "{source}");
		}
		for source in ["peers.json", "/etc/moq/peers.json", "file:///etc/moq/peers.json"] {
			assert!(connect_api_url(source).unwrap().is_none(), "{source}");
		}
		assert!(connect_api_url("http://localhost.example.com/").is_err());
	}

	#[tokio::test]
	async fn cluster_api_rejects_redirect_bodies() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		moq_tokio::crypto::install_default();
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url: Url = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		let server = async move {
			let (mut stream, _) = listener.accept().await.unwrap();
			let mut data = [0; 4096];
			assert!(stream.read(&mut data).await.unwrap() > 0);
			// No Location header: refusing to follow alone does not reject this body.
			stream
				.write_all(b"HTTP/1.1 302 Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
				.await
				.unwrap();
		};
		let tls = moq_tokio::tls::Connect::default().build().unwrap();
		let client = crate::http_client::build(&url, &tls, &[]).unwrap();
		let (peers, ()) = tokio::join!(Cluster::fetch_peer_list(&client, url), server);
		assert!(peers.unwrap_err().to_string().contains("302"));
	}

	/// Two in-process origins share broadcasts both ways over one
	/// fingerprint-pinned `/.cluster/<credential>` session. Wires accept to dial
	/// directly, so the test needs no multicast and stays CI-safe. It does not
	/// exercise `run_mdns`, `Peer::urls()` order, or `discovery.should_dial`;
	/// the names "node" and "fingerprint" are the two origins, not two
	/// advertising modes.
	#[tokio::test]
	async fn lan_cluster_path_carries_broadcasts_both_ways() {
		const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
		moq_tokio::crypto::install_default();

		let node = new_cluster(Config::default()).expect("node cluster");
		let fingerprint = new_cluster(Config::default()).expect("fingerprint cluster");

		let _from_node = node
			.origin
			.route("from-node", moq_net::origin::RouteOptions::default())
			.expect("create");

		let mut listen = moq_tokio::listen::Config::default();
		listen.bind = Some("127.0.0.1:0".parse().unwrap());
		listen.tls.generate = vec!["moq-cluster-lan".to_string()];
		let server = listen.init(Default::default()).expect("bind");
		let port = server.local_addr().expect("local addr").port();
		let fp = server
			.certificates()
			.fingerprints()
			.into_iter()
			.next()
			.expect("generated fingerprint");
		let listener = server.listen().await.expect("listen");

		node.set_lan_credential("listener-proof");
		let accept = node.clone();
		// The id the acceptor's session assigns the dialer, pinned so the route it lands
		// can be matched against it.
		let accepted_node = moq_net::NodeId::random();
		tokio::spawn(crate::task::boxed(async move {
			let mut listener = listener;
			while let Ok(request) = listener.accept().await {
				let request = request.with_peer_node(accepted_node);
				let conn = crate::Connection::new(request, accept.clone(), crate::auth::Auth::refuse("test"));
				tokio::spawn(crate::task::boxed(async move {
					conn.run().await;
				}));
			}
		}));

		let connect = moq_tokio::connect::Config::default();
		let fingerprint = fingerprint
			.with_connect(connect, Default::default())
			.with_advertise(LanAdvertise::new(port).with_fingerprint(fp.clone()));
		let url: Url = format!("moqt://127.0.0.1:{port}{CLUSTER_PATH}/listener-proof")
			.parse()
			.expect("url");
		let target = DialTarget {
			key: PeerKey::canonicalize(&format!("moqt://127.0.0.1:{port}/")),
			url: url.clone(),
			urls: vec![url],
			cost: None,
			fingerprint: Some(fp),
			lan: true,
			upstream: false,
			priority: Default::default(),
			scope: PeerScope::default(),
			token: None,
		};
		let dial = fingerprint.dial_lan_target(&target).expect("dial");

		let mut announced = fingerprint.origin.consume().routes();
		let (update, _) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
			.await
			.expect("timed out waiting for from-node")
			.expect("origin closed");
		assert_eq!(update.prefix.as_str(), "from-node");
		// The dialer marks what the peer forwards as entering through the session, by
		// the id the connection assigned the peer rather than the node `node` declares.
		let entered = update
			.route
			.peer_node()
			.expect("a peer's route counted as entering here");
		assert_eq!(entered, dial.peer_node());
		assert_ne!(entered, node.origin.node());

		let _from_fp = fingerprint
			.origin
			.route("from-fingerprint", moq_net::origin::RouteOptions::default())
			.expect("create");
		let mut announced = node.origin.consume().routes();
		loop {
			let (update, _) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
				.await
				.expect("timed out waiting for from-fingerprint")
				.expect("origin closed");
			if update.prefix.as_str() == "from-fingerprint" {
				// The acceptor marks a LAN peer the same way, by the id its session assigned
				// the peer rather than the node the dialer declares.
				let entered = update
					.route
					.peer_node()
					.expect("a peer's route counted as entering here");
				assert_eq!(entered, accepted_node);
				assert_ne!(entered, fingerprint.origin.node());
				break;
			}
		}

		// Each relay's local view holds only what it ingested itself.
		let mut local = node.origin.consume().local().routes();
		let update = try_next_announced(&mut local).expect("from-node is local");
		assert_eq!(update.prefix.as_str(), "from-node");
		assert_eq!(update.route.peer_node(), None);
		assert!(
			try_next_announced(&mut local).is_none(),
			"a peer's broadcast is not local"
		);
	}

	/// A dial presents its peer's own token over the shared one, and follows
	/// either as it changes; a LAN dial never presents the shared one.
	#[tokio::test]
	async fn a_credential_follows_its_sources() {
		let names = |tokens: Vec<moq_net::auth::Token>| {
			tokens
				.iter()
				.map(|token| token.as_str().to_string())
				.collect::<Vec<_>>()
		};
		let shared = tokio::sync::watch::Sender::new(Some("first".to_string()));
		let target = DialTarget::parse("https://peer.example/").unwrap();
		let own = tokio::sync::watch::Sender::new(target.clone());
		let mut credential = Credential::new(own.subscribe(), &shared.subscribe());
		assert_eq!(names(credential.current()), ["first"]);

		shared.send_replace(Some("second".to_string()));
		credential.changed().await;
		assert_eq!(names(credential.current()), ["second"]);

		own.send_modify(|target| target.token = Some("own".to_string()));
		credential.changed().await;
		assert_eq!(names(credential.current()), ["own"], "a peer's own token wins");

		let mut lan = target.clone();
		lan.lan = true;
		let mut credential = Credential::new(fixed(&lan), &shared.subscribe());
		assert!(credential.current().is_empty(), "a LAN dial presents no token");
	}

	/// A rewritten token file reaches the dials, and an unreadable one keeps the
	/// last token rather than stranding them.
	#[tokio::test]
	async fn a_rotated_token_file_reaches_the_dials() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("token");
		std::fs::write(&path, "first\n").unwrap();
		let token = ClusterToken(Some(path.clone()));
		let files = moq_tokio::watch::Files::new(std::slice::from_ref(&path)).expect("watch");
		let (rotated, mut current) = tokio::sync::watch::channel(token.read().unwrap());
		let watch = tokio::spawn(crate::task::boxed(Cluster::run_token_rotation(
			token,
			files,
			rotated,
			crate::shutdown::Observer::disabled(),
		)));

		std::fs::write(&path, "second").unwrap();
		current
			.wait_for(|token| token.as_deref() == Some("second"))
			.await
			.unwrap();

		std::fs::remove_file(&path).unwrap();
		std::fs::write(&path, "third").unwrap();
		current
			.wait_for(|token| token.as_deref() == Some("third"))
			.await
			.unwrap();
		watch.abort();
	}

	/// What the peer's decider saw for one credential: whether it was presented in
	/// band on a live session, and the token, from SETUP or the dialed `?jwt=`.
	#[cfg(feature = "test-support")]
	#[derive(Clone, Debug, PartialEq, Eq)]
	struct Presented {
		attached: bool,
		token: String,
	}

	/// Dial a relay at `b` over `version` with the peer token `old`, change it to `new`,
	/// and report every credential `b`'s decider saw, how many sessions `b` accepted,
	/// and whether the first session's lease ended, all on the simulator's clock. The
	/// decider refuses the first `refuse` sessions dialed after the change.
	#[cfg(feature = "test-support")]
	async fn rotate_over(
		version: &'static str,
		new: Option<&'static str>,
		refuse: usize,
	) -> (Vec<Presented>, usize, bool) {
		use std::time::Duration;

		let spawn = |options: Options| {
			let (cluster, driver) = Cluster::new(options).expect("cluster");
			drop(kio::clock::sim::spawn(
				async move { driver.run().await.expect("driver") },
			));
			cluster
		};
		let net = crate::sim::Net::new();
		let b = spawn(net.options("b", &[]));
		let (auth, mut admissions) = crate::auth::Auth::embedded("b");
		let seen = Arc::new(Mutex::new(Vec::new()));
		let leases = Arc::new(Mutex::new(Vec::new()));
		drop(kio::clock::sim::spawn({
			let (seen, leases) = (seen.clone(), leases.clone());
			async move {
				while let Some(admission) = admissions.next().await {
					let request = &admission.request;
					let token = match &request.token {
						Some(token) => String::from_utf8(token.value.clone()).unwrap(),
						None => url::form_urlencoded::parse(request.query.as_deref().unwrap_or_default().as_bytes())
							.find(|(key, _)| key == "jwt")
							.map(|(_, value)| value.into_owned())
							.unwrap_or_default(),
					};
					let mut seen = seen.lock().unwrap();
					let fresh = !admission.attached() && !seen.is_empty();
					seen.push(Presented {
						attached: admission.attached(),
						token,
					});
					let refused = seen.iter().skip(1).filter(|seen| !seen.attached).count();
					drop(seen);
					if fresh && refused <= refuse {
						admission.refuse(crate::auth::Error::Refused(Default::default()));
						continue;
					}
					let all = moq_net::Prefixes::all();
					let mut grant = moq_auth::Grant::new(all.clone(), all);
					grant.link = Some(moq_auth::Link::Peer);
					let (producer, consumer) = moq_auth::lease::Producer::new(grant);
					leases.lock().unwrap().push(producer);
					admission.grant(consumer);
				}
			}
		}));
		let _accepted = net.relay("b", &b, &auth, &crate::shutdown::Observer::disabled());

		let mut connect = moq_tokio::connect::Config::default();
		connect.version = vec![version.parse().unwrap()];
		let a = spawn(net.options("a", &[])).with_connect(connect, Default::default());
		let peer = Peer::new(net.url("b"));
		let mut handle = a.connect(peer.clone().with_token("old")).unwrap();
		let started = a.clone().start().await.unwrap();
		drop(kio::clock::sim::spawn(async move { started.run().await.unwrap() }));
		kio::clock::sleep(Duration::from_secs(5)).await;
		assert_eq!(net.accepted("b"), 1, "{handle:?}");
		let updated = match new {
			Some(token) => peer.with_token(token),
			None => peer,
		};
		handle = a.connect(updated).unwrap();
		kio::clock::sleep(Duration::from_secs(60)).await;

		let first = leases.lock().unwrap().remove(0);
		let ended = first.closed().now_or_never().is_some();
		let seen = seen.lock().unwrap().clone();
		drop(handle);
		(seen, net.accepted("b"), ended)
	}

	/// lite-07 renews a rotated peer token in band: one session, which the peer
	/// asks its decider about the new token on, and which lives on.
	#[cfg(feature = "test-support")]
	#[test]
	fn a_rotated_peer_token_renews_in_band_on_lite_07() {
		let (seen, accepted, ended) = run_sim(|| rotate_over("moq-lite-07", Some("new"), 0));
		let presented = |attached, token: &str| Presented {
			attached,
			token: token.to_string(),
		};
		assert_eq!(seen, [presented(false, "old"), presented(true, "new")]);
		assert_eq!(accepted, 1, "renewed without a redial");
		assert!(!ended, "the session lives on");
	}

	/// A session that carries no token in band is replaced by one presenting the new
	/// token, which connects before the old one drains.
	#[cfg(feature = "test-support")]
	#[test]
	fn a_rotated_peer_token_replaces_a_request_only_session() {
		let (seen, accepted, ended) = run_sim(|| rotate_over("moq-transport-22", Some("new"), 0));
		assert!(seen.iter().any(|p| !p.attached && p.token == "new"));
		assert_eq!(accepted, 2, "one replacement session");
		assert!(ended, "the old session drained");
	}

	#[cfg(feature = "test-support")]
	#[test]
	fn a_rotated_peer_token_replaces_a_lite_06_session() {
		let (seen, accepted, ended) = run_sim(|| rotate_over("moq-lite-06", Some("new"), 0));
		let presented = |attached, token: &str| Presented {
			attached,
			token: token.to_string(),
		};
		assert_eq!(seen, [presented(false, "old"), presented(false, "new")]);
		assert_eq!(accepted, 2, "one replacement session");
		assert!(ended, "the old session drained");
	}

	/// A replacement the peer refuses leaves the old session serving, and the next one,
	/// after a backoff, takes over.
	#[cfg(feature = "test-support")]
	#[test]
	fn a_refused_replacement_is_retried() {
		let (seen, accepted, ended) = run_sim(|| rotate_over("moq-lite-06", Some("new"), 1));
		let tokens: Vec<_> = seen.iter().map(|seen| (seen.attached, seen.token.as_str())).collect();
		assert_eq!(tokens, [(false, "old"), (false, "new"), (false, "new")]);
		assert_eq!(accepted, 3, "a refused replacement, then one that serves");
		assert!(ended, "the old session drained once the retry served");
	}

	/// Removing the token takes a session dialed without one even on lite-07, whose
	/// connection credential lasts as long as its session.
	#[cfg(feature = "test-support")]
	#[test]
	fn a_removed_peer_token_replaces_the_session() {
		let (seen, accepted, ended) = run_sim(|| rotate_over("moq-lite-07", None, 0));
		let tokens: Vec<_> = seen.iter().map(|seen| (seen.attached, seen.token.as_str())).collect();
		assert_eq!(tokens, [(false, "old"), (false, "")]);
		assert_eq!(accepted, 2);
		assert!(ended, "the session holding the removed token drained");
	}

	/// Run `test` on the simulator, on a thread with room for the relay's large futures.
	#[cfg(feature = "test-support")]
	fn run_sim<T: Send + 'static, F: std::future::Future<Output = T> + 'static>(test: fn() -> F) -> T {
		std::thread::Builder::new()
			.stack_size(32 * 1024 * 1024)
			.spawn(move || kio::clock::sim::run(test()))
			.expect("spawn test thread")
			.join()
			.expect("test thread panicked")
	}

	/// A rewrite that truncates before it writes, as `echo $JWT > token` does, is
	/// read empty in between: that read keeps the current token, so no dial drops it.
	#[test]
	fn a_truncated_token_file_keeps_the_token() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("token");
		let token = ClusterToken(Some(path.clone()));
		let (rotated, mut current) = tokio::sync::watch::channel(Some("first".to_string()));
		current.mark_unchanged();

		for empty in ["", " \n"] {
			std::fs::write(&path, empty).unwrap();
			Cluster::reload_token(&token, &rotated);
			assert!(!current.has_changed().unwrap(), "an empty read changed the token");
			assert_eq!(current.borrow().as_deref(), Some("first"));
		}

		std::fs::write(&path, "second\n").unwrap();
		Cluster::reload_token(&token, &rotated);
		assert_eq!(current.borrow_and_update().as_deref(), Some("second"));
	}

	/// A fragment is never sent, so a list naming one peer with and without one
	/// dedupes instead of conflicting.
	#[test]
	fn peer_list_ignores_a_fragment() {
		let desired = parse_peer_list(vec![
			Peer::new("https://peer.example/"),
			Peer::new("https://peer.example/#frag"),
		])
		.expect("one peer");
		assert_eq!(desired.len(), 1);
	}

	/// Spellings that share a key also dial alike, so a list naming both is one
	/// peer rather than a conflict.
	#[test]
	fn peer_list_merges_every_spelling_of_one_key() {
		let desired = parse_peer_list(vec![
			Peer::new("https://peer.example/relay"),
			Peer::new("https://user:pw@peer.example//relay/"),
			Peer::new("https://PEER.example/relay/#frag"),
		])
		.expect("one peer");
		let [target] = desired.values().collect::<Vec<_>>()[..] else {
			panic!("one peer: {desired:?}");
		};
		assert_eq!(target.url.as_str(), "https://peer.example/relay");

		let desired = parse_peer_list(vec![
			Peer::new("moqt://PEER.example:4443/"),
			Peer::new("moqt://peer.example:4443"),
		])
		.expect("one peer");
		assert_eq!(desired.len(), 1);
	}

	/// An empty `?jwt=` is absent, so an object token is allowed beside it, and the
	/// dial URL never carries a credential.
	#[test]
	fn an_empty_jwt_is_dropped_before_a_token() {
		let target = DialTarget::from_peer(&Peer {
			token: Some("tok".to_string()),
			..Peer::new("https://peer.example/?jwt=")
		})
		.unwrap();
		assert_eq!(target.url.as_str(), "https://peer.example/");
		assert_eq!(target.token.as_deref(), Some("tok"));
		let inline = DialTarget::parse("https://peer.example/?x=1&jwt=own").unwrap();
		assert_eq!(inline.url.as_str(), "https://peer.example/?x=1");
		assert_eq!(inline.token.as_deref(), Some("own"));
		assert_eq!(
			DialTarget::parse("https://peer.example/?jwt=&x=1")
				.unwrap()
				.url
				.as_str(),
			"https://peer.example/?x=1"
		);
	}

	/// A static list naming only this relay runs standalone, rather than as a mesh
	/// that finishes at once and stops watching for critical failures.
	#[tokio::test]
	async fn a_static_list_of_only_this_relay_runs_standalone() {
		let config = Config {
			connect: vec![Peer::new("https://self.example/")],
			node: Some("https://SELF.example".to_string()),
			..Default::default()
		};
		let started = new_cluster(config).unwrap().start().await.expect("start");
		assert!(started.standalone());
	}

	/// A static peer no transport of the dial template carries fails startup, naming the
	/// peer and its scheme, rather than being redialed forever.
	#[tokio::test]
	async fn an_undialable_static_peer_fails_startup() {
		moq_tokio::crypto::install_default();
		for (peer, websocket) in [
			("ftp://peer.example/", None),
			("iroh://peer.example/", None),
			("wss://peer.example/", Some(false)),
		] {
			let config = Config {
				connect: vec![Peer::new("https://ok.example/"), Peer::new(peer)],
				..Default::default()
			};
			let mut connect = moq_tokio::connect::Config::default();
			connect.websocket.enabled = websocket;
			let cluster = new_cluster(config)
				.expect("cluster")
				.with_connect(connect, Default::default());
			let Err(err) = cluster.start().await else {
				panic!("{peer} started");
			};
			let err = format!("{err:#}");
			let scheme = peer.split("://").next().unwrap();
			assert!(err.contains("peer.example"), "{peer}: {err}");
			assert!(err.contains(&format!("{scheme}://")), "{peer}: {err}");
		}
	}

	/// A peer from `api.url` or the LAN that no transport carries is skipped after one
	/// attempt rather than redialed forever.
	#[tokio::test(start_paused = true)]
	async fn an_undialable_late_peer_is_not_redialed() {
		moq_tokio::crypto::install_default();
		let cluster = new_cluster(Config::default())
			.expect("cluster")
			.with_connect(Default::default(), Default::default());
		let logs = crate::connection::logs::Logs::default();
		let _capture = logs.capture();
		let mut target = DialTarget::parse("ftp://peer.example/").unwrap();
		target.lan = true;
		target.url.set_path("/.cluster/private");
		let credential = Credential::new(fixed(&target), &no_token());
		let dial = cluster.shared.nodes.dial(&target.key);
		kio::clock::timeout(
			Duration::from_secs(3600),
			cluster.clone().run_remote(target, credential, &dial),
		)
		.await
		.expect("an undialable peer is still being redialed")
		.expect("skipped");
		let text = logs.text();
		assert!(text.contains("can't be dialed"), "{text}");
		assert!(!text.contains("private"), "{text}");
	}

	/// A start that fails binds no dial socket, so a corrected start on the same
	/// fixed `[connect]` port succeeds. One that never runs registers nothing, so
	/// dropping it releases its client rather than leaving it to `close`.
	#[tokio::test]
	async fn a_failed_start_leaves_the_dial_bind_free() {
		moq_tokio::crypto::install_default();
		let dir = tempfile::tempdir().expect("tempdir");
		let token = dir.path().join("token");
		let config = Config {
			connect: vec![Peer::new("moql://127.0.0.1:9/")],
			token: Some(token.clone()),
			..Default::default()
		};
		let mut connect = moq_tokio::connect::Config::default();
		// Borrow a free port from the OS, then hand it to the dial template.
		connect.bind = Some(
			std::net::UdpSocket::bind("127.0.0.1:0")
				.expect("probe socket")
				.local_addr()
				.expect("probe addr"),
		);
		let cluster = new_cluster(config)
			.expect("cluster")
			.with_connect(connect, Default::default());

		let err = cluster.clone().start().await.expect_err("the token file is missing");
		assert!(format!("{err:#}").contains("cluster token"), "{err:#}");
		std::fs::write(&token, "secret").expect("write token");
		let _started = cluster.clone().start().await.expect("a corrected start binds the port");
		let registered = match &*cluster.shared.dialers.lock() {
			DialersPhase::Open(state) => state.clients.len() + usize::from(state.shared_client.is_some()),
			DialersPhase::Closing(_) => panic!("closed"),
		};
		assert_eq!(registered, 0, "a start registers its client only once it runs");
	}

	/// A QUIC endpoint that accepts the ALPNs of `connect` and speaks no MoQ, so a
	/// test sees the transport close of the dial itself. `idle` outlasts any wait.
	fn bare_quic_server(
		connect: &moq_tokio::connect::Config,
		idle: std::time::Duration,
	) -> moq_tokio::quic::driver::endpoint::Endpoint {
		use moq_tokio::quic::driver;
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
		let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
			.map(|mut params| {
				params.serial_number = Some(1u64.into());
				params
			})
			.expect("cert params")
			.self_signed(&key)
			.expect("self-signed cert");
		let mut tls = rustls::ServerConfig::builder_with_provider(moq_tokio::crypto::provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_no_client_auth()
			.with_single_cert(
				vec![cert.der().clone()],
				rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
			)
			.expect("server tls");
		tls.alpn_protocols = connect
			.versions()
			.alpns()
			.iter()
			.map(|alpn| alpn.as_bytes().to_vec())
			.collect();
		let mut transport = driver::transport::Config::default();
		transport.idle_timeout = Some(idle);
		let mut server_config = driver::server::Config::new(Arc::new(tls));
		server_config.transport = transport;
		driver::endpoint::Endpoint::new(
			driver::endpoint::Config::default().with_server(server_config),
			std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
		)
		.expect("server")
	}

	/// Cancelling `run` aborts the dials a peer list started, which run outside
	/// the tasks of `run` itself, so none keeps redialing with nothing left to close it.
	#[tokio::test]
	async fn cancelling_run_stops_its_dynamic_dials() {
		const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
		const IDLE: std::time::Duration = std::time::Duration::from_secs(300);
		moq_tokio::crypto::install_default();

		let mut connect = moq_tokio::connect::Config::default();
		connect.tls.insecure = Some(true);
		let server = bare_quic_server(&connect, IDLE);
		let port = server.local_addr().port();
		let dir = tempfile::tempdir().expect("tempdir");
		let peers = dir.path().join("peers.json");
		std::fs::write(&peers, format!(r#"["moql://127.0.0.1:{port}/"]"#)).expect("write peers");

		let config = Config {
			api: api::Config {
				url: Some(peers.display().to_string()),
				..Default::default()
			},
			..Default::default()
		};
		let mut quic = moq_tokio::quic::Config::default();
		quic.idle_timeout = Some((IDLE).into());
		let cluster = new_cluster(config).expect("cluster").with_connect(connect, quic);
		let started = cluster.clone().start().await.expect("start");
		let running = tokio::spawn(crate::task::boxed(started.run()));

		let _conn = kio::clock::timeout(TIMEOUT, server.accept())
			.await
			.expect("dial timeout")
			.expect("incoming")
			.accept()
			.expect("accept")
			.await
			.expect("handshake");
		running.abort();
		let _ = running.await;
		// Each dial holds a stop receiver until its task ends.
		kio::clock::timeout(TIMEOUT, cluster.shared.dialers.stop.closed())
			.await
			.expect("a peer-list dial outlived its cancelled run");
	}

	/// A critical failure ends `run`, which closes the dials on the way out: the
	/// caller consumed the cluster, so nothing else could. The dialing runtime stops
	/// right after, as a process exit would, and the peer's idle timeout is far past
	/// the wait, so only the close explains the link ending.
	#[tokio::test]
	async fn a_critical_failure_closes_the_dials() {
		use moq_tokio::quic::driver;
		const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
		const IDLE: std::time::Duration = std::time::Duration::from_secs(300);
		moq_tokio::crypto::install_default();

		let mut connect = moq_tokio::connect::Config::default();
		connect.tls.insecure = Some(true);
		let server = bare_quic_server(&connect, IDLE);
		let port = server.local_addr().port();

		let config = Config {
			connect: vec![Peer::new(format!("moql://127.0.0.1:{port}/"))],
			..Default::default()
		};
		let mut quic = moq_tokio::quic::Config::default();
		quic.idle_timeout = Some((IDLE).into());
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.enable_all()
			.build()
			.expect("dialer runtime");
		let (cluster, running) = runtime
			.spawn(async move {
				let cluster = new_cluster(config).expect("cluster").with_connect(connect, quic);
				let started = cluster.clone().start().await.expect("start");
				(cluster, tokio::spawn(crate::task::boxed(started.run())))
			})
			.await
			.expect("dialer task");

		let conn = kio::clock::timeout(TIMEOUT, server.accept())
			.await
			.expect("dial timeout")
			.expect("incoming")
			.accept()
			.expect("accept")
			.await
			.expect("handshake");
		cluster
			.shared
			.critical
			.fail(anyhow::anyhow!("injected critical failure"));
		let result = kio::clock::timeout(TIMEOUT, running)
			.await
			.expect("run returns on a critical failure")
			.expect("run task");
		assert!(result.is_err(), "a critical failure fails run");
		runtime.shutdown_background();

		let err = kio::clock::timeout(TIMEOUT, conn.closed())
			.await
			.expect("the peer heard no close before its idle timeout");
		match err {
			driver::connection::Error::ApplicationClosed(close) => assert_eq!(close.reason, "client shutdown"),
			other => panic!("the link ended with {other:?}, not the shutdown close"),
		}
	}

	/// A second close awaits the shutdown the first started, and still finishes it
	/// when the first caller gives up, so no caller returns while links are open.
	#[tokio::test]
	async fn concurrent_closes_share_one_shutdown() {
		let dialers = Dialers::new();
		// Stands in for a dropped guard's close, which holds the shutdown open.
		let (background, closed) = tokio::sync::oneshot::channel::<()>();
		match &mut *dialers.lock() {
			DialersPhase::Open(state) => state.closing.push(Child::new("held close", async move {
				let _ = closed.await;
			})),
			DialersPhase::Closing(_) => panic!("closed"),
		}
		let first = tokio::spawn(crate::task::boxed({
			let dialers = dialers.clone();
			async move { dialers.close().await }
		}));
		while matches!(*dialers.lock(), DialersPhase::Open(_)) {
			tokio::task::yield_now().await;
		}

		let mut second = std::pin::pin!(dialers.close());
		assert!(
			futures::poll!(second.as_mut()).is_pending(),
			"a second close returned before the shutdown finished"
		);
		first.abort();
		let _ = first.await;
		drop(background);
		kio::clock::timeout(std::time::Duration::from_secs(5), second)
			.await
			.expect("the second close finishes the shutdown");
	}

	/// A LAN dial owns its client, so closing the cluster closes that too: the peer
	/// drops the dialer's routes at once, though the dialing runtime stops right
	/// after, as a process exit would. Both idle timeouts are far past the wait.
	#[tokio::test]
	async fn closing_a_cluster_closes_its_lan_dials() {
		const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
		const IDLE: std::time::Duration = std::time::Duration::from_secs(300);
		moq_tokio::crypto::install_default();
		let mut quic = moq_tokio::quic::Config::default();
		quic.idle_timeout = Some((IDLE).into());

		let node = new_cluster(Config::default()).expect("node cluster");
		let mut listen = moq_tokio::listen::Config::default();
		listen.bind = Some("127.0.0.1:0".parse().unwrap());
		listen.tls.generate = vec!["moq-cluster-lan".to_string()];
		let server = listen.init(quic.clone()).expect("bind");
		let port = server.local_addr().expect("local addr").port();
		let fp = server
			.certificates()
			.fingerprints()
			.into_iter()
			.next()
			.expect("generated fingerprint");
		let listener = server.listen().await.expect("listen");
		node.set_lan_credential("listener-proof");
		let accept = node.clone();
		tokio::spawn(crate::task::boxed(async move {
			let mut listener = listener;
			while let Ok(request) = listener.accept().await {
				let conn = crate::Connection::new(request, accept.clone(), crate::auth::Auth::refuse("test"));
				tokio::spawn(crate::task::boxed(conn.run()));
			}
		}));

		let url: Url = format!("moqt://127.0.0.1:{port}{CLUSTER_PATH}/listener-proof")
			.parse()
			.expect("url");
		let target = DialTarget {
			key: PeerKey::canonicalize(&format!("moqt://127.0.0.1:{port}/")),
			url: url.clone(),
			urls: vec![url],
			cost: None,
			fingerprint: Some(fp),
			lan: true,
			upstream: false,
			priority: Default::default(),
			scope: PeerScope::default(),
			token: None,
		};
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.enable_all()
			.build()
			.expect("dialer runtime");
		let (dialer, broadcast) = runtime
			.spawn(async move {
				let dialer = new_cluster(Config::default())
					.expect("dialer cluster")
					.with_connect(Default::default(), quic);
				let broadcast = dialer
					.origin
					.route("from-dialer", moq_net::origin::RouteOptions::default())
					.expect("create");
				let dial = dialer.shared.nodes.dial(&target.key);
				let credential = Credential::new(fixed(&target), &no_token());
				tokio::spawn(crate::task::boxed(dialer.clone().supervise_remote(credential, dial)));
				(dialer, broadcast)
			})
			.await
			.expect("dialer task");

		let mut announced = node.origin.consume().routes();
		loop {
			let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
				.await
				.expect("timed out waiting for from-dialer")
				.expect("origin closed");
			if update.prefix.as_str() == "from-dialer" && active {
				break;
			}
		}

		runtime.spawn(async move { dialer.close().await }).await.expect("close");
		runtime.shutdown_background();
		// Held throughout: dropping it would unannounce over a live link instead.
		let _broadcast = broadcast;

		loop {
			let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
				.await
				.expect("the peer kept the dialer's route past the close")
				.expect("origin closed");
			if update.prefix.as_str() == "from-dialer" && !active {
				break;
			}
		}
	}

	/// A grant naming a cluster peer marks the session's routes as a peer's, so the
	/// relay's local view leaves them out; any other grant ingests here.
	#[tokio::test]
	async fn peer_grant_marks_the_session_publisher() {
		let cluster = new_cluster(Config::default()).expect("cluster");
		let all = moq_net::Prefixes::all();

		let client = auth::Granted::new("/", &moq_auth::Grant::new(all.clone(), all.clone())).unwrap();
		let mut grant = moq_auth::Grant::new(all.clone(), all);
		grant.link = Some(moq_auth::Link::Peer);
		let peer = auth::Granted::new("/", &grant).unwrap();

		let _ingest = cluster
			.publisher(&client)
			.expect("client")
			.route("ingest", Default::default());
		let _forwarded = cluster
			.publisher(&peer)
			.expect("peer")
			.route("forwarded", Default::default());

		let mut announced = cluster.origin.consume().routes();
		let forwarded = try_next_announced(&mut announced).expect("forwarded");
		assert_eq!(forwarded.prefix.as_str(), "forwarded");
		// Announced in process, so no session landed it: the peer link shows only in the
		// local view leaving it out below.
		assert_eq!(forwarded.route.peer_node(), None);
		let ingest = try_next_announced(&mut announced).expect("ingest");
		assert_eq!(ingest.route.peer_node(), None);

		let mut local = cluster.origin.consume().local().routes();
		assert_eq!(
			try_next_announced(&mut local).expect("ingest").prefix.as_str(),
			"ingest"
		);
		assert!(try_next_announced(&mut local).is_none());
	}

	/// An upstream grant's session is a peer that never reads another upstream's
	/// routes: two accepted cores never transit through this relay.
	#[tokio::test]
	async fn upstream_grant_hides_other_upstreams() {
		let cluster = new_cluster(Config::default()).expect("cluster");
		let all = moq_net::Prefixes::all();

		let client = auth::Granted::new("/", &moq_auth::Grant::new(all.clone(), all.clone())).unwrap();
		let mut grant = moq_auth::Grant::new(all.clone(), all);
		grant.link = Some(moq_auth::Link::Peer);
		let peer = auth::Granted::new("/", &grant).unwrap();
		grant.link = Some(moq_auth::Link::Upstream);
		let core = auth::Granted::new("/", &grant).unwrap();

		let _ingest = cluster
			.publisher(&client)
			.expect("client")
			.route("ingest", Default::default());
		let _mesh = cluster
			.publisher(&peer)
			.expect("peer")
			.route("mesh", Default::default());
		let _core = cluster
			.publisher(&core)
			.expect("core")
			.route("core", Default::default());

		let mut everyone = cluster.subscriber(&client).expect("client").consume().routes();
		let mut prefixes = std::iter::from_fn(|| try_next_announced(&mut everyone))
			.map(|announce| announce.prefix.to_string())
			.collect::<Vec<_>>();
		prefixes.sort();
		assert_eq!(prefixes, ["core", "ingest", "mesh"]);

		let mut toward_core = cluster.subscriber(&core).expect("core").consume().routes();
		let mut prefixes = std::iter::from_fn(|| try_next_announced(&mut toward_core))
			.map(|announce| announce.prefix.to_string())
			.collect::<Vec<_>>();
		prefixes.sort();
		assert_eq!(prefixes, ["ingest", "mesh"]);
	}

	/// A link from `peer_link` reads hidden routes and marks the routes it learns as
	/// a peer's, so an upstream link is never offered another upstream's.
	#[tokio::test]
	async fn a_peer_link_runs_as_a_peer_grant() {
		let mut options = Options::new(Config::default());
		options.peer.announces = 7;
		let cluster = Cluster::spawn(options).expect("cluster");
		let all = moq_net::Prefixes::all();
		let client = auth::Granted::new("/", &moq_auth::Grant::new(all.clone(), all)).unwrap();

		let _hidden = cluster
			.publisher(&client)
			.expect("client")
			.route(".hidden", Default::default());
		let peer = cluster.peer_link(moq_auth::Link::Peer);
		let _mesh = peer.subscriber.route("mesh", Default::default());
		let core = cluster.peer_link(moq_auth::Link::Upstream);
		let _core = core.subscriber.route("core", Default::default());
		let other = cluster.peer_link(moq_auth::Link::Upstream);
		assert_eq!(other.limits.announces, 7, "the peer limits");

		let prefixes = |link: PeerLink| {
			let mut routes = link.publisher().routes();
			let mut prefixes = std::iter::from_fn(|| try_next_announced(&mut routes))
				.map(|announce| announce.prefix.to_string())
				.collect::<Vec<_>>();
			prefixes.sort();
			prefixes
		};
		assert_eq!(prefixes(peer), [".hidden", "core", "mesh"]);
		assert_eq!(prefixes(other), [".hidden", "mesh"]);
	}

	/// A `/.cluster` request on a cluster without LAN discovery is refused.
	#[tokio::test]
	async fn lan_path_without_discovery_is_refused() {
		assert_eq!(
			new_cluster(Config::default())
				.expect("cluster")
				.verify_lan_credential("anything"),
			None
		);
	}
}
