//! [`Allocator::lowest`] over connections that come and go.
//!
//! A [`Set`] holds its members and which reservations follow it; each reservation's
//! [`Links`] holds one claim per connection it reaches through its sets. Any change to a
//! set has every follower walk its sets again and settle its claims on what it finds, so
//! a connection reached several ways is claimed once, for as long as any way remains.
//!
//! Locks nest one way: [`NESTING`], then a reservation's [`Links`], then a [`Set`] or a
//! connection's registry. A [`Set`]'s is never held while taking another lock, and
//! dividing (which reads tracks) happens on a [`View`], with none of these held.

use std::{
	collections::{BTreeMap, btree_map},
	sync::{Arc, LazyLock, Weak},
	task::Poll,
};

use super::{
	Allocator, Claim, Combined, Consumer, Divider, Fold, Inner, Kind, Rate, Share, Source, next_id, poll_lowest,
};
use crate::track;

/// Orders changes to what the sets nest and to their target overrides, so no two threads
/// can close a cycle between them, nor leave a member on an override its set replaced.
static NESTING: LazyLock<kio::Mutex<()>> = LazyLock::new(kio::Mutex::default);

/// A set of connections to publish over at once, which [`Allocator::lowest`] fixes up front
/// and this lets come and go, as a listener's do.
///
/// Hand [`allocator`](Self::allocator) to the senders and [`add`](Self::add) each connection
/// for as long as the returned [`Member`] lives. A reservation, whenever it was made, claims
/// on every member there is and follows the lowest slice among the ones reading its track, or
/// the highest among them all while nobody reads it, exactly as [`Allocator::lowest`] does.
///
/// While no member has an estimate, reservations report `None`, telling a sender to hold its
/// rate until one does, unless something other than a member reads the track, when they report
/// their ceiling. Clones share one set. Once the last is dropped nothing more can join:
/// the members there are keep counting until they leave, and then reservations report the
/// estimate as gone.
#[derive(Clone)]
pub struct Lowest(Arc<Handle>);

impl Lowest {
	/// A set with no members.
	pub fn new() -> Self {
		Self::default()
	}

	/// The allocator to reserve on, following whichever members the set has.
	///
	/// Holding it doesn't keep the set open.
	pub fn allocator(&self) -> Allocator {
		Allocator(Kind::Lowest(Arc::new(Combined {
			dividers: Vec::new(),
			sets: vec![Nested {
				set: self.0.0.clone(),
				cap: false,
			}],
		})))
	}

	/// Follow `allocator`'s connection until the returned [`Member`] is dropped.
	///
	/// Every live reservation has claimed on it by the time this returns. A connection added
	/// more than once, directly or through other sets, still counts once, until the last
	/// [`Member`] covering it is dropped.
	///
	/// An allocator that already follows this set, such as its own, would divide itself, so
	/// adding it does nothing and its [`Member`] is inert.
	pub fn add(&self, allocator: Allocator) -> Member {
		let set = &self.0.0;
		let (id, followers) = {
			let _nesting = NESTING.lock();
			if set.reached_by(&allocator) {
				return Member(None);
			}
			let (id, target, followers) = {
				let mut members = set.0.lock();
				let id = members.next_id;
				members.next_id += 1;
				members.allocators.insert(id, allocator.clone());
				(id, members.target, members.followers())
			};
			if target.is_some() {
				allocator.retarget(target);
			}
			(id, followers)
		};
		settle(followers);
		Member(Some((set.clone(), id)))
	}

	/// Probe every member up to `target` instead of the sum of its reservations, or `None` to
	/// follow them again. Members added later take the override too.
	///
	/// See [`Allocator::set_target`]. A member that leaves keeps the target it was last given.
	/// With no override set, [`add`](Self::add) leaves a member's own alone.
	pub fn set_target(&self, target: Option<Rate>) {
		let _nesting = NESTING.lock();
		self.0.0.retarget(target);
	}
}

#[cfg(test)]
impl Lowest {
	/// How many reservations the set would tell of a change.
	pub(super) fn followers(&self) -> usize {
		self.0.0.0.lock().followers.len()
	}
}

impl Default for Lowest {
	fn default() -> Self {
		Self(Arc::new(Handle(Set(kio::Lock::new(Members {
			open: true,
			target: None,
			next_id: 0,
			allocators: BTreeMap::new(),
			followers: BTreeMap::new(),
		})))))
	}
}

impl std::fmt::Debug for Lowest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Lowest")
			.field("members", &self.0.0.0.lock().allocators.len())
			.finish()
	}
}

/// What every clone of a [`Lowest`] shares, closing its set to new members on drop.
struct Handle(Set);

impl Drop for Handle {
	fn drop(&mut self) {
		let followers = {
			let mut members = self.0.0.lock();
			members.open = false;
			members.followers()
		};
		settle(followers);
	}
}

/// One connection's place in a [`Lowest`], which it leaves when this is dropped.
///
/// Leaving releases what every reservation claimed on the connection, unless another
/// [`Member`] covers it too.
#[must_use = "a dropped Member leaves the set, so reservations stop following its connection"]
pub struct Member(Option<(Set, u64)>);

impl Drop for Member {
	fn drop(&mut self) {
		let Some((set, id)) = self.0.take() else {
			return;
		};
		// Held until its claims are released, since it may be all that holds the registry.
		let (_left, followers) = {
			let mut members = set.0.lock();
			(members.allocators.remove(&id), members.followers())
		};
		settle(followers);
	}
}

/// The members of a [`Lowest`], shared with the allocators minted from it.
#[derive(Clone)]
struct Set(kio::Lock<Members>);

struct Members {
	/// Whether a [`Lowest`] handle remains, so members can still join.
	open: bool,
	/// The override every member was given, and later ones will be.
	target: Option<Rate>,
	next_id: u64,
	/// Each [`Member`]'s allocator, in the order they joined.
	allocators: BTreeMap<u64, Allocator>,
	/// The reservations reaching this set, by [`Links::id`]: a member claims for them in the
	/// order they were made, as one there all along did.
	followers: BTreeMap<u64, Weak<Links>>,
}

impl Members {
	/// The live followers, to [`settle`] once the lock is released.
	fn followers(&self) -> Vec<Arc<Links>> {
		self.followers.values().filter_map(Weak::upgrade).collect()
	}
}

/// Have each follower catch up with its sets.
fn settle(followers: Vec<Arc<Links>>) {
	for follower in followers {
		follower.settle();
	}
}

impl Set {
	/// Whether following `allocator` leads back to this set.
	fn reached_by(&self, allocator: &Allocator) -> bool {
		let mut reached = Vec::new();
		allocator.reach(&mut reached);
		let mut at = 0;
		while let Some(set) = reached.get(at).cloned() {
			if set.0.is_clone(&self.0) {
				return true;
			}
			at += 1;
			let members: Vec<Allocator> = set.0.lock().allocators.values().cloned().collect();
			for member in members {
				member.reach(&mut reached);
			}
		}
		false
	}

	/// Add this set to `sets` unless it is there already.
	fn insert(&self, sets: &mut Vec<Set>) {
		if !sets.iter().any(|known| known.0.is_clone(&self.0)) {
			sets.push(self.clone());
		}
	}

	/// Override every member's target and remember it, with [`NESTING`] held.
	fn retarget(&self, target: Option<Rate>) {
		let members: Vec<Allocator> = {
			let mut members = self.0.lock();
			members.target = target;
			members.allocators.values().cloned().collect()
		};
		for member in members {
			member.retarget(target);
		}
	}
}

/// [`Allocator::set_target`].
pub(super) fn set_target(allocator: &Allocator, target: Option<Rate>) {
	let _nesting = NESTING.lock();
	allocator.retarget(target);
}

impl Allocator {
	/// Override every connection's target, with [`NESTING`] held.
	fn retarget(&self, target: Option<Rate>) {
		for divider in self.dividers() {
			if !divider.cap && divider.retarget(target).is_err() {
				unreachable!("an allocator's registry has no limit")
			}
		}
		for nested in self.sets() {
			if !nested.cap {
				nested.set.retarget(target);
			}
		}
	}

	/// Add every set this follows directly, or divides a slice of, to `sets`.
	fn reach(&self, sets: &mut Vec<Set>) {
		for nested in self.sets() {
			nested.set.insert(sets);
		}
		for divider in self.dividers() {
			if let Source::Held(estimate) = &divider.estimate {
				estimate.reach(sets);
			}
		}
	}
}

impl Consumer {
	/// Add every set this reads a slice of to `sets`.
	fn reach(&self, sets: &mut Vec<Set>) {
		let shares = match &self.inner {
			Inner::Share(share) => std::slice::from_ref(&**share),
			Inner::Lowest(shares) => shares,
			Inner::Following(following) => {
				for nested in &following.links.roots {
					nested.set.insert(sets);
				}
				&following.shares
			}
			Inner::Whole(_) | Inner::Unavailable => return,
		};
		for share in shares {
			share.estimate.reach(sets);
		}
	}
}

/// A [`Set`] an allocator follows.
#[derive(Clone)]
pub(super) struct Nested {
	set: Set,
	/// Whether its members only cap the others; see [`Allocator::capped`].
	cap: bool,
}

impl Nested {
	/// This set as followed through something that is itself a cap when `cap`.
	pub(super) fn within(&self, cap: bool) -> Self {
		Self {
			set: self.set.clone(),
			cap: self.cap || cap,
		}
	}

	/// Add this to `sets` unless it is there already.
	pub(super) fn insert(self, sets: &mut Vec<Nested>) {
		let known = |known: &Nested| known.cap == self.cap && known.set.0.is_clone(&self.set.0);
		if !sets.iter().any(known) {
			sets.push(self);
		}
	}
}

/// A reservation's claims on the members of the sets it follows, released on drop.
pub(super) struct Dynamic(Arc<Links>);

impl Dynamic {
	/// The slice followed right now.
	pub(super) fn rate(&self) -> Option<Rate> {
		self.0.fold(|_| false).rate()
	}

	/// Follow the claims as they come and go.
	pub(super) fn consume(&self) -> Following {
		let View {
			generation,
			shares,
			vacant,
		} = self.0.view();
		Following {
			links: self.0.clone(),
			generation,
			shares: shares.to_vec(),
			vacant,
		}
	}

	/// Change the ceiling of every claim, and of the ones made later.
	pub(super) fn update(&self, max: Rate) {
		let mut state = self.0.state.lock();
		state.max = max;
		for link in state.links.values() {
			link.claim.update(max);
		}
		if let Vacant::Open(ceiling) = &mut state.view.vacant {
			*ceiling = Some(max);
			state.view.generation += 1;
		}
	}
}

impl Drop for Dynamic {
	fn drop(&mut self) {
		let mut state = self.0.state.lock();
		state.released = true;
		// The shares stay for the consumers, which read `None` through them as any
		// released reservation's do.
		for link in state.links.values() {
			link.claim.release();
		}
		if let Vacant::Open(ceiling) = &mut state.view.vacant {
			*ceiling = None;
			state.view.generation += 1;
		}
	}
}

/// What a reservation follows, shared with its consumers and known to every set it reaches.
pub(super) struct Links {
	id: u64,
	track: track::Demand,
	/// The sets the reservation was made on.
	roots: Vec<Nested>,
	state: kio::Shared<State>,
}

struct State {
	/// The ceiling to claim on a connection that joins.
	max: Rate,
	/// Whether the reservation was dropped, so a connection that joins is not claimed on.
	released: bool,
	/// By [`Divider::id`].
	links: BTreeMap<u64, Link>,
	/// Every set reached, each of which has this as a follower.
	sets: Vec<Nested>,
	view: View,
}

/// One connection's claim.
struct Link {
	claim: Claim,
	/// The [`Divider::estimate_id`] claimed of.
	estimate_id: u64,
	/// For a connection fixed by the allocator rather than reached through a set, whether
	/// that made it a cap.
	fixed: Option<bool>,
	/// Whether the walk under way has found it.
	found: bool,
}

/// The connections a reservation follows, copied out so that dividing holds no lock of theirs.
#[derive(Clone)]
pub(super) struct View {
	/// Bumped whenever the rest may have changed.
	generation: u64,
	shares: Arc<[Share]>,
	vacant: Vacant,
}

/// What a reservation reports once none of its connections is left.
#[derive(Copy, Clone)]
enum Vacant {
	/// Another can still join. Until then, the reservation's ceiling while anyone reads the
	/// track, or `None` once it is released.
	Open(Option<Rate>),
	/// None can, so nothing ever will be.
	Closed,
}

impl Links {
	/// Follow `track` on the claims already made on fixed connections, and on every member of `sets`.
	pub(super) fn follow<'a>(
		track: &track::Demand,
		max: Rate,
		fixed: impl Iterator<Item = (Claim, &'a Divider)>,
		sets: &[Nested],
	) -> Dynamic {
		let links = fixed
			.map(|(claim, divider)| {
				let link = Link {
					claim,
					estimate_id: divider.estimate_id,
					fixed: Some(divider.cap),
					found: false,
				};
				(divider.id, link)
			})
			.collect();
		let links = Arc::new(Self {
			id: next_id(),
			track: track.clone(),
			roots: sets.to_vec(),
			state: kio::Shared::new(State {
				max,
				released: false,
				links,
				sets: Vec::new(),
				view: View {
					generation: 0,
					shares: Arc::default(),
					vacant: Vacant::Closed,
				},
			}),
		});
		links.settle();
		Dynamic(links)
	}

	/// Claim on exactly the connections the sets lead to now.
	///
	/// Whichever change to a set this follows is seen, since each is made before its
	/// followers settle, and a set takes this as a follower before its members are read.
	fn settle(self: &Arc<Self>) {
		// Read before locking. A track never reopens, and nothing can read a closed one.
		let closed = self.track.is_closed();

		// What the lock guards may be the last handle to something that takes a lock itself,
		// so whatever is replaced lands in these, which outlive the guard.
		let mut reached = self.roots.clone();
		let mut joining: BTreeMap<u64, Divider> = BTreeMap::new();
		let mut left = Vec::new();
		let _replaced;

		let mut guard = self.state.lock();
		let state = &mut *guard;
		for link in state.links.values_mut() {
			link.found = link.fixed.is_some();
			// A connection caps only if it does every way it is reached.
			link.claim.share.cap = link.fixed.unwrap_or(true);
		}

		let mut open = false;
		let mut at = 0;
		while let Some(nested) = reached.get(at).cloned() {
			at += 1;
			let mut members = nested.set.0.lock();
			members.followers.entry(self.id).or_insert_with(|| Arc::downgrade(self));
			open |= members.open;
			for allocator in members.allocators.values() {
				for divider in allocator.dividers() {
					let cap = nested.cap || divider.cap;
					if let Some(link) = state.links.get_mut(&divider.id) {
						link.claim.share.cap &= cap;
						link.found |= link.estimate_id == divider.estimate_id;
						if link.found {
							continue;
						}
					}
					match joining.entry(divider.id) {
						btree_map::Entry::Occupied(mut known) => known.get_mut().cap &= cap,
						btree_map::Entry::Vacant(entry) => {
							entry.insert(Divider { cap, ..divider.clone() });
						}
					}
				}
				for deeper in allocator.sets() {
					deeper.within(nested.cap).insert(&mut reached);
				}
			}
		}

		for before in &state.sets {
			if !reached.iter().any(|now| now.set.0.is_clone(&before.set.0)) {
				before.set.0.lock().followers.remove(&self.id);
			}
		}
		std::mem::swap(&mut state.sets, &mut reached);

		left.extend(state.links.extract_if(.., |_, link| !link.found));
		for (_, link) in &left {
			link.claim.release();
		}
		if !closed && !state.released {
			for (id, divider) in &joining {
				// Still held of another estimate.
				if state.links.contains_key(id) {
					continue;
				}
				let link = Link {
					claim: divider.reserve(&self.track, state.max),
					estimate_id: divider.estimate_id,
					fixed: None,
					found: true,
				};
				state.links.insert(*id, link);
			}
		}

		let view = View {
			generation: state.view.generation + 1,
			shares: state.links.values().map(|link| link.claim.share.clone()).collect(),
			vacant: match open {
				true => Vacant::Open((!state.released).then_some(state.max)),
				false => Vacant::Closed,
			},
		};
		_replaced = std::mem::replace(&mut state.view, view);
	}

	/// The connections followed right now.
	fn view(&self) -> View {
		self.state.read().view.clone()
	}

	/// [`Fold::of`] the connections followed right now.
	fn fold(&self, probed: impl Fn(&Share) -> bool) -> Fold {
		let view = self.view();
		let mut fold = Fold::of(&*view.shares, probed);
		if !fold.network
			&& let Vacant::Open(ceiling) = view.vacant
			&& self.track.is_read()
		{
			fold.elsewhere = ceiling;
		}
		fold
	}
}

impl Drop for Links {
	fn drop(&mut self) {
		let sets = std::mem::take(&mut self.state.lock().sets);
		for nested in sets {
			nested.set.0.lock().followers.remove(&self.id);
		}
	}
}

/// A consumer's side of a reservation's [`Links`].
#[derive(Clone)]
pub(super) struct Following {
	links: Arc<Links>,
	/// The [`View::generation`] the rest was copied at, so nothing is copied until it moves.
	generation: u64,
	/// This consumer's own cursors over [`View::shares`].
	shares: Vec<Share>,
	vacant: Vacant,
}

impl Following {
	/// The slice followed right now.
	pub(super) fn rate(&self) -> Option<Rate> {
		self.links.fold(|_| false).rate()
	}

	/// Whether every connection counted toward [`Self::rate`] is probed.
	pub(super) fn probed(&self) -> bool {
		self.links.fold(Share::probed).probed()
	}

	/// Whether every connection is gone for good and none can join.
	pub(super) fn is_closed(&self) -> bool {
		let view = self.links.view();
		matches!(view.vacant, Vacant::Closed) && view.shares.iter().all(Share::gone)
	}

	/// [`poll_lowest`] over whichever connections there are, arming `waiter` for them
	/// changing too. `None` once every one is gone for good and none can join.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Option<Fold> {
		loop {
			let generation = self.generation;
			let polled = self
				.links
				.state
				.poll(waiter, |state| match state.view.generation == generation {
					true => Poll::Pending,
					false => Poll::Ready(()),
				});
			let Poll::Ready(state) = polled else {
				break;
			};
			let view = state.view.clone();
			drop(state);
			self.generation = view.generation;
			self.shares = view.shares.to_vec();
			self.vacant = view.vacant;
		}
		let fold = poll_lowest(&mut self.shares, waiter);
		let Vacant::Open(ceiling) = self.vacant else {
			return fold;
		};
		let mut fold = fold.unwrap_or_default();
		// No connection watches the track on this reservation's behalf.
		if !fold.network && self.links.track.poll_read(waiter) {
			fold.elsewhere = ceiling;
		}
		Some(fold)
	}
}
