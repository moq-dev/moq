//! Lite-07: what this session sends on its Announce Stream as a publisher, answering
//! the prefixes the peer asks for from the origin's route node.
//!
//! A peer that forwards and is trusted with the whole tree is sent the node's routes,
//! and under each the claims of the node it leads to, every batch closed by an
//! ANNOUNCE_FLOOR. Nothing is left out of those, since a floor says the claims are
//! complete. Any other peer is sent what the node's reader shows under the prefixes it
//! asked for, less what the answer filters: hidden claims unless the peer asked for
//! them, and anything this handle's scope or the session's grant leaves out.
//!
//! A prefix wider than what the grant shows the peer is read region by region: the
//! session's key reads each granted region inside it, and a claim above a region is
//! presented at the region, as if the peer had asked for each. Nothing outside the grant
//! is read, so what it hides costs no work and never holds back a SYNCED. A grant change
//! reshapes those reads in place through the same key, so it is answered before the
//! ANNOUNCE_OK of any edit read after it, and what the old and new reads both show stays
//! told: it costs what it moves, however many claims both still show. What a change ends goes
//! before what it starts. Changes that come while another is still being put in effect wait
//! for it and are read once, at their net change, so the node holds a snapshot for none of them.
//!
//! A handle's mounts beneath what is read are read through a node key each, at the
//! target, and what they present is named under the mount point. A grant change reshapes what
//! each reads of its target in place too.
//!
//! Whether a claim through a handle limited to exact paths serves the peer anything depends on
//! every route of its identity covering it, which the node does not report on the claim's key, so
//! the origin's changes to such identities judge it again.
//!
//! The peer edits its prefixes in place. Each edit takes effect at the ANNOUNCE_OK
//! answering it, where both ends drop every claim within a prefix it removed.

use std::{
	collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
	sync::Arc,
	task::{Poll, ready},
};

use kixel_net::Few;

use crate::{
	Error, Identity, Path,
	lite::{self, AnnounceBroadcast as Wire, Version, subscriber::route_stream::Writer},
	origin,
	route::{
		self, NodeName,
		node::{self, Change, Claim, Msg},
		relay,
	},
	session::{Slot, Slots},
	stats::{self, RouteClose, Withdrawal},
	util::shrink,
};

/// A node key the answer reads: the session's own, or a mount's.
type Source = u64;

/// The session's own key, which answers the requested prefixes themselves.
const MAIN: Source = 0;

/// A claim as the handle names it: its absolute path there, and its identity.
type Named = (Path, Identity);

/// A mount beneath what the answer reads for one prefix, read at its target.
struct Mount {
	stream: node::Stream,
	/// Names what the stream presents, whatever it reads of the target.
	mount: origin::Mounted,
	/// The Prefix ID of the requested prefix it lies beneath.
	prefix: u64,
	/// What the stream reads of the target for each read of the session's key for that
	/// prefix that the mount lies beneath or above: disjoint, as those reads are.
	reads: BTreeMap<Path, Path>,
	/// How many Synced the stream has yet to send. Its holds go with the last.
	syncing: usize,
	/// What it holds back until then.
	holds: Holds,
	/// How many claims broader than what the stream reads the node tells it.
	charge: Slot,
}

/// What a mount's initial set holds back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Holds {
	/// Its prefix's SYNCED.
	Synced,
	/// Everything else the session's key queued, since a grant change made it: the
	/// ANNOUNCE_OK of the peer's next edit must follow it.
	Main,
	/// Both, since a grant change made it before its prefix's SYNCED.
	Both,
	/// Nothing: it is in.
	Nothing,
}

impl Holds {
	/// Whether it holds back its prefix's SYNCED.
	fn synced(self) -> bool {
		matches!(self, Self::Synced | Self::Both)
	}

	/// Whether it holds back what the session's key queued.
	fn main(self) -> bool {
		matches!(self, Self::Main | Self::Both)
	}

	/// What it and `other` hold back together.
	fn and(self, other: Self) -> Self {
		match (self.synced() || other.synced(), self.main() || other.main()) {
			(true, true) => Self::Both,
			(true, false) => Self::Synced,
			(false, true) => Self::Main,
			(false, false) => Self::Nothing,
		}
	}
}

/// Every claim the node told, by the broadcast the handle names, so the claims a region reaches are
/// a lookup rather than a scan of them all. Also found by identity, since a change to one of an
/// identity's routes may move whether its claims beneath are shown.
#[derive(Default)]
struct Told {
	/// The claims at each path, nearly always of one identity.
	paths: BTreeMap<Path, Few<Identity, Held>>,
	identities: HashMap<Identity, Copies>,
}

/// A claim the node told, and what the peer holds of it.
struct Held {
	/// The key that told it.
	source: Source,
	claim: Claim,
	/// What the peer was sent of it, while it is shown. Every change to `claim` is sent as it is
	/// told, so the peer's copy differs in nothing but what [`Sent`] keeps.
	sent: Option<Sent>,
}

/// The peer's copy of a claim.
struct Sent {
	announce: Announced,
	/// How far above its path the peer was told the claim is, which the answer clamps.
	above: u64,
}

/// The claims told of one identity.
#[derive(Default)]
struct Copies {
	/// Where they are, nearly always at one path.
	paths: Few<Path, ()>,
	/// Held once one was judged to serve the peer nothing, so whichever route of the identity
	/// arrives next judges it again.
	hold: Option<origin::Hold>,
}

impl Copies {
	/// The paths at or beneath `region`.
	fn within(&self, region: &Path) -> impl Iterator<Item = &Path> {
		let (one, many) = match &self.paths {
			Few::One(path, ()) => (Some(path).filter(|path| route::within(path, region)), None),
			Few::Many(paths) => (
				None,
				Some((paths.get_key_value(region).into_iter()).chain(route::below(paths, region))),
			),
		};
		(one.into_iter()).chain(many.into_iter().flatten().map(|(path, ())| path))
	}
}

impl Told {
	fn get(&self, (path, identity): &Named) -> Option<&Held> {
		self.paths.get(path)?.get(identity)
	}

	fn get_mut(&mut self, (path, identity): &Named) -> Option<&mut Held> {
		self.paths.get_mut(path)?.get_mut(identity)
	}

	/// The node's key `source` told `claim`. Returns whether that changes what the peer holds of
	/// it, besides how far above its path it is.
	fn insert(&mut self, key: &Named, source: Source, mut claim: Claim) -> bool {
		// Lite-07 cannot express either observation, so compare only what the peer holds.
		claim.min_rtt = None;
		claim.hops = None;
		if let Some(held) = self.get_mut(key) {
			held.source = source;
			let mut before = std::mem::replace(&mut held.claim, claim);
			before.item.above = held.claim.item.above;
			return held.sent.is_some() && before != held.claim;
		}
		let (path, identity) = key;
		let copies = self.identities.entry(identity.clone()).or_default();
		copies.paths.insert(path.clone(), ());
		let held = Held {
			source,
			claim,
			sent: None,
		};
		let identities = self.paths.entry(path.clone()).or_default();
		identities.insert(identity.clone(), held);
		false
	}

	fn remove(&mut self, (path, identity): &Named) -> Option<Held> {
		let identities = self.paths.get_mut(path)?;
		let held = identities.remove(identity)?;
		if identities.is_empty() {
			self.paths.remove(path);
		}
		if let Some(copies) = self.identities.get_mut(identity) {
			copies.paths.remove(path);
			if copies.paths.is_empty() {
				self.identities.remove(identity);
				shrink(&mut self.identities);
			}
		}
		Some(held)
	}

	/// The key that told the claim.
	fn source(&self, key: &Named) -> Option<Source> {
		self.get(key).map(|held| held.source)
	}

	/// Every claim.
	fn all(&self) -> BTreeSet<Named> {
		Self::named(self.paths.iter())
	}

	/// The claims at or beneath any of `regions`.
	fn within<'a>(&'a self, regions: impl IntoIterator<Item = &'a Path>) -> BTreeSet<Named> {
		let paths = (regions.into_iter()).flat_map(|region| {
			(self.paths.get_key_value(region.as_str()).into_iter()).chain(route::below(&self.paths, region))
		});
		Self::named(paths)
	}

	/// The claims a change at any of `regions` reaches (see [`route::Moved::reach`]).
	fn reached(&self, regions: &[route::Moved]) -> BTreeSet<Named> {
		Self::named(regions.iter().flat_map(|region| region.reach(&self.paths)))
	}

	/// The claims at each path `paths` yields, its identities listed once however often several
	/// regions reach it.
	fn named<'a>(paths: impl Iterator<Item = (&'a Path, &'a Few<Identity, Held>)>) -> BTreeSet<Named> {
		let paths: BTreeMap<&Path, &Few<Identity, Held>> = paths.collect();
		(paths.into_iter())
			.flat_map(|(path, identities)| identities.keys().map(|identity| (path.clone(), identity.clone())))
			.collect()
	}
}

/// What a marker on the session's key answers.
enum Marker {
	/// The peer's edit.
	Request,
	/// Replay just this marker's read changes, even if newer grants are queued.
	Grant { edits: BTreeMap<u64, relay::Edit> },
}

/// A prefix the peer asked for.
struct Prefix {
	/// Relative to the session's root, as the peer named it.
	relative: Path,
	/// Absolute. `None` when it is too long to lie beneath the handle's root: nothing is
	/// there, so it is answered with nothing.
	path: Option<Path>,
	hidden: bool,
	/// What the session's key reads for it, which the grant narrows: the prefix itself, or
	/// each granted region inside it.
	reads: BTreeSet<Path>,
	/// How many reads answering it have yet to send their initial set.
	waiting: usize,
	/// SYNCED went out for it.
	synced: bool,
}

/// The peer's ANNOUNCE_REQUEST the node has not put in effect yet.
struct Request {
	remove: Vec<u64>,
	add: Vec<(u64, Prefix)>,
}

/// The ANNOUNCE_REQUESTs of an edit received so far, applied together at its last.
struct Parts {
	/// The Prefix IDs they remove.
	remove: Vec<u64>,
	/// The prefixes they add, each with its Hidden.
	add: Vec<(Path, bool)>,
	/// What the Adds take in one ANNOUNCE_REQUEST.
	size: lite::RequestSize,
}

/// The guard lives as long as the peer holds this Announce ID, across claim changes.
struct Announced {
	id: u64,
	_guard: stats::Announce,
}

/// A route the peer holds: its Route ID, and the Announce ID of each claim under it.
struct Routed {
	id: u64,
	floor: route::Rev,
	offer: relay::Offer,
	claims: HashMap<node::Broadcast, Announced>,
}

/// Answers the prefixes a lite-07 peer asks for.
pub(in crate::lite) struct Answer {
	origin: Arc<origin::Consumer>,
	auth: crate::auth::Link,
	permit: crate::auth::View,
	allowed: crate::auth::Members,
	/// The session's key on the node.
	main: Arc<node::Stream>,
	/// The announcements the session may make this side hold.
	announces: Slots,
	/// How many claims broader than what the session's key reads the node tells it, one counted
	/// once for each such read.
	charge: Slot,
	/// The peer forwards and is trusted with the whole tree: it is sent routes.
	routing: bool,
	mounts: BTreeMap<Source, Mount>,
	/// The mounts beneath each prefix, by its Prefix ID.
	mounted: BTreeMap<u64, BTreeSet<Source>>,
	next_source: Source,
	/// The mount read first next, so a busy one does not hold the others.
	turn: Source,
	/// The prefixes in effect, by Prefix ID.
	prefixes: BTreeMap<u64, Prefix>,
	/// The Prefix IDs of those still to send SYNCED.
	unsynced: BTreeSet<u64>,
	/// The Prefix ID of each prefix in effect, by its absolute path. None nests in another, so
	/// the one a path lies in is a lookup per segment rather than a scan of them all.
	by_path: BTreeMap<Path, u64>,
	/// Each prefix in effect as the peer named it, so an edit checks only what it changes
	/// against the rest.
	relatives: BTreeSet<Path>,
	/// What the prefixes in effect take as the Adds of one ANNOUNCE_REQUEST.
	size: lite::RequestSize,
	next_prefix: u64,
	/// The edit the node has yet to put in effect. Boxed, like `parts` and `regrant`, so an
	/// answer with none in flight keeps no room for one.
	request: Option<Box<Request>>,
	/// What the session's key asks the node for: each prefix's reads.
	reads: BTreeSet<Path>,
	/// Absolute regions both directions allow. The root represents an unrestricted read.
	regions: BTreeSet<Path>,
	/// What each marker the session's key has yet to send answers, oldest first.
	markers: VecDeque<Marker>,
	/// The latest marker answered the peer's edit, so the SYNCED after it count.
	answering: bool,
	/// How many reads a grant change added have yet to send their initial set, before
	/// what it no longer shows goes and what it now shows starts: a claim a wider read tells
	/// again is kept. Every prefix's SYNCED waits for that too.
	regranting: Option<usize>,
	/// The ANNOUNCE_REQUESTs of an edit that continues.
	parts: Option<Box<Parts>>,
	encoder: lite::AnnounceEncoder,
	/// The routes a routing peer holds.
	routes: HashMap<NodeName, Routed>,
	next_route: u64,
	/// Every claim the node told for any other peer, as the handle names it, before
	/// filtering, with the key that told it and what the peer holds of it.
	told: Told,
	/// What changed among the origin's routes that may move whether a told claim serves the peer.
	limited: origin::Limited,
	/// What the permit and this handle let the peer be shown, relative to the root.
	shown: crate::auth::Members,
	/// The claims where what the peer is shown changed, brought in line with the grant once its
	/// reads are in, or at the peer's next ANNOUNCE_OK, whichever comes first.
	stale: BTreeSet<Named>,
	/// A grant change waiting for the one the session's key is still putting in effect, as its
	/// net change since the last one issued: several in a row read once, so the node holds no
	/// snapshot for each, however fast the grant changes or slow the peer reads. One that
	/// cancels out still waits, so what it made stale is brought in line at its marker.
	regrant: Option<Box<crate::auth::Delta>>,
	/// How many grant changes the session's key was asked to put in effect.
	#[cfg(test)]
	regrants: usize,
	/// The session is leaving: nothing more is sent.
	withdrawn: bool,
	/// The peer was sent a route or a claim, which only this stream can end.
	announced: bool,
	/// Why the last error closes the session, when the route layer said.
	cause: Option<RouteClose>,
}

impl Answer {
	/// Answer the peer from `origin` through the session's key `main` on its node. With
	/// `routing`, the peer forwards and is trusted with the whole tree. A claim it is told above
	/// several of its prefixes takes one of `announces` for each.
	pub(in crate::lite) fn new(
		origin: Arc<origin::Consumer>,
		auth: crate::auth::Link,
		main: Arc<node::Stream>,
		announces: Slots,
		routing: bool,
	) -> Self {
		// Start from the grant the setup token earns, so the initial set never
		// advertises something it would end a moment later.
		let permit = auth.view(crate::auth::Direction::Publish);
		let allowed = crate::auth::Members::from(origin.allowed());
		let effective = permit.granted.intersect(&permit.limit);
		let shown = allowed.intersect(&effective);
		let limited = origin.limited();
		let regions = effective.paths().filter_map(|p| origin.root().join(&p).ok()).collect();
		Self {
			origin,
			auth,
			permit,
			allowed,
			shown,
			stale: BTreeSet::new(),
			regrant: None,
			#[cfg(test)]
			regrants: 0,
			reads: BTreeSet::new(),
			regions,
			markers: VecDeque::new(),
			answering: false,
			regranting: None,
			main,
			charge: announces.empty(),
			announces,
			routing,
			mounts: BTreeMap::new(),
			mounted: BTreeMap::new(),
			next_source: MAIN + 1,
			turn: MAIN,
			prefixes: BTreeMap::new(),
			unsynced: BTreeSet::new(),
			by_path: BTreeMap::new(),
			relatives: BTreeSet::new(),
			size: lite::RequestSize::new(Version::Lite07),
			next_prefix: 0,
			request: None,
			parts: None,
			encoder: lite::AnnounceEncoder::new(Version::Lite07),
			routes: HashMap::new(),
			next_route: 0,
			told: Told::default(),
			limited,
			withdrawn: false,
			announced: false,
			cause: None,
		}
	}

	/// Whether the peer's edit continues in its next message, which must be its next
	/// ANNOUNCE_REQUEST.
	pub(in crate::lite) fn continuing(&self) -> bool {
		self.parts.is_some()
	}

	/// Why the error [`Self::request`] last returned closes the session, as its stats
	/// count it: what the route layer said, or else a request the rule never builds.
	pub(in crate::lite) fn closed(&mut self) -> RouteClose {
		self.cause.take().unwrap_or(RouteClose::Malformed)
	}

	/// ANNOUNCE_REQUEST: the peer edits the prefixes it asks for, over as many messages as
	/// `more` says. The edit takes effect once the node says where, in order with what
	/// the node already queued for the peer.
	pub(in crate::lite) fn request(
		&mut self,
		more: bool,
		remove: Vec<u64>,
		add: Vec<(Path, bool)>,
	) -> Result<(), Error> {
		if self.withdrawn {
			return Ok(());
		}
		// One edit at a time, so a peer that never reads its answers leaves one here.
		if self.request.is_some() {
			return Err(Error::ProtocolViolation);
		}
		let mut parts = self.parts.take().unwrap_or_else(|| {
			Box::new(Parts {
				remove: Vec::new(),
				add: Vec::new(),
				size: lite::RequestSize::new(Version::Lite07),
			})
		});
		parts.remove.extend(remove);
		for (path, _) in &add {
			parts.size.add(path);
		}
		parts.add.extend(add);
		// Parts that could never make a valid edit fail before more of them pile up: their
		// Adds alone already pass the set's limit, or they remove more than the set holds.
		// Each part costs only what it carries, however many came before it.
		if parts.remove.len() > self.prefixes.len() || !parts.size.fits() {
			return Err(Error::ProtocolViolation);
		}
		if more {
			self.parts = Some(parts);
			return Ok(());
		}
		// A grant change the peer may have read before this edit is answered before it, one
		// still waiting for the last included. Only the last part takes effect, so only it does.
		if !self.routing {
			self.poll_permit(&kio::Waiter::noop())?;
			self.reread()?;
		}
		let Parts { remove, add, .. } = *parts;
		// The set after the edit, checked against what it changes alone: the prefixes in
		// effect already fit and never nest, so an edit costs what it carries, however many
		// the peer holds.
		let mut edit = relay::Edit::default();
		let mut removed: HashSet<&Path> = HashSet::new();
		let mut size = self.size.clone();
		for id in &remove {
			let prefix = self.prefixes.get(id).ok_or(Error::ProtocolViolation)?;
			if !removed.insert(&prefix.relative) {
				return Err(Error::ProtocolViolation);
			}
			size.remove(&prefix.relative);
			// A range lookup, so removing every prefix costs the reads they hold, not each
			// prefix times every read.
			let reads = prefix.path.as_ref().map(|path| route::within_set(&self.reads, path));
			edit.remove.extend(reads.into_iter().flatten().cloned());
		}
		let mut adding: BTreeSet<Path> = BTreeSet::new();
		for (relative, _) in &add {
			let held = self.relatives.contains(relative) && !removed.contains(relative);
			if held || !adding.insert(relative.clone()) {
				return Err(Error::ProtocolViolation);
			}
			size.add(relative);
		}
		// No prefix in the set lies below another, and the whole set fits one message. A pair
		// that nests has an added one among them, whose ancestors and descendants are looked up.
		let held = |path: &Path| self.relatives.contains(path) && !removed.contains(path);
		let nested = |relative: &Path| {
			route::ancestors(relative)
				.filter(|above| above != relative)
				.any(|above| held(&above) || adding.contains(&above))
				|| (route::within_set(&self.relatives, relative))
					.any(|below| below != relative && !removed.contains(below))
		};
		if adding.iter().any(nested) || !size.fits() {
			return Err(Error::ProtocolViolation);
		}
		let mut added = Vec::new();
		let mut next = self.next_prefix;
		for (relative, hidden) in add {
			// TEMPORARY MIGRATION (see `path::sendable`): a claim above a prefix this release
			// never sends would be told at it, so such a prefix reads nothing.
			let path = (self.origin.root().join(&relative).ok()).filter(crate::path::sendable);
			let reads = (path.as_ref())
				.map(|path| self.narrow(&self.regions, path))
				.unwrap_or_default();
			edit.add.extend(reads.iter().cloned());
			let prefix = Prefix {
				relative,
				path,
				hidden,
				waiting: reads.len(),
				reads,
				synced: false,
			};
			added.push((next, prefix));
			next += 1;
		}
		// The node refuses a routing peer that asks for part of the tree.
		self.ask(edit, Marker::Request)?;
		self.next_prefix = next;
		self.request = Some(Box::new(Request { remove, add: added }));
		Ok(())
	}

	/// Ask the node for `edit` on the session's key, whose marker answers `marker`. A grant
	/// change reshapes the reads in place, so what they still show stays told.
	fn ask(&mut self, edit: relay::Edit, marker: Marker) -> Result<(), Error> {
		let (remove, add) = (edit.remove.clone(), edit.add.clone());
		let asked = match marker {
			Marker::Request => self.main.recv(Msg::Ask(edit)),
			Marker::Grant { .. } => self.main.reshape(edit),
		};
		asked.map_err(|err| {
			self.cause = Some(crate::route::close(err));
			Error::ProtocolViolation
		})?;
		for read in &remove {
			self.reads.remove(read);
		}
		self.reads.extend(add);
		self.markers.push_back(marker);
		Ok(())
	}

	/// Intersect the two edits in order, with the other constraint as it stood at that step.
	fn advance(permit: &mut crate::auth::View, change: crate::auth::Changes) -> crate::auth::Delta {
		let mut delta = crate::auth::Delta::default();
		delta.intersect(&change.granted, &permit.limit);
		permit.granted.apply(&change.granted);
		delta.intersect(&change.limit, &permit.granted);
		permit.limit.apply(&change.limit);
		delta
	}

	/// Project only changed members. One too long to name under the root has no read.
	fn regions(root: &Path, delta: &crate::auth::Delta) -> (BTreeSet<Path>, BTreeSet<Path>) {
		let absolute = |p: &crate::Prefix| root.join(&crate::path::member(p)?).ok();
		let gone = delta.gone.iter().filter_map(absolute).collect();
		let came = delta.came.iter().filter_map(absolute).collect();
		(gone, came)
	}

	fn narrow(&self, regions: &BTreeSet<Path>, prefix: &Path) -> BTreeSet<Path> {
		if self.routing || route::within_any(prefix, regions) {
			return BTreeSet::from([prefix.clone()]);
		}
		route::within_set(regions, prefix).cloned().collect()
	}

	/// Note a grant change: what new reads are narrowed to now, and the net change the session's
	/// key is still to read.
	fn renarrow(&mut self, delta: &crate::auth::Delta) -> Result<(), Error> {
		let (gone, came) = Self::regions(self.origin.root(), delta);
		for path in &gone {
			self.regions.remove(path);
		}
		self.regions.extend(came);
		self.regrant.get_or_insert_default().then(delta);
		self.regrant()
	}

	/// Read what the grant shows now, unless the session's key is still putting a grant change
	/// in effect behind everything else it queued: then once that one is in.
	fn regrant(&mut self) -> Result<(), Error> {
		match self.markers.back() {
			Some(Marker::Grant { .. }) => Ok(()),
			_ => self.reread(),
		}
	}

	/// Move the reads of each prefix the grant's net change since the last one read reaches,
	/// behind a marker of its own even if none moves, where what it shows otherwise is brought in
	/// line. Only the changed regions are clipped to the prefixes, so even one for the root costs
	/// what moves, including when the peer's edit is still in flight.
	fn reread(&mut self) -> Result<(), Error> {
		let Some(delta) = self.regrant.take() else {
			return Ok(());
		};
		let (gone, came) = Self::regions(self.origin.root(), &delta);
		let changed = route::Moved::between(&gone, &came);
		let pending = self.request.as_ref();
		let removing: HashSet<u64> = pending.iter().flat_map(|r| r.remove.iter().copied()).collect();
		let ids = self.reached(&changed);
		let prefixes = (ids.iter())
			.filter(|id| !removing.contains(id))
			.filter_map(|id| self.prefixes.get(id).map(|prefix| (*id, prefix)))
			.chain((pending.into_iter()).flat_map(|r| r.add.iter().map(|(id, prefix)| (*id, prefix))));
		let mut edits = BTreeMap::new();
		let mut edit = relay::Edit::default();
		for (id, prefix) in prefixes {
			let Some(path) = &prefix.path else { continue };
			// Regions both sides hold cover neither a changed region nor any path a changed one
			// covers, so what a prefix reads moves exactly as the changed ones within it say.
			let before = self.narrow(&gone, path);
			let after = self.narrow(&came, path);
			let change = relay::Edit {
				remove: before.difference(&after).cloned().collect(),
				add: after.difference(&before).cloned().collect(),
			};
			if change.remove.is_empty() && change.add.is_empty() {
				continue;
			}
			edit.remove.extend(change.remove.iter().cloned());
			edit.add.extend(change.add.iter().cloned());
			edits.insert(id, change);
		}
		self.ask(edit, Marker::Grant { edits })?;
		#[cfg(test)]
		{
			self.regrants += 1;
		}
		self.main.flush();
		Ok(())
	}

	/// Apply the grant before answering a later peer edit. A routing peer must stay whole.
	pub(in crate::lite) fn poll_permit(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		let direction = crate::auth::Direction::Publish;
		while let Poll::Ready(change) = self.auth.poll_changes(direction, &mut self.permit, waiter) {
			let delta = Self::advance(&mut self.permit, change);
			if delta.is_empty() || self.withdrawn {
				continue;
			}
			if self.routing && !self.whole() {
				return Err(Error::Stream(crate::StreamError::Unauthorized));
			}
			let mut visible = crate::auth::Delta::default();
			visible.intersect(&delta, &self.allowed);
			let changed = route::Moved::scopes(self.origin.root(), &visible);
			self.stale.extend(self.told.reached(&changed));
			self.shown.apply(&visible);
			if !self.routing {
				self.renarrow(&delta)?;
			}
		}
		Ok(())
	}

	/// Whether what the session's key queued waits for the initial set of a mount a grant
	/// change made, so the peer's next ANNOUNCE_OK follows it.
	pub(in crate::lite) fn holding(&self) -> bool {
		self.mounts.values().any(|mount| mount.holds.main())
	}

	/// Whether the grant and this handle show the peer the whole tree, as a routing peer
	/// must be.
	pub(in crate::lite) fn whole(&self) -> bool {
		self.origin.root().is_empty()
			&& self.origin.covers(&Path::empty())
			&& self.permit.granted.matches("")
			&& self.permit.limit.matches("")
	}

	/// Charge the session for what its prefixes make the node hold, however slowly it reads:
	/// [`Error::TooManyRequests`] past its limit.
	pub(in crate::lite) fn poll_charge(&mut self, waiter: &kio::Waiter) -> Result<(), Error> {
		let mounts = (self.mounts.values_mut()).map(|mount| (&mount.stream, &mut mount.charge));
		for (stream, charge) in std::iter::once((&*self.main, &mut self.charge)).chain(mounts) {
			while let Poll::Ready(count) = stream.poll_presented(charge.count(), waiter) {
				charge.resize(&self.announces, count)?;
			}
		}
		Ok(())
	}

	/// Send one thing a mount queued, if any has.
	pub(in crate::lite) fn poll_mounts(
		&mut self,
		writer: &mut Writer,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		let after = self.mounts.range(self.turn + 1..);
		let ready = after
			.chain(self.mounts.range(..=self.turn))
			.find_map(|(source, mount)| match mount.stream.poll_wire(waiter) {
				Poll::Ready(msg) => Some((*source, msg)),
				Poll::Pending => None,
			});
		let Some((source, msg)) = ready else {
			return Poll::Pending;
		};
		self.turn = source;
		Poll::Ready(self.sourced(writer, source, msg))
	}

	/// Send what the node queued for the peer on the session's key.
	pub(in crate::lite) fn output(&mut self, writer: &mut Writer, msg: Msg) -> Result<(), Error> {
		self.sourced(writer, MAIN, msg)
	}

	fn sourced(&mut self, writer: &mut Writer, source: Source, msg: Msg) -> Result<(), Error> {
		if self.withdrawn {
			return Ok(());
		}
		match msg {
			Msg::Route { origin, offer } => self.route(writer, origin, offer),
			Msg::Claims { origin, changes, floor } => self.claims(writer, origin, changes, floor),
			Msg::Dead { hop, far } => {
				self.origin.stats().withdrawal(Withdrawal::Dead, false);
				writer.buffer(&Wire::Dead { hop, far })
			}
			// Only older relays send DRAIN: a session's drain goes with its routes.
			Msg::Drain { .. } => Ok(()),
			// The node sends none on a link that can't carry it (`Port::reach`).
			Msg::Reach { .. } => Ok(()),
			Msg::Announce { changes } => {
				for (broadcast, change) in changes {
					self.announce(writer, source, broadcast, change)?;
				}
				Ok(())
			}
			Msg::Edited if source == MAIN => match self.markers.pop_front() {
				Some(Marker::Grant { edits }) => {
					self.answering = false;
					self.regranted(writer, edits)
				}
				_ => {
					self.answering = true;
					self.edited(writer)
				}
			},
			// A mount's own marker: the session's covers the edit that made it.
			Msg::Edited => Ok(()),
			Msg::Synced(path) => {
				let id = match self.mounts.get_mut(&source) {
					Some(mount) => {
						mount.syncing = mount.syncing.saturating_sub(1);
						let holds = match mount.syncing {
							0 => std::mem::replace(&mut mount.holds, Holds::Nothing),
							_ => Holds::Nothing,
						};
						holds.synced().then_some(mount.prefix)
					}
					// What a grant change reads: once all of it is in, the claims and the SYNCED
					// held back for it settle. A prefix not yet synced waits for its own reads too.
					None if !self.answering => {
						if let Some(left) = self.regranting.as_mut() {
							*left = left.saturating_sub(1);
							if *left == 0 {
								self.settle(writer)?;
							}
						}
						// A prefix's reads all lie within it, so only the one `path` lies in can hold it.
						self.region(&path)
							.filter(|(_, prefix)| !prefix.synced && prefix.reads.contains(&path))
							.map(|(id, _)| id)
					}
					None => self
						.region(&path)
						.filter(|(_, prefix)| !prefix.synced)
						.map(|(id, _)| id),
				};
				match id {
					Some(id) => self.synced(writer, id, 1),
					None => Ok(()),
				}
			}
			// The other half of the session asks.
			Msg::Ask(_) => Ok(()),
		}
	}

	/// Whether the peer was ever sent a route or a claim. One that never was holds nothing
	/// a finished stream ends, so a draining close need not wait for it.
	pub(in crate::lite) fn announced(&self) -> bool {
		self.announced
	}

	/// The session is leaving: let go of the node, so nothing more is queued. Finishing
	/// the stream ends everything the peer was sent.
	pub(in crate::lite) fn withdraw(&mut self) {
		if std::mem::replace(&mut self.withdrawn, true) {
			return;
		}
		self.main.mute();
		self.mounts.clear();
		self.mounted.clear();
		// Nothing more is encoded, so what held the claims goes rather than shrinking.
		self.stale = BTreeSet::new();
		self.regrant = None;
		self.told = Told::default();
		self.routes = HashMap::new();
		self.encoder = lite::AnnounceEncoder::new(Version::Lite07);
	}

	/// The requested prefix the handle-side `path` lies in, and its Prefix ID.
	fn region(&self, path: &Path) -> Option<(u64, &Prefix)> {
		let id = route::heads(path).find_map(|head| self.by_path.get(head))?;
		Some((*id, &self.prefixes[id]))
	}

	/// The Prefix IDs of the prefixes a change at any of `changed` reaches.
	fn reached(&self, changed: &[route::Moved]) -> BTreeSet<u64> {
		(changed.iter().flat_map(|region| region.reach(&self.by_path)))
			.map(|(_, id)| *id)
			.collect()
	}

	/// Stop reading the mount `source`.
	fn unmount(&mut self, source: Source) -> Option<Mount> {
		let mount = self.mounts.remove(&source)?;
		if let Some(sources) = self.mounted.get_mut(&mount.prefix) {
			sources.remove(&source);
			if sources.is_empty() {
				self.mounted.remove(&mount.prefix);
			}
		}
		Some(mount)
	}

	/// The node put the peer's request in effect: answer it, drop what the removed
	/// prefixes covered, and read the mounts beneath the added ones.
	fn edited(&mut self, writer: &mut Writer) -> Result<(), Error> {
		let Some(request) = self.request.take() else {
			return Ok(());
		};
		// What the grant changes before it no longer show goes before the answer, though a later
		// one is still being put in effect.
		self.resync(writer)?;
		writer.buffer(&Wire::Ok)?;
		// Sets, so an edit removing every prefix costs each claim one lookup per segment rather
		// than one per removed prefix.
		let mut removed = BTreeSet::new();
		for id in &request.remove {
			let Some(prefix) = self.prefixes.remove(id) else {
				continue;
			};
			self.unsynced.remove(id);
			self.relatives.remove(&prefix.relative);
			self.size.remove(&prefix.relative);
			if let Some(path) = prefix.path {
				self.by_path.remove(&path);
				removed.insert(path);
			}
		}
		// Their mounts go with them.
		for id in &request.remove {
			for source in self.mounted.remove(id).unwrap_or_default() {
				self.mounts.remove(&source);
			}
		}
		if !removed.is_empty() {
			// Both ends drop every claim the removed prefixes covered.
			for key in self.told.within(&removed) {
				if let Some(sent) = self.told.remove(&key).and_then(|held| held.sent) {
					self.encoder.end(sent.announce.id);
				}
			}
			// A routing peer asked for the whole tree, and now for nothing.
			for (_, sent) in self.routes.drain() {
				for announce in sent.claims.into_values() {
					self.encoder.end(announce.id);
				}
			}
			shrink(&mut self.routes);
		}
		let mut ready = Vec::new();
		for (id, mut prefix) in request.add {
			// The node's own key answers each read, as the edit asked for them, and so does
			// each mount beneath them. A grant change since moves them at its own marker.
			for (mounted, reads) in self.mountable(&prefix.reads) {
				self.mount(id, mounted, reads, Holds::Synced)?;
				prefix.waiting += 1;
			}
			if prefix.waiting == 0 {
				ready.push(id);
			}
			if let Some(path) = &prefix.path {
				self.by_path.insert(path.clone(), id);
			}
			self.relatives.insert(prefix.relative.clone());
			self.size.add(&prefix.relative);
			self.unsynced.insert(id);
			self.prefixes.insert(id, prefix);
		}
		self.main.flush();
		// A prefix that reads nothing has no initial set to wait for.
		for id in ready {
			self.synced(writer, id, 0)?;
		}
		Ok(())
	}

	/// The mounts beneath or above the absolute `reads`, each with what it reads of its target
	/// for each, to be read through a key of its own: none for a routing peer, which is sent
	/// the node's routes instead.
	fn mountable<'a>(&self, reads: impl IntoIterator<Item = &'a Path>) -> Vec<(origin::Mounted, BTreeMap<Path, Path>)> {
		let mut mounts: Vec<(origin::Mounted, BTreeMap<Path, Path>)> = Vec::new();
		if self.routing {
			return mounts;
		}
		for read in reads {
			for mounted in self.origin.mounted(read) {
				let interest = mounted.interest.clone();
				match mounts.iter_mut().find(|(other, _)| other.same_mount(&mounted)) {
					Some((_, reads)) => _ = reads.insert(read.clone(), interest),
					None => mounts.push((mounted, BTreeMap::from([(read.clone(), interest)]))),
				}
			}
		}
		mounts
	}

	/// Read `mounted` for `reads` of the prefix with Prefix ID `id`, each read's interest in its
	/// target, through a key of its own, its initial set holding back `holds`.
	fn mount(
		&mut self,
		id: u64,
		mounted: origin::Mounted,
		reads: BTreeMap<Path, Path>,
		holds: Holds,
	) -> Result<(), Error> {
		let stream = self.main.mount().map_err(|_| Error::ProtocolViolation)?;
		let edit = relay::Edit {
			remove: Vec::new(),
			add: reads.values().cloned().collect(),
		};
		let syncing = edit.add.len();
		stream.recv(Msg::Ask(edit)).map_err(|_| Error::ProtocolViolation)?;
		let source = self.next_source;
		self.next_source += 1;
		let mount = Mount {
			stream,
			mount: mounted,
			prefix: id,
			reads,
			syncing,
			holds,
			charge: self.announces.empty(),
		};
		self.mounts.insert(source, mount);
		self.mounted.entry(id).or_default().insert(source);
		Ok(())
	}

	/// At the node's marker, move the mounts and prefix reads by exactly its edit. The node
	/// keeps telling what both the dropped and added reads show, and so does each mount for
	/// what it reads of its target before and after.
	fn regranted(&mut self, writer: &mut Writer, edits: BTreeMap<u64, relay::Edit>) -> Result<(), Error> {
		let added = edits.values().map(|edit| edit.add.len()).sum();
		self.regranting = Some(added);
		for (id, edit) in edits {
			let Some(prefix) = self.prefixes.get_mut(&id) else {
				continue;
			};
			for path in &edit.remove {
				prefix.reads.remove(path);
			}
			prefix.reads.extend(edit.add.iter().cloned());
			let synced = prefix.synced;
			// Each mount a dropped or added read reaches reads, in place, what the reads it lies
			// beneath or above now read of its target, so what it reads before and after stays
			// told. One no read reaches goes, and one no read reached before starts.
			let mut fresh = self.mountable(&edit.add);
			let mut leaving = Vec::new();
			// Before its SYNCED, the prefix waits for what is read in place of what goes, the
			// session's key and the mounts alike, counted before the mounts that go release it.
			let mut waits = edit.add.len();
			for source in self.mounted.get(&id).cloned().into_iter().flatten() {
				let mount = self.mounts.get_mut(&source).expect("a mount of the prefix");
				let came = (fresh.iter().position(|(mounted, _)| mounted.same_mount(&mount.mount)))
					.map(|index| fresh.swap_remove(index).1)
					.unwrap_or_default();
				let went: Vec<(Path, Path)> = (edit.remove.iter())
					.filter_map(|read| mount.reads.remove_entry(read))
					.collect();
				if came.is_empty() && went.is_empty() {
					continue;
				}
				if came.is_empty() && mount.reads.is_empty() {
					// It names what it presents by the reads it had.
					mount.reads.extend(went);
					leaving.push(source);
					continue;
				}
				// Disjoint reads read distinct interests in one mount, so an interest both a read
				// that goes and one that comes read is one the mount keeps: a read above its mount
				// point and one at it both read the whole target.
				let mut remove: BTreeSet<Path> = went.into_iter().map(|(_, interest)| interest).collect();
				let mut add = BTreeSet::new();
				for (read, interest) in came {
					if !remove.remove(&interest) {
						add.insert(interest.clone());
					}
					mount.reads.insert(read, interest);
				}
				let moves = !remove.is_empty() || !add.is_empty();
				// Asked again for what it keeps, its next Synced follows all it queued before the
				// grant change, as the peer's next ANNOUNCE_OK and the prefix's SYNCED must.
				if add.is_empty() && (moves || !synced) {
					let kept = mount.reads.values().next().expect("it reads something").clone();
					remove.insert(kept.clone());
					add.insert(kept);
				}
				if add.is_empty() {
					continue;
				}
				let change = relay::Edit {
					remove: remove.into_iter().collect(),
					add: add.into_iter().collect(),
				};
				mount.syncing += change.add.len();
				mount.stream.reshape(change).map_err(|_| Error::ProtocolViolation)?;
				if moves {
					mount.holds = mount.holds.and(Holds::Main);
				}
				if !synced && !mount.holds.synced() {
					mount.holds = mount.holds.and(Holds::Synced);
					waits += 1;
				}
			}
			let holds = match synced {
				true => Holds::Main,
				false => Holds::Both,
			};
			waits += fresh.len();
			for (mounted, reads) in fresh {
				self.mount(id, mounted, reads, holds)?;
			}
			if !synced && let Some(prefix) = self.prefixes.get_mut(&id) {
				prefix.waiting += waits;
			}
			for source in leaving {
				let mount = self.unmount(source).expect("listed above");
				// Its initial set no longer holds the prefix back.
				if mount.holds.synced() {
					self.synced(writer, id, 1)?;
				}
				// It names what it presents at or beneath the deeper of each read and its mount
				// point, presenting a claim above the read at the read. No other key tells what lies
				// beneath a mount, so it ends now, before what the grant change starts.
				let named = (mount.reads.keys()).map(|read| match route::within(read, mount.mount.at()) {
					true => read,
					false => mount.mount.at(),
				});
				let named = self.told.within(named).into_iter();
				let gone: Vec<Named> = named.filter(|key| self.told.source(key) == Some(source)).collect();
				for key in gone {
					self.end(writer, &key, true)?;
				}
			}
		}
		self.main.flush();
		match added {
			0 => self.settle(writer),
			_ => Ok(()),
		}
	}

	/// Whether a later grant change is still to be put in effect: its reads come in before stale
	/// claims are brought in line or a prefix is certified, so neither follows a grant superseded
	/// already.
	fn pending_grant(&self) -> bool {
		self.regrant.is_some() || self.markers.iter().any(|marker| matches!(marker, Marker::Grant { .. }))
	}

	/// All a grant change reads is in: bring every claim in line with it, then send each
	/// SYNCED held back for it.
	fn settle(&mut self, writer: &mut Writer) -> Result<(), Error> {
		self.regranting = None;
		// A grant change that waited for this one is read now.
		self.regrant()?;
		if self.pending_grant() {
			return Ok(());
		}
		self.resync(writer)?;
		let ready: Vec<u64> = (self.unsynced.iter())
			.filter(|id| self.prefixes.get(id).is_some_and(|prefix| prefix.waiting == 0))
			.copied()
			.collect();
		for id in ready {
			self.synced(writer, id, 0)?;
		}
		Ok(())
	}

	/// Bring the claims a grant change left stale since the last time in line with it: those that
	/// go first, so a claim that moves ends before it starts again elsewhere.
	fn resync(&mut self, writer: &mut Writer) -> Result<(), Error> {
		let mut rest = Vec::new();
		for key in std::mem::take(&mut self.stale) {
			match self.told.get(&key) {
				// The node took it away since, and the peer's copy with it.
				None => {}
				Some(held) if held.sent.is_some() && !self.shows(&key.0) => self.sync(writer, &key, false)?,
				Some(_) => rest.push(key),
			}
		}
		for key in rest {
			self.sync(writer, &key, false)?;
		}
		Ok(())
	}

	/// `keys` of those answering the prefix with Prefix ID `id` sent their initial set:
	/// SYNCED goes out once every one has, and no grant change is still reading.
	fn synced(&mut self, writer: &mut Writer, id: u64, keys: usize) -> Result<(), Error> {
		let regranting = self.regranting.is_some() || self.pending_grant();
		// One the peer's edit in flight removes gets none: its edit retires the unsent claims
		// of that prefix's reads, even those queued before the SYNCED that would release it.
		let removing = (self.request.as_ref()).is_some_and(|request| request.remove.contains(&id));
		let Some(prefix) = (self.prefixes.get_mut(&id)).filter(|prefix| !prefix.synced && !removing) else {
			return Ok(());
		};
		prefix.waiting = prefix.waiting.saturating_sub(keys);
		if prefix.waiting > 0 || regranting {
			return Ok(());
		}
		prefix.synced = true;
		self.unsynced.remove(&id);
		writer.buffer(&Wire::Synced { prefix: id })
	}

	/// The node's route to `origin` changed: `None` ends it, and every claim under it.
	fn route(&mut self, writer: &mut Writer, origin: NodeName, offer: Option<relay::Offer>) -> Result<(), Error> {
		match offer {
			Some(mut offer) => {
				offer.min_rtt = None;
				if let Some(sent) = self.routes.get_mut(&origin) {
					if sent.offer == offer {
						return Ok(());
					}
					sent.offer = offer.clone();
				} else {
					let id = self.next_route;
					self.next_route += 1;
					self.routes.insert(
						origin,
						Routed {
							id,
							floor: 0,
							offer: offer.clone(),
							claims: HashMap::new(),
						},
					);
				}
				self.announced = true;
				writer.buffer(&Wire::Route { offer })
			}
			None => {
				let Some(sent) = self.routes.remove(&origin) else {
					return Ok(());
				};
				shrink(&mut self.routes);
				for announce in sent.claims.into_values() {
					self.encoder.end(announce.id);
				}
				writer.buffer(&Wire::RouteEnd { id: sent.id })
			}
		}
	}

	/// A batch of changes to `origin`'s claims, closed by its floor.
	fn claims(
		&mut self,
		writer: &mut Writer,
		origin: NodeName,
		changes: Vec<(node::Broadcast, Change)>,
		floor: route::Rev,
	) -> Result<(), Error> {
		let Some(sent) = self.routes.get_mut(&origin) else {
			return Ok(());
		};
		// A same-floor batch only refreshes observations that Lite 07 cannot encode.
		if floor == sent.floor {
			return Ok(());
		}
		sent.floor = floor;
		for (broadcast, change) in changes {
			match (sent.claims.get(&broadcast).map(|held| held.id), change) {
				(Some(id), Change::Live(claim)) => writer.buffer(&Wire::Change { id, claim })?,
				(None, Change::Live(claim)) => {
					// A routing peer's handle is rooted at the origin's own root.
					let (announce, suffix) = self.encoder.start(broadcast.0.clone());
					let identity = broadcast.1.clone();
					writer.buffer(&Wire::Start {
						suffix,
						identity,
						claim,
					})?;
					let announce = announce.expect("lite-07 assigns announce ids");
					let held = Announced {
						id: announce,
						_guard: self.origin.stats().egress(broadcast.0.clone()).announce(),
					};
					sent.claims.insert(broadcast, held);
				}
				(Some(id), change) => {
					sent.claims.remove(&broadcast);
					self.encoder.end(id);
					let lost = change == Change::Lost;
					writer.buffer(&Wire::End { id, lost })?;
				}
				// Never told, so nothing to end.
				(None, _) => {}
			}
		}
		shrink(&mut sent.claims);
		writer.buffer(&Wire::Floor {
			id: sent.id,
			revision: floor,
		})
	}

	/// The key `source` now shows the peer `change` of `broadcast`, as the origin names it.
	fn announce(
		&mut self,
		writer: &mut Writer,
		source: Source,
		(path, identity): node::Broadcast,
		change: Change,
	) -> Result<(), Error> {
		// Named as the handle names it: beneath the mount point for a mount, and never a
		// claim the origin holds beneath a mount for the session's own.
		let (named, change) = match self.mounts.get(&source).map(|mount| &mount.mount) {
			Some(mount) => {
				let Some(named) = mount.name(&path) else {
					return Ok(());
				};
				(named, change)
			}
			None if self.origin.shadows(&path) => return Ok(()),
			None => (path, change),
		};
		let key = (named, identity);
		match change {
			Change::Live(claim) => {
				let changed = self.told.insert(&key, source, claim);
				self.sync(writer, &key, changed)
			}
			// Ended where the node says, so a presentation a grant change moves ends before
			// it starts again elsewhere: a peer filing both at one path keeps the new one.
			change if self.told.source(&key) == Some(source) => self.end(writer, &key, change == Change::Lost),
			// Another key shows it now, as when a mount took its place.
			_ => Ok(()),
		}
	}

	/// How many segments the peer's path for the absolute `path` has: the most a claim shown
	/// there can be above it, since a claim above the handle's root covers the whole of what
	/// the peer sees.
	fn depth(&self, path: &Path) -> u64 {
		path.parts().count().saturating_sub(self.origin.root().parts().count()) as u64
	}

	/// Whether the peer is shown the claim at the absolute `path`: the permit and this
	/// handle allow some path it covers, the same one, which prefixes always meet as one
	/// whole subtree.
	fn shows(&self, path: &Path) -> bool {
		let Some((_, prefix)) = self.region(path) else {
			return false;
		};
		let within = prefix.path.as_ref().and_then(|prefix| path.strip_prefix(prefix));
		let (Some(suffix), Some(relative)) = (within, path.strip_prefix(self.origin.root())) else {
			return false;
		};
		(prefix.hidden || !suffix.is_hidden()) && self.origin.reaches(path) && self.shown.overlaps(relative.as_str())
	}

	/// Whether the claim `key`, told by `source`, serves a path the peer may ask for: only one
	/// through a handle limited to exact paths may serve none, as a covering listing shows it. One
	/// through a mount is judged where the origin holds it, as the listing through that mount
	/// judges it. `None` while the origin holds no route of it, which is shown until it does.
	fn serves(&self, source: Source, key: &Named) -> Option<bool> {
		match self.mounts.get(&source) {
			Some(mount) => match mount.mount.resolve(&key.0) {
				Some(path) => self.origin.serves(&path, &key.1, Some(&mount.mount)),
				None => Some(false),
			},
			None => self.origin.serves(&key.0, &key.1, None),
		}
	}

	/// Whether the origin still holds the claim `key` itself, not just others of its identity.
	fn holds(&self, key: &Named) -> bool {
		let Some(Held { source, claim, .. }) = self.told.get(key) else {
			return false;
		};
		let path = match self.mounts.get(source) {
			Some(mount) => mount.mount.resolve(&key.0),
			None => Some(key.0.clone()),
		};
		path.is_some_and(|path| self.origin.holds(&path, &key.1, claim.item.above))
	}

	/// Judge again the told claims the origin's route changes may move, however the node told
	/// them. The node reports only a claim's own changes, while what serves it is every route of
	/// its identity covering it.
	pub(in crate::lite) fn poll_limited(
		&mut self,
		writer: &mut Writer,
		waiter: &kio::Waiter,
	) -> Poll<Result<(), Error>> {
		// A routing peer is told every claim, whatever it serves.
		if self.withdrawn || self.routing {
			return Poll::Pending;
		}
		loop {
			let keys = match ready!(self.limited.poll(waiter)) {
				origin::Affected::Filings(filings) => (filings.iter())
					.flat_map(|(identity, at)| self.beneath(identity, at))
					.collect(),
				origin::Affected::All => self.told.all(),
			};
			self.recheck(writer, keys)?;
		}
	}

	/// The told claims of `identity` that a route filed at the absolute, origin-side `at` covers.
	fn beneath(&self, identity: &Identity, at: &Path) -> Vec<Named> {
		let Some(copies) = self.told.identities.get(identity) else {
			return Vec::new();
		};
		// Each key names what it told its own way: a route above a mount's target covers all of it.
		let mounts = self.mounts.iter().filter_map(|(source, mount)| {
			let named = match mount.mount.resolve(mount.mount.at())?.has_prefix(at) {
				true => mount.mount.at().clone(),
				false => mount.mount.name(at)?,
			};
			Some((*source, named))
		});
		std::iter::once((MAIN, at.clone()))
			.chain(mounts)
			.flat_map(|(source, region)| {
				(copies.within(&region).map(|path| (path.clone(), identity.clone())))
					.filter(|key| self.told.source(key) == Some(source))
					.collect::<Vec<_>>()
			})
			.collect()
	}

	/// Bring the told claims `keys` in line with whether each serves the peer: those that go first,
	/// as in [`Self::resync`].
	fn recheck(&mut self, writer: &mut Writer, keys: BTreeSet<Named>) -> Result<(), Error> {
		let (mut gone, mut came) = (Vec::new(), Vec::new());
		for key in keys {
			// One a grant change left stale is judged once that is read.
			if self.stale.contains(&key) {
				continue;
			}
			let Some(held) = self.told.get(&key) else {
				continue;
			};
			match (self.serves(held.source, &key), held.sent.is_some()) {
				// One the origin let go of is ended by the node, which says whether it was withdrawn.
				(Some(false), true) if self.holds(&key) => gone.push(key),
				(Some(true), false) => came.push(key),
				// Unchanged, or no longer held: the node says whether it left.
				_ => {}
			}
		}
		for key in gone.into_iter().chain(came) {
			self.sync(writer, &key, false)?;
		}
		Ok(())
	}

	/// Bring the peer's copy of the told claim `key` in line with what the answer shows of it,
	/// `changed` when the node just told the claim otherwise (see [`Told::insert`]). A copy that goes
	/// is lost, not ended: the claim is still told, so its publisher never ended it.
	fn sync(&mut self, writer: &mut Writer, key: &Named, changed: bool) -> Result<(), Error> {
		let Some(source) = self.told.source(key) else {
			return Ok(());
		};
		let serves = self.serves(source, key) != Some(false);
		if !serves && let Some(copies) = self.told.identities.get_mut(&key.1) {
			copies.hold.get_or_insert_with(|| self.limited.hold(&key.1));
		}
		let shown = serves && self.shows(&key.0);
		// A claim above a mount's target covers all of the mount, so as the handle names it,
		// it is no more above the path than the mount point is.
		let depth = self.depth(&key.0);
		let mount = self.mounts.get(&source).map(|mount| mount.mount.beneath(&key.0));
		let most = mount.unwrap_or(depth).min(depth);
		let held = self.told.get_mut(key).expect("told above");
		let above = held.claim.item.above.min(most);
		let present = |claim: &Claim| {
			let mut claim = claim.clone();
			claim.item.above = above;
			claim
		};
		match (&mut held.sent, shown) {
			(None, true) => {
				// The peer names every claim from the session's root.
				let relative = (key.0.strip_prefix(self.origin.root())).expect("shown claims are under the root");
				tracing::debug!(route = %key.0, "announce");
				let (announce, suffix) = self.encoder.start(relative);
				writer.buffer(&Wire::Start {
					suffix,
					identity: key.1.clone(),
					claim: present(&held.claim),
				})?;
				let announce = Announced {
					id: announce.expect("lite-07 assigns announce ids"),
					_guard: self.origin.stats().egress(key.0.clone()).announce(),
				};
				held.sent = Some(Sent { announce, above });
				self.announced = true;
			}
			(Some(sent), true) => {
				if changed || sent.above != above {
					writer.buffer(&Wire::Change {
						id: sent.announce.id,
						claim: present(&held.claim),
					})?;
					sent.above = above;
				}
			}
			(sent @ Some(_), false) => {
				let id = sent.take().expect("matched above").announce.id;
				writer.buffer(&Wire::End { id, lost: true })?;
				self.encoder.end(id);
			}
			(None, false) => {}
		}
		Ok(())
	}

	/// The node no longer tells the claim `key`: end the peer's copy, if it holds one, as `lost`
	/// unless its publisher ended it.
	fn end(&mut self, writer: &mut Writer, key: &Named, lost: bool) -> Result<(), Error> {
		let Some(sent) = self.told.remove(key).and_then(|held| held.sent) else {
			return Ok(());
		};
		let id = sent.announce.id;
		writer.buffer(&Wire::End { id, lost })?;
		self.encoder.end(id);
		Ok(())
	}
}

#[cfg(any(test, feature = "_fuzz"))]
impl Answer {
	/// An answer on a session of its own to the origin's node, whose peer asked for
	/// nothing yet.
	pub(in crate::lite) fn alone(origin: origin::Consumer) -> Self {
		Self::alone_on(origin, crate::auth::Link::new(false))
	}

	/// [`Self::alone`], on the session `auth`.
	pub(in crate::lite) fn alone_on(origin: origin::Consumer, auth: crate::auth::Link) -> Self {
		let port = relay::Port {
			min_rtt: None,
			cost: 1,
			priority: 0,
			upstream: false,
			local: false,
			view_local: false,
			reach: true,
			role: relay::Role::Scoped(Vec::new()),
		};
		let main = origin.route_node().connect(crate::route::session_tag(), port).unwrap();
		Self::new(Arc::new(origin), auth, Arc::new(main), Slots::default(), false)
	}

	/// Send everything the node queued for the peer.
	pub(in crate::lite) fn drain(&mut self, writer: &mut Writer) -> Result<(), Error> {
		let waiter = kio::Waiter::noop();
		self.main.flush();
		loop {
			self.poll_charge(&waiter)?;
			if let Poll::Ready(res) = self.poll_limited(writer, &waiter) {
				res?;
			}
			if !self.holding()
				&& let Some(msg) = self.main.try_wire()
			{
				self.output(writer, msg)?;
				continue;
			}
			match self.poll_mounts(writer, &waiter) {
				Poll::Ready(res) => res?,
				Poll::Pending => return Ok(()),
			}
		}
	}
}

/// A lite-07 peer's ANNOUNCE_REQUEST edits against the prefixes it already holds, for the
/// `claims` bench: each edit removes the oldest prefix and adds a fresh one, so the set keeps
/// its size and an edit's cost shows up as a slope over it.
#[cfg(feature = "_fuzz")]
pub struct RequestBench {
	answer: Answer,
	writer: Writer,
	peer: crate::transport::memory::Session,
	/// What the peer reads its answers on, once the first is sent.
	reader: Option<crate::transport::memory::RecvStream>,
	/// The live Prefix IDs, oldest first.
	live: VecDeque<u64>,
	/// The Prefix ID the next added prefix takes.
	next: u64,
	/// How many names the prefixes cycle through: twice those held, so an added one is never
	/// held already and names stay short.
	ring: u64,
	_origin: origin::Producer,
}

#[cfg(feature = "_fuzz")]
impl RequestBench {
	/// A peer holding `prefixes` prefixes, added over as many edits as fit a message each.
	pub fn new(prefixes: usize) -> Self {
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let session = crate::driver::Transport::new(local);
		#[expect(clippy::panic, reason = "the benchmark uses synchronous in-memory streams")]
		let Poll::Ready(Ok(stream)) = session.poll_open_uni(
			&mut Default::default(),
			&kio::Waiter::noop(),
			crate::transport::poll::SendOptions::default(),
		) else {
			panic!("a memory stream opens at once");
		};
		let config = crate::origin::Config::default();
		let (origin, driver) = crate::origin::Producer::new(config);
		// Never polled: the answer's work on the table is synchronous.
		std::mem::forget(driver);
		let mut this = Self {
			answer: Answer::alone(origin.consume()),
			writer: Writer::new(stream, Version::Lite07),
			peer,
			reader: None,
			live: VecDeque::new(),
			next: 0,
			ring: 2 * prefixes as u64,
			_origin: origin,
		};
		let mut size = lite::RequestSize::new(Version::Lite07);
		let mut add = Vec::new();
		for _ in 0..prefixes {
			let prefix = this.prefix(this.next + add.len() as u64);
			size.add(&prefix);
			if !size.fits() {
				this.edit(Vec::new(), std::mem::take(&mut add));
				size = lite::RequestSize::new(Version::Lite07);
				size.add(&prefix);
			}
			add.push(prefix);
		}
		this.edit(Vec::new(), add);
		this
	}

	/// Remove the oldest prefix and add a fresh one, in one edit.
	pub fn churn(&mut self) {
		let oldest = self.live.pop_front().expect("a live prefix");
		self.edit(vec![oldest], vec![self.prefix(self.next)]);
	}

	fn prefix(&self, n: u64) -> Path {
		// Short, so the most prefixes fit the one message the whole set must.
		Path::new(&format!("{:x}", n % self.ring)).expect("a valid path")
	}

	fn edit(&mut self, remove: Vec<u64>, add: Vec<Path>) {
		use crate::transport::poll::{RecvStream as _, Session as _};
		let added = add.len() as u64;
		let add = add.into_iter().map(|prefix| (prefix, false)).collect();
		self.answer.request(false, remove, add).expect("a valid edit");
		self.answer.drain(&mut self.writer).expect("the answer sends");
		let waiter = kio::Waiter::noop();
		assert!(self.writer.poll_flush(&waiter).is_ready(), "the peer reads everything");
		let reader = match &mut self.reader {
			Some(reader) => reader,
			None => {
				#[expect(clippy::panic, reason = "the benchmark uses synchronous in-memory streams")]
				let Poll::Ready(Ok(reader)) = self.peer.poll_accept_uni(&waiter) else {
					panic!("the answer's stream arrives at once");
				};
				self.reader.insert(reader)
			}
		};
		while let Poll::Ready(Ok(Some(_))) = reader.poll_read_chunk(&waiter, usize::MAX) {}
		self.live.extend(self.next..self.next + added);
		self.next += added;
	}
}

/// A lite-07 peer reading the root whose grant moves while it holds `claims` claims, each at a
/// path of its own beneath `a/live`, for the `claims` bench.
#[cfg(feature = "_fuzz")]
pub struct GrantBench {
	answer: Answer,
	auth: crate::auth::Link,
	writer: Writer,
	peer: crate::transport::memory::Session,
	/// What the peer reads its answers on, once the first is sent.
	reader: Option<crate::transport::memory::RecvStream>,
	/// The origin the peer reads, which other peers may share.
	_held: std::rc::Rc<(origin::Producer, origin::Driver, Vec<origin::Route>)>,
}

#[cfg(feature = "_fuzz")]
impl GrantBench {
	/// Read the region the benchmark token adds and drops.
	pub(in crate::lite) fn listen(auth: crate::auth::Link) -> Self {
		let mut bench = Self::session(auth, 0, None);
		bench
			.answer
			.request(false, Vec::new(), vec![(Path::new("x").unwrap(), false)])
			.unwrap();
		bench.drain();
		bench
	}

	pub(in crate::lite) fn refresh(&mut self) {
		self.answer.poll_permit(&kio::Waiter::noop()).unwrap();
		self.drain();
	}

	/// A peer reading the root whose `tokens` tokens each grant `t/<n>`, all beneath a mount at
	/// `t`, which one key reads every region of: each call adds or drops one more region
	/// beneath it, `t/x`. The rest stay read as they were, so the cost should not grow with them.
	pub fn regions(tokens: usize) -> impl FnMut() {
		let mut tokens = crate::auth::TokenBench::new(tokens, "t/x", true);
		let mut bench = Self::session(tokens.link.clone(), 0, Some(("t", "s")));
		bench
			.answer
			.request(false, Vec::new(), vec![(Path::empty(), false)])
			.expect("a valid edit");
		bench.drain();
		assert_eq!(bench.answer.mounts.len(), 1, "one key reads the mount");
		move || {
			tokens.regrant();
			bench.refresh();
		}
	}

	/// A peer granted `x`, which adds `prefixes` prefixes in one edit, as many as fit one message,
	/// and while that edit is in flight sees the grant drop `x` or add it back, then removes them
	/// again: the cost should grow with the prefixes no faster than the edits themselves.
	pub fn pending(prefixes: usize) -> impl FnMut() {
		let mut tokens = crate::auth::TokenBench::new(1, "x", true);
		let mut bench = Self::session(tokens.link.clone(), 0, None);
		assert!(!bench.answer.regions.is_empty(), "the token grants a region");
		let add: Vec<(Path, bool)> = (0..prefixes)
			.map(|n| (Path::new(&format!("{n:x}")).expect("a valid path"), false))
			.collect();
		let mut next = 0;
		move || {
			bench
				.answer
				.request(false, Vec::new(), add.clone())
				.expect("a valid edit");
			tokens.regrant();
			bench
				.answer
				.poll_permit(&kio::Waiter::noop())
				.expect("the grant changes");
			bench.drain();
			let remove = (next..next + prefixes as u64).collect();
			next += prefixes as u64;
			bench.answer.request(false, remove, Vec::new()).expect("a valid edit");
			bench.drain();
		}
	}

	/// A session presenting the supplied credentials, reading the origin through a mount
	/// `(at, target)` if given.
	fn session(auth: crate::auth::Link, claims: usize, mount: Option<(&str, &str)>) -> Self {
		let held = std::rc::Rc::new(Self::origin(claims));
		let consumer = match mount {
			Some((at, target)) => held.0.mount(at, target).expect("a valid mount").consume(),
			None => held.0.consume(),
		};
		Self::reading(auth, consumer, held)
	}

	/// An origin holding `claims` claims, each at a path of its own beneath `a/live`.
	fn origin(claims: usize) -> (origin::Producer, origin::Driver, Vec<origin::Route>) {
		let (origin, driver) = crate::origin::Producer::new(crate::origin::Config::default());
		let routes = (0..claims)
			.map(|n| {
				let options = crate::origin::RouteOptions::default().with_identity(Identity::random(), 0);
				origin
					.route(format!("a/live/{n:x}").as_str(), options)
					.expect("the claim is routed")
			})
			.collect();
		(origin, driver, routes)
	}

	/// A session presenting the supplied credentials, reading `consumer` of the origin `held`.
	fn reading(
		auth: crate::auth::Link,
		consumer: origin::Consumer,
		held: std::rc::Rc<(origin::Producer, origin::Driver, Vec<origin::Route>)>,
	) -> Self {
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let session = crate::driver::Transport::new(local);
		#[expect(clippy::panic, reason = "the benchmark uses synchronous in-memory streams")]
		let Poll::Ready(Ok(stream)) = session.poll_open_uni(
			&mut Default::default(),
			&kio::Waiter::noop(),
			crate::transport::poll::SendOptions::default(),
		) else {
			panic!("a memory stream opens at once");
		};
		Self {
			answer: Answer::alone_on(consumer, auth.clone()),
			auth,
			writer: Writer::new(stream, Version::Lite07),
			peer,
			reader: None,
			_held: held,
		}
	}

	/// `sessions` peers of one origin, each told `claims` claims and limited to exact `room/a/b`.
	/// Each call starts or stops limiting the route at `room` to its own path, so every peer is
	/// told, or loses, its claim and the one beneath it of the same identity: the cost should grow
	/// with the peers, and not with the claims that stay as they are.
	pub fn limited(sessions: usize, claims: usize) -> impl FnMut() {
		let held = std::rc::Rc::new(Self::origin(claims));
		let paths = ["room", "room/a", "room/a/b"].map(|path| Path::new(path).expect("a valid path"));
		let info = {
			let identity = Identity::random();
			move |above| {
				let lane = origin::Lane {
					above,
					..Default::default()
				};
				origin::RouteInfo::new()
					.with_identity(identity.clone(), 0)
					.with_lane(lane)
			}
		};
		let exact = held.0.scope_exact("", &paths).expect("a valid scope");
		let alone = exact.forward("room/a", info(1)).expect("the claim is routed");
		let covering = exact.forward("room", info(0)).expect("the claim is routed");
		let consumer = (held.0.consume().scope_exact("", &paths[2..])).expect("a valid scope");
		let mut peers: Vec<Self> = (0..sessions)
			.map(|_| {
				let mut peer = Self::reading(crate::auth::Link::new(false), consumer.clone(), held.clone());
				(peer.answer.request(false, Vec::new(), vec![(Path::empty(), false)])).expect("a valid edit");
				peer.drain();
				assert_eq!(peer.answer.told.all().len(), claims + 2, "the node tells every claim");
				peer
			})
			.collect();
		let mut above = 0;
		move || {
			let _alone = &alone;
			above ^= 1;
			covering.update(info(above)).expect("the claim is routed");
			held.0.consume().route_node();
			for peer in &mut peers {
				peer.drain();
				assert_eq!(peer.answer.encoder.held(), if above == 0 { 2 } else { 0 });
			}
		}
	}

	/// `viewers` peers of one origin holding `broadcasts` broadcasts. The call connects each peer and
	/// tells it every broadcast, returning them all, so the heap the call retains is what listing the
	/// broadcasts costs: each session's own state and its table on the origin's route node.
	pub fn listing(viewers: usize, broadcasts: usize) -> impl FnOnce() -> Vec<Self> {
		let held = std::rc::Rc::new(Self::origin(broadcasts));
		// File every broadcast on the route node now, so the call pays only for its viewers.
		held.0.consume().route_node();
		move || {
			(0..viewers)
				.map(|_| {
					let mut peer = Self::reading(crate::auth::Link::new(false), held.0.consume(), held.clone());
					(peer.answer.request(false, Vec::new(), vec![(Path::empty(), false)])).expect("a valid edit");
					peer.drain();
					assert_eq!(peer.answer.encoder.held(), broadcasts, "the peer is sent every claim");
					peer
				})
				.collect()
		}
	}

	/// A peer granted `a`, sent every claim.
	pub fn new(claims: usize) -> Self {
		let auth = crate::auth::Link::new(false);
		auth.handle().authorize(&Self::grant(&["a"]));
		let mut this = Self::session(auth, claims, None);
		this.answer
			.request(false, Vec::new(), vec![(Path::empty(), false)])
			.expect("a valid edit");
		this.drain();
		assert_eq!(this.answer.encoder.held(), claims, "the peer is sent every claim");
		this.regrant(&[]);
		assert_eq!(this.answer.encoder.held(), 0, "the revoked claims end");
		this.regrant(&["a/live"]);
		assert_eq!(
			this.answer.encoder.held(),
			claims,
			"the narrower grant still shows every claim"
		);
		this.regrant(&["a"]);
		this
	}

	/// Revoke the grant of `a`, ending every claim, then restore it, starting each again.
	pub fn revoke(&mut self) {
		self.regrant(&[]);
		self.regrant(&["a"]);
	}

	/// Narrow the grant from `a` to `a/live` and widen it back: both show every claim, so
	/// nothing is sent, and each change reshapes the read in place.
	pub fn narrow(&mut self) {
		self.regrant(&["a/live"]);
		self.regrant(&["a"]);
	}

	/// What the peer may subscribe to: `regions`.
	fn grant(regions: &[&str]) -> crate::auth::Grant {
		let mut grant = crate::auth::Grant::default();
		grant.subscribe = (regions.iter())
			.map(|region| crate::Prefix::try_from(*region).expect("a valid prefix"))
			.collect();
		grant
	}

	fn regrant(&mut self, regions: &[&str]) {
		self.auth.handle().authorize(&Self::grant(regions));
		self.answer
			.poll_permit(&kio::Waiter::noop())
			.expect("the grant changes");
		self.drain();
	}

	/// Send everything queued, and read it as the peer.
	fn drain(&mut self) {
		use crate::transport::poll::{RecvStream as _, Session as _};
		self.answer.drain(&mut self.writer).expect("the answer sends");
		let waiter = kio::Waiter::noop();
		assert!(self.writer.poll_flush(&waiter).is_ready(), "the peer reads everything");
		let reader = match &mut self.reader {
			Some(reader) => reader,
			None => {
				#[expect(clippy::panic, reason = "the benchmark uses synchronous in-memory streams")]
				let Poll::Ready(Ok(reader)) = self.peer.poll_accept_uni(&waiter) else {
					panic!("the answer's stream arrives at once");
				};
				self.reader.insert(reader)
			}
		};
		while let Poll::Ready(Ok(Some(_))) = reader.poll_read_chunk(&waiter, usize::MAX) {}
	}
}

#[cfg(test)]
mod tests;
