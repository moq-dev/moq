//! A configured cluster peer, and the URL that names it.

use std::collections::BTreeMap;

use anyhow::Context;
use url::Url;

#[cfg(doc)]
use super::Config;
use super::{Cluster, key};
use crate::auth;
#[cfg(doc)]
use moq_net::origin;

/// One cluster peer to dial, as listed in [`Config::connect`] or returned
/// by an `api.url` endpoint.
///
/// Accepts a URL string or an object with `url` plus
/// policy: `cost` prices the link, `token` carries the peer's credential,
/// `upstream` marks the link upstream, so it is never offered a route learned
/// on another upstream link, and `priority` ranks the routes learned on it. An
/// optional `fingerprints` list restricts the server leaf certificates alongside the TLS trust
/// policy. An empty list is a revocation marker for API peer lists.
///
/// object `token` behaves exactly like an inline `?jwt=` and is redacted the same
/// way. `root`, `mounts`, `import`, and `export` scope the link as a grant scopes
/// an accepted peer, from this relay's side. `dial` and `accept` name where the peer may
/// dial and accept tunnels here, and `push` and `listen` where it may push tracks and listen
/// for them, once `--kixel` is on. Unknown object fields are
/// rejected, as is an object that sets policy while its `url` still carries `?cost=` or `?jwt=`.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Peer {
	pub(super) url: String,
	pub(super) cost: Option<u64>,
	pub(super) token: Option<String>,
	pub(super) upstream: bool,
	pub(super) priority: Option<i8>,
	pub(super) fingerprints: Option<Vec<String>>,
	pub(super) scope: PeerScope,
}

/// What a dialed link exchanges, named from this relay's side: a scoped link
/// exchanges claims only, like a scoped grant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PeerScope {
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
	/// operator's, and one that may dial or push is believed about who does.
	pub(super) dial: Option<moq_net::Prefixes>,
	/// Where the peer may accept tunnels, relative to `root`. Absent is as for `dial`.
	pub(super) accept: Option<moq_net::Prefixes>,
	/// Where the peer may push tracks here, relative to `root`. Absent is as for `dial`.
	pub(super) push: Option<moq_net::Prefixes>,
	/// Where the peer may listen for tracks pushed here, relative to `root`. Absent is as for
	/// `dial`.
	pub(super) listen: Option<moq_net::Prefixes>,
}

impl PeerScope {
	fn is_empty(&self) -> bool {
		*self == Self::default()
	}

	/// The grant an accepted peer would need to be scoped as this link is, linked as
	/// `link`. Fails on an invalid path, or a link that exchanges nothing.
	pub(super) fn granted(&self, link: moq_auth::Link) -> anyhow::Result<auth::Granted> {
		let all = moq_net::Prefixes::all;
		let import = self.import.clone().unwrap_or_else(all);
		let export = self.export.clone().unwrap_or_else(all);
		let beside = |named: &Option<moq_net::Prefixes>| match named {
			Some(named) => named.clone(),
			None if self.is_empty() => all(),
			None => moq_net::Prefixes::new(),
		};
		let (dial, accept) = (beside(&self.dial), beside(&self.accept));
		let (push, listen) = (beside(&self.push), beside(&self.listen));
		anyhow::ensure!(
			[&import, &export, &dial, &accept, &push, &listen]
				.iter()
				.any(|named| !named.is_empty()),
			"cluster peer imports and exports nothing and carries no tunnels or pushes; remove it instead"
		);
		let mut grant = moq_auth::Grant::new(import, export);
		grant.dial = dial;
		grant.accept = accept;
		grant.push = push;
		grant.listen = listen;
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
			.field("fingerprints", &self.fingerprints)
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
			fingerprints: None,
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

	/// The configured leaf certificate fingerprints. `None` means unpinned.
	pub fn fingerprints(&self) -> Option<&[String]> {
		self.fingerprints.as_deref()
	}

	/// Require one of these SHA-256 leaf certificate fingerprints in addition to the TLS trust
	/// policy. An empty list is preserved for API updates, where it revokes the peer.
	pub fn with_fingerprints(mut self, fingerprints: impl IntoIterator<Item = impl Into<String>>) -> Self {
		self.fingerprints = Some(fingerprints.into_iter().map(Into::into).collect());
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

	/// Where the peer may push tracks here, relative to the root. None is as for [`Self::dial`].
	pub fn push(&self) -> Option<&moq_net::Prefixes> {
		self.scope.push.as_ref()
	}

	/// Let the peer push tracks only here, and believe what it says of who is pushing.
	pub fn with_push(mut self, push: impl Into<moq_net::Prefixes>) -> Self {
		self.scope.push = Some(push.into());
		self
	}

	/// Where the peer may listen for tracks pushed here, relative to the root. None is as for
	/// [`Self::dial`].
	pub fn listen(&self) -> Option<&moq_net::Prefixes> {
		self.scope.listen.as_ref()
	}

	/// Let the peer listen for pushed tracks only here.
	pub fn with_listen(mut self, listen: impl Into<moq_net::Prefixes>) -> Self {
		self.scope.listen = Some(listen.into());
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
	fingerprints: Option<Vec<String>>,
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
	#[serde(default)]
	push: Option<moq_net::Prefixes>,
	#[serde(default)]
	listen: Option<moq_net::Prefixes>,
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
					"a peer URL string or an object with url, cost, token, upstream, priority, fingerprints, root, mounts, import, export, dial, accept, push, listen",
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
					fingerprints: object.fingerprints,
					scope: PeerScope {
						root: object.root,
						mounts: object.mounts,
						import: object.import,
						export: object.export,
						dial: object.dial,
						accept: object.accept,
						push: object.push,
						listen: object.listen,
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
			&& self.fingerprints.is_none()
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
		if let Some(fingerprints) = &self.fingerprints {
			state.serialize_entry("fingerprints", fingerprints)?;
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
		if let Some(push) = &self.scope.push {
			state.serialize_entry("push", push)?;
		}
		if let Some(listen) = &self.scope.listen {
			state.serialize_entry("listen", listen)?;
		}
		state.end()
	}
}

/// Extract and remove the `cost` query param from a peer URL.
///
/// The param is dial-side configuration, not something the peer reads off the
/// URL (it rides SETUP instead), so it is stripped before connecting. An
/// unparseable value is an error rather than a silent default: a mispriced link
/// skews routing for every broadcast crossing it. So is 0: route selection
/// converges only because every link costs something, so extending a route never
/// leaves it as cheap as the one it came from.
pub(super) fn take_cost(url: &mut Url) -> anyhow::Result<Option<u64>> {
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
pub(super) fn strip_jwt(url: &mut Url) {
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

/// Resolve a cluster peer to the URL we dial.
///
/// The modern form is a full URL, e.g. `https://host/?jwt=TOKEN`, which is used
/// verbatim. A bare host or `host:port` is wrapped in `https://.../` for
/// `--cluster-api-url` lists; user-supplied `--cluster-connect` entries
/// refuse that form through [`Config::check_dials`].
pub(super) fn peer_url(peer: &str) -> anyhow::Result<Url> {
	// A full URL has a scheme separator; a bare host or `host:port` does not
	// (and `Url::parse` would otherwise mis-read `host:port` as scheme `host`).
	if peer.contains("://") {
		return Url::parse(peer).context("invalid cluster peer URL");
	}

	Url::parse(&format!("https://{peer}/")).context("invalid cluster peer host")
}

/// Only discovery can supply a LAN credential, separately from the peer identity.
pub(super) fn configured_url(peer: &str) -> anyhow::Result<Url> {
	let mut url = peer_url(peer)?;
	normalize_peer(&mut url)?;
	Ok(url)
}

pub(super) fn normalize_peer(url: &mut Url) -> anyhow::Result<()> {
	key::normalize(url);
	anyhow::ensure!(
		!Cluster::is_lan_path(url.path()),
		"the /.cluster path is reserved for LAN discovery"
	);
	Ok(())
}
