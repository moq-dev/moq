//! Which peers to dial, and the sources that keep each dial alive.

use std::{
	collections::{BTreeSet, HashMap},
	sync::{Arc, Mutex, PoisonError},
};

use anyhow::Context;
use futures_util::FutureExt as _;
use moq_net::{Path, origin};
use url::Url;

use super::{
	CLUSTER_PATH, Cluster,
	config::LanConfig,
	key::PeerKey,
	link::Dialed,
	peer::{Peer, PeerScope, configured_url, normalize_peer, strip_jwt, take_cost},
};
#[cfg(doc)]
use super::{Config, Started, mesh::Mesh};
use crate::{auth, critical::Child};

/// One peer's stable identity and the dial configuration currently supplied by
/// a discovery source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DialTarget {
	pub(super) key: PeerKey,
	/// Never carries `?jwt=`: the credential is [`Self::token`], presented through the
	/// connection's live tokens so a rotation reaches the running session.
	pub(super) url: Url,
	/// Extra candidates after [`Self::url`], in dial order. Empty for a
	/// non-LAN peer, which has one address.
	pub(super) urls: Vec<Url>,
	pub(super) cost: Option<u64>,
	/// Leaf certificate fingerprints to pin. Empty is refused for configured and LAN peers.
	pub(super) fingerprints: BTreeSet<[u8; 32]>,
	/// Present the mDNS credential on `/.cluster/<credential>` and skip
	/// [`Config::token`]. LAN only.
	pub(super) lan: bool,
	/// Never offer this peer a route learned on another upstream link.
	pub(super) upstream: bool,
	/// The rank of the routes learned on the link; see [`Peer::priority`].
	pub(super) priority: origin::Priority,
	/// What the link exchanges; see [`Peer::root`].
	pub(super) scope: PeerScope,
	/// The peer's own credential, from an inline `?jwt=` or an object `token`,
	/// which [`Config::token`] never overrides.
	pub(super) token: Option<String>,
}

impl DialTarget {
	/// Whether `other` is the same peer with the same rights, so whatever else changed, what the
	/// two exchange already may go on.
	fn same_rights(&self, other: &Self) -> bool {
		self.key == other.key && self.lan == other.lan && self.upstream == other.upstream && self.scope == other.scope
	}

	/// Whether `other` dials the same session as this, differing at most in its
	/// [`token`](Self::token), which a live session renews rather than redials.
	pub(super) fn same_dial(&self, other: &Self) -> bool {
		let Self {
			key,
			url,
			urls,
			cost,
			fingerprints,
			lan,
			upstream,
			priority,
			scope,
			token: _,
		} = self;
		let fingerprints = match self.lan || other.lan {
			true => *fingerprints == other.fingerprints,
			false => fingerprints.is_empty() == other.fingerprints.is_empty(),
		};
		*key == other.key
			&& *url == other.url
			&& *urls == other.urls
			&& *cost == other.cost
			&& fingerprints
			&& *lan == other.lan
			&& *upstream == other.upstream
			&& *priority == other.priority
			&& *scope == other.scope
	}

	/// The grant this link is scoped as, were the peer to dial in.
	pub(super) fn granted(&self) -> anyhow::Result<auth::Granted> {
		let link = match self.upstream {
			true => moq_auth::Link::Upstream,
			false => moq_auth::Link::Peer,
		};
		self.scope.granted(link)
	}

	/// Parse a bare peer URL, keeping its inline `?cost=` / `?jwt=`.
	#[cfg(test)]
	pub(super) fn parse(peer: &str) -> anyhow::Result<Self> {
		Self::from_peer(&Peer::new(peer))
	}

	/// Normalize a configured [`Peer`] into dial state. A bare URL keeps its
	/// inline `?cost=` / `?jwt=`; an object carries policy in its fields instead.
	/// Mixing the two (object policy plus URL params) is rejected rather than
	/// given a precedence a migration could silently get wrong.
	pub(super) fn from_peer(peer: &Peer) -> anyhow::Result<Self> {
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
		let fingerprints = match &peer.fingerprints {
			Some(values) => {
				anyhow::ensure!(
					!values.is_empty(),
					"a configured cluster peer needs at least one fingerprint"
				);
				values
					.iter()
					.map(|value| moq_tokio::tls::parse_fingerprint(value))
					.collect::<moq_tokio::tls::Result<BTreeSet<_>>>()?
			}
			None => BTreeSet::new(),
		};
		if !fingerprints.is_empty() {
			anyhow::ensure!(
				matches!(url.scheme(), "https" | "moqt" | "moql" | "wss" | "tls"),
				"a pinned cluster peer needs an https, moqt, moql, wss, or tls URL, not {}://",
				url.scheme()
			);
		}
		let target = Self {
			key: PeerKey::canonicalize(&peer.url),
			url,
			urls: Vec::new(),
			cost,
			fingerprints,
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
	pub(super) fn addrs(&self) -> Vec<Url> {
		if self.urls.is_empty() {
			vec![self.url.clone()]
		} else {
			self.urls.clone()
		}
	}

	/// A LAN peer's advertised addresses, each carrying that peer's credential, its routes ranked
	/// as `lan` says.
	pub(super) fn from_lan_peer(peer: &moq_tokio::mdns::Peer, lan: &LanConfig) -> anyhow::Result<Self> {
		let mut urls = peer.urls();
		urls.iter().try_for_each(lan_verified)?;
		let (key, cost) = lan_addresses(&peer.id, &mut urls, &peer.credential)?;
		Ok(Self {
			key,
			url: urls[0].clone(),
			urls,
			cost,
			fingerprints: peer
				.fingerprint
				.as_deref()
				.map(moq_tokio::tls::parse_fingerprint)
				.transpose()?
				.into_iter()
				.collect(),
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
pub(super) fn lan_verified(url: &Url) -> anyhow::Result<()> {
	anyhow::ensure!(
		matches!(url.scheme(), "https" | "moqt" | "moql" | "wss" | "tls"),
		"a LAN peer needs an https, moqt, moql, wss, or tls URL, not {}://",
		url.scheme()
	);
	Ok(())
}

/// Keep the advertised identity separate from the temporary credential on each dial URL.
pub(super) fn lan_addresses(id: &str, urls: &mut [Url], credential: &str) -> anyhow::Result<(PeerKey, Option<u64>)> {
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
pub(super) fn parse_peer_list(list: Vec<Peer>) -> anyhow::Result<HashMap<PeerKey, DialTarget>> {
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

/// Parse an API peer list, where an explicitly empty fingerprint list revokes that peer and is
/// omitted from the desired dials. Empty entries still participate in duplicate validation.
pub(super) fn parse_api_peer_list(list: Vec<Peer>) -> anyhow::Result<HashMap<PeerKey, DialTarget>> {
	let mut desired = HashMap::new();
	let mut seen = HashMap::<PeerKey, (bool, DialTarget)>::new();
	for (index, peer) in list.into_iter().enumerate() {
		let empty = peer.fingerprints.as_deref() == Some(&[]);
		let target = if empty {
			let mut unpinned = peer.clone();
			unpinned.fingerprints = None;
			DialTarget::from_peer(&unpinned)
		} else {
			DialTarget::from_peer(&peer)
		}
		.with_context(|| format!("invalid peer at index {index}"))?;
		let key = target.key.clone();
		let value = (empty, target.clone());
		if let Some(previous) = seen.insert(key.clone(), value) {
			if previous != (empty, target.clone()) {
				anyhow::bail!("peer identity {key} has conflicting configurations");
			}
			continue;
		}
		if !empty {
			desired.insert(key, target);
		} else {
			tracing::warn!(peer = %key, "empty fingerprint list revokes cluster API peer");
		}
	}
	Ok(desired)
}

/// A mechanism that wants a dial kept alive. A single peer can be wanted by more
/// than one at once (e.g. found on the LAN *and* listed by `--cluster-api-url`), so
/// [`DialEntry`] tracks a set of these and only tears the dial down when the last
/// one releases it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DialSource {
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
pub(super) struct DialSources {
	seeded: Option<DialTarget>,
	api: Option<DialTarget>,
	handle: Option<DialTarget>,
	mdns: Option<DialTarget>,
}

impl DialSources {
	pub(super) fn get(&self, source: DialSource) -> Option<&DialTarget> {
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
			.filter(|target| !target.fingerprints.is_empty())
			.map(|target| (DialSource::Static, target))
			.or_else(|| {
				self.api
					.as_ref()
					.filter(|target| !target.fingerprints.is_empty())
					.map(|target| (DialSource::Api, target))
			})
			.or_else(|| {
				self.handle
					.as_ref()
					.filter(|target| !target.fingerprints.is_empty())
					.map(|target| (DialSource::Handle, target))
			})
			.or_else(|| self.seeded.as_ref().map(|target| (DialSource::Static, target)))
			.or_else(|| self.api.as_ref().map(|target| (DialSource::Api, target)))
			.or_else(|| self.handle.as_ref().map(|target| (DialSource::Handle, target)))
			.or_else(|| self.mdns.as_ref().map(|target| (DialSource::Mdns, target)))
	}
}

/// How to dial a peer, which its dial task follows live while the peer keeps its
/// [rights](DialTarget::same_rights).
pub(super) type PeerTarget = tokio::sync::watch::Receiver<DialTarget>;

/// One entry in [`DialMap`].
pub(super) struct DialEntry {
	/// The live dial, or a finished one's stale key, which names nothing.
	pub(super) task: kio::TaskKey,
	pub(super) sources: DialSources,
	pub(super) active: DialSource,
	/// The active target, which the live dial follows. Closed once that dial finished.
	pub(super) target: tokio::sync::watch::Sender<DialTarget>,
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
pub(super) struct DialMap<T> {
	/// This relay's own [`Config::node`], which no source may dial.
	own: Option<PeerKey>,
	pub(super) entries: HashMap<PeerKey, DialEntry>,
	pub(super) tasks: kio::Tasks<T>,
}

impl<T> DialMap<T> {
	/// An empty dial set that refuses to dial `own`.
	pub(super) fn new(own: Option<PeerKey>) -> Self {
		Self {
			own,
			entries: HashMap::new(),
			tasks: kio::Tasks::new(),
		}
	}

	/// True if `peer` is already being dialed.
	pub(super) fn contains(&self, peer: &PeerKey) -> bool {
		self.entries.contains_key(peer)
	}

	/// Add or update one source's target, changing the live dial only when that
	/// source already owns it: the running dial follows the change, unless it is to the
	/// peer's rights, which replaces the dial. Other sources retain their latest target as
	/// a fallback without changing the first source's active configuration. `dial` builds
	/// the task for a target that needs one, which it follows. This relay's own node is
	/// skipped, so a peer list shared by every node can name it.
	pub(super) fn upsert(&mut self, target: DialTarget, source: DialSource, dial: &mut impl FnMut(PeerTarget) -> T) {
		if self.own.as_ref() == Some(&target.key) {
			tracing::debug!(peer = %target.key, ?source, "skipping this relay's own node");
			return;
		}
		if let Some(entry) = self.entries.get_mut(&target.key) {
			let active_source = entry.active;
			let active_target = entry.sources.get(active_source).cloned();
			entry.sources.set(source, target.clone());
			let active = entry.sources.get(active_source).expect("active dial source");
			let promote = source != active_source
				&& matches!(source, DialSource::Static | DialSource::Api | DialSource::Handle)
				&& !target.fingerprints.is_empty()
				&& (active.lan || active.fingerprints.is_empty());
			let fallback = if source == active_source && target.fingerprints.is_empty() {
				entry
					.sources
					.fallback()
					.filter(|(source, target)| *source != active_source && !target.fingerprints.is_empty())
					.map(|(source, _)| source)
			} else {
				None
			};
			let winner = if promote {
				source
			} else {
				fallback.unwrap_or(active_source)
			};
			if let (Some(previous), Some(next)) = (active_target, entry.sources.get(winner).cloned()) {
				entry.active = winner;
				// Choose the winner before switching, so an equal target from a
				// second source is not skipped after publishing an unpinned one.
				entry.switch(&mut self.tasks, &previous, next, dial);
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
	pub(super) fn release(&mut self, peer: &PeerKey, source: DialSource, dial: &mut impl FnMut(PeerTarget) -> T) {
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
	pub(super) fn reconcile(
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
pub(super) enum DialCommand {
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
pub(super) type DialCommands = Arc<kio::Queue<DialCommand>>;

// Preserve insertion order per key. Identity is by allocation even for identical peers.
pub(super) type Registrations = HashMap<PeerKey, Vec<Arc<DialTarget>>>;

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
pub(super) struct Dialers {
	state: Arc<Mutex<DialersPhase>>,
	/// Only simultaneous first users of the shared socket serialize on its bind.
	opening: Arc<Mutex<()>>,
	pub(super) peers: kio::Producer<Registrations>,
	/// Set on close. Each dial task holds a receiver, so [`watch::Sender::closed`]
	/// waits for every one of them to end.
	///
	/// [`watch::Sender::closed`]: tokio::sync::watch::Sender::closed
	pub(super) stop: Arc<tokio::sync::watch::Sender<bool>>,
}

pub(super) enum DialersPhase {
	/// Boxed: kio's sim build adds a `Vec` to `Tasks`, so inline it would dwarf `Closing`.
	Open(Box<DialersState>),
	/// Closed, which refuses any further dial. The shutdown the first close
	/// started, which every close awaits, so none returns before it is done.
	Closing(futures_util::future::Shared<futures_util::future::BoxFuture<'static, ()>>),
}

pub(super) struct DialersState {
	/// Client shared by non-LAN peers for static/API dials or a fixed port.
	pub(super) shared_client: Option<moq_tokio::Client>,
	pub(super) clients: HashMap<u64, (PeerKey, moq_tokio::Client)>,
	next: u64,
	/// The closes of clients whose [`Held`] guard dropped, polled by
	/// [`Started::run`] and drained by the shutdown.
	pub(super) closing: kio::Tasks<ClientClose>,
}

/// The close of the client that dialed `peer`.
pub(super) struct ClientClose {
	pub(super) peer: PeerKey,
	pub(super) close: Child<()>,
}

impl kio::Task for ClientClose {
	type Output = anyhow::Result<()>;

	fn poll(&mut self, waiter: &kio::Waiter) -> std::task::Poll<Self::Output> {
		self.close.poll(waiter)
	}
}

impl DialersState {
	pub(super) fn new() -> Self {
		Self {
			shared_client: None,
			clients: HashMap::new(),
			next: 0,
			closing: kio::Tasks::new(),
		}
	}
}

impl Dialers {
	pub(super) fn new() -> Self {
		Self {
			peers: kio::Producer::new(HashMap::new()),
			opening: Default::default(),
			state: Arc::new(Mutex::new(DialersPhase::Open(Box::new(DialersState::new())))),
			stop: Arc::new(tokio::sync::watch::Sender::new(false)),
		}
	}

	pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, DialersPhase> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub(super) fn shared_client(
		&self,
		init: impl FnOnce() -> anyhow::Result<moq_tokio::Client>,
	) -> anyhow::Result<Option<moq_tokio::Client>> {
		let _opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
		let _opening_guard = {
			let phase = self.lock();
			let DialersPhase::Open(state) = &*phase else {
				return Ok(None);
			};
			if let Some(client) = &state.shared_client {
				return Ok(Some(client.clone()));
			}
			self.stop.subscribe()
		};
		// TLS files and the socket bind may block. Close and unrelated registrations
		// must be able to proceed, so check the phase again before publishing.
		let client = init()?;
		let mut phase = self.lock();
		let DialersPhase::Open(state) = &mut *phase else {
			return Ok(None);
		};
		state.shared_client.get_or_insert(client);
		Ok(state.shared_client.clone())
	}

	/// Keep `client`, which dials `peer`, until [`Self::close`] or until the guard drops, which queues its
	/// close for [`Self::poll_closing`].
	pub(super) fn hold(&self, client: &moq_tokio::Client, peer: &PeerKey) -> anyhow::Result<Held> {
		let mut phase = self.lock();
		let DialersPhase::Open(state) = &mut *phase else {
			anyhow::bail!("cluster closed");
		};
		let id = state.next;
		state.next += 1;
		state.clients.insert(id, (peer.clone(), client.clone()));
		Ok(Held {
			id,
			dialers: self.clone(),
		})
	}

	/// Run one dial task until it ends or [`Self::close`] stops it.
	pub(super) async fn supervise(&self, dial: impl std::future::Future<Output = ()>) {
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
	pub(super) fn poll_closing(&self, waiter: &kio::Waiter) {
		if let DialersPhase::Open(state) = &mut *self.lock() {
			let _ = state.closing.poll_each(waiter, |ClientClose { peer, .. }, res| {
				if let Err(err) = res {
					tracing::warn!(%err, %peer, "cluster client close failed");
				}
			});
		}
	}

	/// Stop every dial task and close every client, including those a dropped
	/// guard is still closing, and refuse further dials.
	pub(super) fn close(&self) -> impl Future<Output = ()> + use<> {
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
		let clients = clients.into_values().map(|(_, client)| client).chain(shared_client);
		let closed = futures_util::future::join_all(clients.map(moq_tokio::Client::close));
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
pub(super) struct Held {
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
		let Some((peer, client)) = state.clients.remove(&self.id) else {
			return;
		};
		// `close` sends now, so the peer hears it before the cancel of the session the
		// dial dropped beside this guard, which other tasks send.
		state.closing.push(ClientClose {
			peer,
			close: Child::new("cluster client close", client.close()),
		});
	}
}

/// Why [registering a peer](Cluster::connect) failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectError {
	/// The cluster is draining and refuses new registrations.
	#[error("cluster draining")]
	Draining,
	/// The cluster has closed its peer registry.
	#[error("cluster closed")]
	Closed,
	/// Peer validation, configuration or transport setup failed. This includes
	/// transient socket bind failures. The message is for diagnostics only.
	#[error("{0}")]
	Failed(String),
}

impl ConnectError {
	fn failed(err: impl Into<anyhow::Error>) -> Self {
		Self::Failed(format!("{:#}", err.into()))
	}
}

impl Cluster {
	/// Dial a peer while its handle lives, before or after starting the cluster.
	///
	/// Requires [a dial template](Self::with_connect), attached by [Relay::load](crate::Relay::load).
	/// Validates the URL and policy now. Connections run asynchronously and skip this node.
	/// The newest live handle for a canonical URL supplies its policy. Dropping it restores
	/// the previous one. The first source to dial keeps control until it leaves. Pinned static, API,
	/// or handle targets take over unpinned or LAN targets, and pinned configured targets are
	/// preferred on fallback.
	/// A peer without a token inherits `cluster.token`, which still requires static
	/// or API peers. With handles alone, set [the peer token](Peer::with_token).
	/// A fixed dial port stays bound until [close](Self::close) and cannot be used
	/// with relay handoff. Ephemeral registrations open no sockets here.
	///
	/// Invalid peers and static configuration errors take precedence over
	/// [closure](ConnectError::Closed) and [draining](ConnectError::Draining).
	pub fn connect(&self, peer: Peer) -> Result<Dial, ConnectError> {
		let target = Arc::new(DialTarget::from_peer(&peer).map_err(ConnectError::failed)?);
		self.configured(&target).map_err(ConnectError::failed)?;
		let config = if target.fingerprints.is_empty() {
			self.peer_config(false, None)
		} else {
			self.peer_config(true, Some(&target))
		}
		.map_err(ConnectError::failed)?;
		let own = self.shared.config.node.as_deref().map(PeerKey::canonicalize).as_ref() == Some(&target.key);
		// Only unpinned statics reserve their socket at startup.
		let bind = !own && !self.shared.config.shares_socket() && config.connect.resolve().bind.port() != 0;
		if bind && self.shared.handoff {
			return Err(ConnectError::Failed(
				"handoff.socket cannot hand on the cluster's dial socket: give --connect-bind port 0".into(),
			));
		}

		// Serialize registration with close. Drain can still start independently
		// after this check, in which case Mesh::apply ignores the registration.
		let mut phase = self.shared.dialers.lock();
		let DialersPhase::Open(state) = &mut *phase else {
			return Err(ConnectError::Closed);
		};
		if self.shared.shutdown.deadline().is_some() {
			return Err(ConnectError::Draining);
		}
		if own {
			return Ok(Dial {
				peers: kio::Weak::new(),
				target,
			});
		}
		// Dialability depends on the listener's QUIC endpoint still running.
		config.dialable(&target.url).map_err(ConnectError::failed)?;
		if bind && state.shared_client.is_none() {
			drop(phase);
			self.shared
				.dialers
				.shared_client(|| Ok(config.init()?))
				.map_err(ConnectError::failed)?
				.ok_or(ConnectError::Closed)?;
			phase = self.shared.dialers.lock();
			if matches!(*phase, DialersPhase::Closing(_)) {
				return Err(ConnectError::Closed);
			}
			if self.shared.shutdown.deadline().is_some() {
				return Err(ConnectError::Draining);
			}
		}
		let peers = &self.shared.dialers.peers;
		peers
			.write()
			.map_err(|_| ConnectError::Closed)?
			.entry(target.key.clone())
			.or_default()
			.push(target.clone());
		Ok(Dial {
			peers: peers.downgrade(),
			target,
		})
	}

	/// Limits, counters and drain participation shared by the relay's own dials
	/// and [`Self::peer_link`].
	pub(super) fn dialed(&self) -> Dialed {
		// The link is one presence across reconnects: each session it dials records how it
		// ended, and the last one to end decides whether the link failed.
		let stats = self
			.stats
			.tier(self.cluster_tier())
			.session(moq_net::stats::SessionInfo::new(Path::empty()));
		Dialed {
			limits: self.shared.peer_limits,
			stats,
			// Counted before the first dial, so a drain that starts while the session
			// connects still waits for it.
			serving: self.shared.shutdown.serve_link(),
		}
	}

	/// [`scoped`](Self::scoped), for a peer this relay's own configuration names. A list from
	/// `api.url` may be shared with relays that do carry tunnels.
	pub(super) fn configured(&self, target: &DialTarget) -> anyhow::Result<()> {
		let scope = &target.scope;
		let beside = [&scope.dial, &scope.accept, &scope.push, &scope.listen];
		anyhow::ensure!(
			self.shared.kixel.is_some() || beside.iter().all(|named| named.is_none()),
			"cluster peer names `dial`, `accept`, `push`, or `listen`, which needs --kixel"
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
	pub(super) fn handles(
		&self,
		granted: &auth::Granted,
		priority: origin::Priority,
	) -> anyhow::Result<(Option<origin::Producer>, Option<origin::Consumer>)> {
		// Tunnels are routed by the node and the priority the link takes from its handles, so with
		// them on, one that exchanges nothing has handles that reach nothing.
		let nothing = || match &self.shared.kixel {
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
}

#[cfg(test)]
mod test;
