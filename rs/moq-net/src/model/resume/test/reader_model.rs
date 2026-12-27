//! One reader of a logical track, followed across route switches.
//!
//! Every step replays its history on a real front, one track per route, and one subscriber that
//! lives through all of it, reading in arrival order or in group order. The model only plays the
//! routes, and reads the reader's own copies back to say what it should do next.
//!
//! Every order of these is searched: a route landing the groups in any order, skipping one,
//! declaring its end, settling it or failing; the front switching to a route, back to one
//! included, and ending or failing the track; a replaced route's cache failing a group or
//! letting it go; the reader reading, and holding what it read.
//!
//! Each group is handed out once (`OnceEach`), in order for an ordered reader (`InOrder`), which
//! passes no group a copy it holds has (`OrderedWaits`). A switch caps every copy it replaces
//! (`ReplacedCapped`) no later than where it splits (`SwitchCapsAtBoundary`), and the copies of a
//! route stay few (`CopiesBounded`). A read fails only once no route is left
//! (`FailsOnlyUnroutable`). It ends cleanly only on a declared end (`CleanEndIsDeclared`), with
//! every group the serving copy has, or every route it still reads has (`CleanEndIsComplete`),
//! and none a replaced copy may yet bring (`EndWaitsForReplaced`). Once it has all there is, it
//! ends (`QuietIsSettled`), and a parked read is woken by whatever it could go on with
//! (`NoLostWake`). A group its cache lets go of still reads (`HeldReadsOn`).
//!
//! What happens on a route the reader holds no copy of is folded into the switch to it, since
//! the reader can't tell when it happened, and routes come up in order, since they are alike.
//!
//! Left out: more than one reader, budgets and expiry (see `stale_model` and `release_model`),
//! ranges, drops and refusals (see `resume_model::history`), groups still open, a route returning after it failed,
//! and a skip of the last group or of one some route landed.

use super::*;
use klaw::{Disabled, Machine};
use rand::{SeedableRng, seq::IndexedRandom};
use std::{
	num::NonZeroUsize,
	result::Result,
	sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	/// The route delivers the group whole.
	Land(usize, u64),
	/// The route learns that the publisher skipped the group.
	Skip(usize, u64),
	/// The route declares the end, past the last group.
	Finish(usize),
	/// The route's session ended, so nothing lands late under its end.
	Settle(usize),
	/// The route fails.
	Down(usize),
	/// Switch, after what happened on the route while the reader held no copy of it.
	Serve(usize, Before),
	/// The route's cache drops the group: failing it, or letting it go.
	Evict(usize, u64),
	/// The front ends the track.
	End,
	/// The front fails the track, with every route that is left.
	Fail,
	Read,
	/// The reader reads out a group it held, and drops it.
	Drop(u64),
}

/// What happened on a route out of the reader's sight.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Before {
	lands: Keys,
	skips: Keys,
	evicts: Keys,
	finish: bool,
	settle: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Fault {
	None,
	/// A drain lost to an eviction is not asked of the serving route.
	NoRearm,
	/// A copy let go of takes what it said was skipped with it.
	ForgetSkips,
	/// A group read is offered again.
	Redeliver,
	/// A switch leaves the copy it replaces uncapped.
	Uncap,
	/// A switch caps the copy it replaces one group late.
	LateCap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Scope {
	groups: u64,
	routes: usize,
	switches: u8,
	evicts: u32,
	skips: u32,
	/// Whether an evicted group is let go rather than failed.
	lets_go: bool,
	/// Whether the reader holds the groups it reads, rather than dropping them at once.
	hold: bool,
	ordered: bool,
	/// The most events, or every one.
	depth: Option<usize>,
	fault: Fault,
}

impl Scope {
	const fn new(groups: u64, routes: usize, switches: u8) -> Self {
		Self {
			groups,
			routes,
			switches,
			evicts: 0,
			skips: 0,
			lets_go: false,
			hold: false,
			ordered: false,
			depth: None,
			fault: Fault::None,
		}
	}

	const fn depth(self, depth: usize) -> Self {
		Self {
			depth: Some(depth),
			..self
		}
	}

	const fn ordered(self) -> Self {
		Self { ordered: true, ..self }
	}
}

/// A set of groups.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Keys(u8);

impl std::fmt::Debug for Keys {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_set().entries(self.iter()).finish()
	}
}

impl Keys {
	fn below(end: u64) -> Self {
		Self(((1u16 << end) - 1) as u8)
	}
	fn has(self, key: u64) -> bool {
		self.0 & (1 << key) != 0
	}
	fn insert(&mut self, key: u64) {
		self.0 |= 1 << key;
	}
	fn or(self, other: Self) -> Self {
		Self(self.0 | other.0)
	}
	fn and(self, other: Self) -> Self {
		Self(self.0 & other.0)
	}
	fn less(self, other: Self) -> Self {
		Self(self.0 & !other.0)
	}
	fn len(self) -> u32 {
		self.0.count_ones()
	}
	fn subsets(self) -> impl Iterator<Item = Self> {
		(0..=self.0)
			.map(Self)
			.filter(move |keys| keys.less(self) == Self::default())
	}
	fn iter(self) -> impl Iterator<Item = u64> {
		(0..8).filter(move |key| self.has(*key))
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Route {
	/// Something happened on it: until then it has yet to come up.
	up: bool,
	failed: bool,
	fin: bool,
	/// Complete, for now or, once its session settled the end, for good.
	whole: bool,
	settled: bool,
	arrived: Keys,
	gone: Keys,
	skipped: Keys,
	/// What it held once complete.
	held: Keys,
}

impl Route {
	fn live(&self) -> bool {
		self.up && !self.failed
	}
	fn landed(&self) -> Keys {
		self.arrived.less(self.gone)
	}
	fn owes(&self) -> Keys {
		if self.whole {
			self.held.less(self.gone)
		} else {
			self.landed()
		}
	}
	fn may_land(&self, key: u64, floored: bool) -> bool {
		self.live()
			&& !self.skipped.has(key)
			&& !self.arrived.has(key)
			&& (floored || self.arrived.iter().next().is_some_and(|first| first <= key))
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Done {
	No,
	/// Ran out cleanly, and whether a group arrived since.
	Clean(bool),
	Failed,
}

/// A copy the reader holds, as it is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Held {
	route: usize,
	current: bool,
	replaced: bool,
	backfill: bool,
	fills: bool,
	feeds: bool,
	ready: bool,
	since: bool,
	floor: Option<u64>,
	until: Option<Option<u64>>,
	resume: Option<Position>,
	cap: Option<Position>,
	done: Done,
	drains: Vec<u64>,
	/// The groups read under its lease.
	reads: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Ended {
	Open,
	Clean,
	Failed,
}

/// What a read parked on that the copies no longer show, so it may be woken for nothing. In the
/// key, or such a history would hide one like it that sleeps through a real wake.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Parked {
	/// The copies that ran out or were let go in the read that parked: each one's route and cap.
	left: Vec<(usize, Option<Option<u64>>)>,
	/// The groups the reader held then.
	reading: Vec<u64>,
}

/// Everything a history's future depends on: histories sharing it go on alike.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Seen {
	routes: Vec<Route>,
	serving: usize,
	/// The switches off a route that had not failed.
	switches: u8,
	front: Ended,
	copies: Vec<Held>,
	newest: Option<u64>,
	first: Option<u64>,
	/// The route changed or a drain was lost, so the gaps are walked again.
	resumed: bool,
	refused: bool,
	declared: Option<Position>,
	delivered: Keys,
	/// The groups an ordered read passed over, which it takes no more.
	passed: Keys,
	/// What the copies the reader let go of, or the front did, declared skipped.
	kept: Keys,
	reading: Vec<u64>,
	/// The read parked, and nothing woke it since.
	parked: Option<Parked>,
	ended: Ended,
}

impl Seen {
	/// Whether the reader could see what happens on route `at`.
	fn held(&self, at: usize) -> bool {
		at == self.serving || self.copies.iter().any(|copy| copy.route == at)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Model {
	scope: Scope,
	events: Vec<Op>,
	seen: Seen,
	broken: Option<&'static str>,
}

struct World {
	scope: Scope,
	front: Producer,
	tracks: Vec<track::Producer>,
	sub: track::Subscriber,
	_logical: track::RouteProducer,
	/// The groups the reader holds, each with the lease it was read under.
	reading: Vec<(u64, usize, group::Consumer)>,
	wake: Arc<Wake>,
	seen: Seen,
	broken: Option<&'static str>,
}

/// The route `copy` reads from.
fn route(tracks: &[track::Producer], copy: &Copy) -> usize {
	(tracks.iter())
		.position(|track| track.consume().same_channel(&copy.track))
		.unwrap()
}

impl World {
	fn new(scope: Scope) -> Self {
		let front = Producer::new();
		let logical = logical(&front);
		let tracks: Vec<_> = (0..scope.routes).map(|_| received_copy()).collect();
		front.serve(tracks[0].consume());
		let sub = history(&logical);
		let mut routes = vec![Route::default(); scope.routes];
		routes[0].up = true;
		let mut world = Self {
			scope,
			front,
			tracks,
			sub,
			_logical: logical,
			reading: Vec::new(),
			wake: Arc::default(),
			seen: Seen {
				routes,
				serving: 0,
				switches: 0,
				front: Ended::Open,
				copies: Vec::new(),
				newest: None,
				first: None,
				resumed: false,
				refused: false,
				declared: None,
				delivered: Keys::default(),
				passed: Keys::default(),
				kept: Keys::default(),
				reading: Vec::new(),
				parked: None,
				ended: Ended::Open,
			},
			broken: None,
		};
		world.observe();
		world
	}

	fn fail(&mut self, rule: &'static str) {
		self.broken = self.broken.or(Some(rule));
	}

	fn end(&self) -> u64 {
		self.scope.groups
	}

	/// Play `events`, then look at what the last one left.
	fn run(mut self, events: &[Op]) -> Result<(Seen, Option<&'static str>), Disabled> {
		for &event in events {
			self.apply(event)?;
			self.observe();
			self.judge();
		}
		let seen = self.seen.clone();
		self.probe();
		Ok((seen, self.broken))
	}

	fn apply(&mut self, event: Op) -> Result<(), Disabled> {
		match event {
			Op::Land(at, key) => self.land(at, key),
			Op::Skip(at, key) => self.skip(at, key),
			Op::Finish(at) => self.finish(at),
			Op::Settle(at) => self.settle(at),
			Op::Down(at) => self.down(at),
			Op::Evict(at, key) => self.evict(at, key),
			Op::Serve(at, before) => {
				self.seen.routes[at].up = true;
				before.lands.iter().for_each(|key| self.land(at, key));
				before.skips.iter().for_each(|key| self.skip(at, key));
				if before.finish {
					self.finish(at);
				}
				if before.settle {
					self.settle(at);
				}
				before.evicts.iter().for_each(|key| self.evict(at, key));
				self.serve(at);
			}
			Op::End => {
				self.front.end(Ok(()));
				self.seen.front = Ended::Clean;
			}
			Op::Fail => {
				for at in 0..self.scope.routes {
					if self.seen.routes[at].live() {
						self.down(at);
					}
				}
				self.front.end(Err(Error::Stream(StreamError::Unroutable)));
				self.seen.front = Ended::Failed;
			}
			Op::Read => self.read(),
			Op::Drop(key) => {
				let at = self.reading.iter().position(|read| read.0 == key).unwrap();
				let (_, _, mut group) = self.reading.remove(at);
				let read = matches!(group.poll_read_frame(&fresh()), Poll::Ready(Ok(Some(_))));
				// A route that failed takes its groups with it.
				let failed = self.seen.routes.iter().any(|route| route.failed);
				if self.scope.lets_go && !failed && !read {
					self.fail("HeldReadsOn");
				}
			}
		}
		if self.scope.fault == Fault::NoRearm {
			for copy in &mut self.sub.resumed().reader().copies {
				copy.drains.clear();
			}
		}
		Ok(())
	}

	fn land(&mut self, at: usize, key: u64) {
		write(&self.tracks[at], key);
		self.seen.routes[at].arrived.insert(key);
		self.complete(at);
	}

	fn skip(&mut self, at: usize, key: u64) {
		self.tracks[at].skip_groups(key..key + 1);
		self.seen.routes[at].skipped.insert(key);
		self.complete(at);
	}

	fn finish(&mut self, at: usize) {
		let end = Position::group(self.end());
		self.tracks[at].finish_at(end).unwrap();
		self.seen.routes[at].fin = true;
		self.complete(at);
	}

	fn settle(&mut self, at: usize) {
		self.tracks[at].finish_shared().unwrap();
		self.seen.routes[at].settled = true;
		self.complete(at);
	}

	fn down(&mut self, at: usize) {
		let err = Error::Stream(StreamError::Session(SessionError::Cancel));
		self.tracks[at].clone().abort(err).unwrap();
		self.seen.routes[at].failed = true;
	}

	fn evict(&mut self, at: usize, key: u64) {
		match self.scope.lets_go {
			true => self.tracks[at].let_go_group(key),
			false => self.tracks[at].evict_expired_group(key),
		}
		self.seen.routes[at].gone.insert(key);
	}

	/// Whether the route's track is complete now, and with what: until its end settles, a group
	/// landing late under what it holds may open a gap it waits on again.
	fn complete(&mut self, at: usize) {
		let whole = self.tracks[at].consume().poll_complete(&kio::Waiter::noop());
		let whole = matches!(whole, Poll::Ready(Ok(())));
		let route = &mut self.seen.routes[at];
		if whole && !route.whole {
			route.held = route.arrived;
		}
		if !whole {
			route.held = Keys::default();
		}
		route.whole = whole;
	}

	fn serve(&mut self, at: usize) {
		// Where the switch splits: the newest group a copy the reader holds got, or handed out.
		let boundary = (self.seen.copies.iter())
			.filter_map(|copy| self.seen.routes[copy.route].arrived.iter().last())
			.max()
			.max(self.seen.delivered.iter().last());
		let from = &self.seen.routes[self.seen.serving];
		self.seen.kept = self.seen.kept.or(from.skipped);
		self.seen.switches += u8::from(from.live());
		self.seen.serving = at;
		self.front.serve(self.tracks[at].consume());
		let mut reader = self.sub.resumed().reader();
		for copy in reader.copies.iter_mut().filter(|copy| copy.replaced) {
			match self.scope.fault {
				Fault::Uncap => copy.until = None,
				Fault::LateCap => copy.until = copy.until.map(|until| until.map(|until| until + 1)),
				_ => {}
			}
		}
		let within = (reader.copies.iter())
			.filter(|copy| copy.replaced)
			.all(|copy| copy.until.is_none_or(|until| until <= boundary));
		drop(reader);
		if !within {
			self.fail("SwitchCapsAtBoundary");
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<group::Consumer>>> {
		match self.scope.ordered {
			true => self.sub.poll_next_group(waiter),
			false => self.sub.poll_recv_group(waiter),
		}
	}

	fn read(&mut self) {
		// Its own waker, so what an earlier read registered on wakes only that one.
		self.wake = Arc::default();
		let waiter = kio::Waiter::new(self.wake.clone().into());
		if self.scope.fault == Fault::ForgetSkips {
			self.sub.resumed().reader().forgets_skips = true;
		}
		let leases = self.leases();
		let open = self.open();
		match self.poll(&waiter) {
			Poll::Pending => {
				self.seen.parked = Some(Parked {
					left: open.into_iter().filter(|copy| !self.open().contains(copy)).collect(),
					reading: self.seen.reading.clone(),
				});
			}
			Poll::Ready(Ok(Some(group))) => {
				let key = group.start;
				if self.seen.delivered.has(key) {
					self.fail("OnceEach");
				}
				if self.scope.ordered {
					self.passes(key);
				}
				self.seen.delivered.insert(key);
				// Its copy's lease gained a holder, whether the read made that copy or not.
				let before = |at| leases.iter().find(|lease| lease.0 == at).map_or(1, |lease| lease.1);
				let lease = (self.leases().into_iter())
					.find(|(at, count)| before(*at) < *count)
					.map_or(0, |(at, _)| at);
				if self.scope.hold {
					self.reading.push((key, lease, group));
				}
				if self.scope.fault == Fault::Redeliver {
					self.sub.give_back(key);
				}
				self.seen.parked = None;
			}
			Poll::Ready(Ok(None)) => self.seen.ended = Ended::Clean,
			Poll::Ready(Err(_)) => self.seen.ended = Ended::Failed,
		}
	}

	/// An ordered hand-out passes every group below it.
	fn passes(&mut self, key: u64) {
		if self.seen.delivered.iter().any(|before| before > key) {
			self.fail("InOrder");
		}
		let known = self.known().or(self.seen.delivered).or(self.seen.passed);
		let waited = (Keys::below(key).less(known).iter()).any(|below| {
			(self.seen.copies.iter()).any(|copy| {
				// Wherever a switch began the serving copy: a group it lacks is asked of its route.
				let route = &self.seen.routes[copy.route];
				(self.offers(copy, below) || (copy.current && route.live())) && route.landed().has(below)
			})
		});
		if waited {
			self.fail("OrderedWaits");
		}
		self.seen.passed = self.seen.passed.or(Keys::below(key).less(self.seen.delivered));
	}

	/// The copies held, by lease, and the groups read under each.
	fn leases(&self) -> Vec<(usize, usize)> {
		(self.sub.resumed().reader().copies.iter())
			.map(|copy| (Arc::as_ptr(&copy.lease) as usize, Arc::strong_count(&copy.lease)))
			.collect()
	}

	/// The copies that have not run out, by route and cap.
	fn open(&self) -> Vec<(usize, Option<Option<u64>>)> {
		(self.sub.resumed().reader().copies.iter())
			.filter(|copy| copy.done.is_none())
			.map(|copy| (route(&self.tracks, copy), copy.until))
			.collect()
	}

	/// Whether `copy` still reads group `key`, on a route that did not fail.
	fn offers(&self, copy: &Held, key: u64) -> bool {
		copy.done == Done::No
			&& self.seen.routes[copy.route].live()
			&& copy.floor.is_none_or(|floor| floor <= key)
			&& copy.until.is_none_or(|until| until.is_some_and(|until| key <= until))
	}

	/// What the reader knows skipped: by a copy it held once, or holds, under that one's cap.
	fn known(&self) -> Keys {
		(self.seen.copies.iter()).fold(self.seen.kept, |known, copy| {
			let end = copy
				.until
				.map_or(self.end(), |until| until.map_or(0, |until| until + 1));
			known.or(self.seen.routes[copy.route]
				.skipped
				.and(Keys::below(end.min(self.end()))))
		})
	}

	fn observe(&mut self) {
		let before: Vec<_> = self.seen.copies.iter().map(|copy| copy.route).collect();
		let reader = self.sub.resumed().reader();
		let seen = &mut self.seen;
		seen.copies = (reader.copies.iter())
			.map(|copy| Held {
				route: route(&self.tracks, copy),
				current: Some(copy.generation) == reader.generation,
				replaced: copy.replaced,
				backfill: copy.backfill,
				fills: copy.fills,
				feeds: copy.feeds,
				ready: matches!(copy.sub, Sub::Ready(_)),
				since: copy.since.is_some(),
				floor: copy.floor,
				until: copy.until,
				resume: copy.resume,
				cap: copy.cap,
				done: match &copy.done {
					None => Done::No,
					Some(Ok(drained)) => Done::Clean(copy.track.arrived() > *drained),
					Some(Err(_)) => Done::Failed,
				},
				drains: copy.drains.iter().copied().collect(),
				reads: (self.reading.iter())
					.filter(|read| read.1 == Arc::as_ptr(&copy.lease) as usize)
					.map(|read| read.0)
					.collect(),
			})
			.collect();
		for route in before {
			if !seen.copies.iter().any(|copy| copy.route == route) {
				seen.kept = seen.kept.or(seen.routes[route].skipped);
			}
		}
		seen.newest = reader.newest;
		seen.first = reader.first;
		seen.resumed = reader.resumed.is_some();
		seen.refused = reader.refused.is_some();
		seen.declared = reader.declared;
		drop(reader);
		seen.reading = self.reading.iter().map(|read| read.0).collect();
		seen.reading.sort_unstable();
		seen.parked.take_if(|_| self.wake.0.load(Ordering::Relaxed));
	}

	fn judge(&mut self) {
		let copies = &self.seen.copies;
		if copies.iter().any(|copy| copy.replaced && copy.until.is_none()) {
			return self.fail("ReplacedCapped");
		}
		let failed = self.seen.routes.iter().filter(|route| route.failed).count();
		let evicted: u32 = self.seen.routes.iter().map(|route| route.gone.len()).sum();
		for at in 0..self.scope.routes {
			let open = (copies.iter())
				.filter(|copy| copy.route == at && copy.done == Done::No)
				.count();
			if open > 2 + failed + evicted as usize {
				return self.fail("CopiesBounded");
			}
		}
		match self.seen.ended {
			Ended::Open => return,
			Ended::Failed if self.seen.front != Ended::Failed => return self.fail("FailsOnlyUnroutable"),
			Ended::Failed => return,
			Ended::Clean => {}
		}
		if !self.seen.routes.iter().any(|route| route.fin) {
			return self.fail("CleanEndIsDeclared");
		}
		let all = Keys::below(self.end());
		// A route the reader holds no copy of could have failed unseen.
		let live = (self.seen.routes.iter().enumerate())
			.filter(|(at, route)| route.live() && self.seen.held(*at))
			.map(|(_, route)| route);
		let carried = live.fold(all, |all, route| all.and(route.owes()).or(all.and(route.landed())));
		let serving = copies
			.last()
			.map_or(Keys::default(), |copy| self.seen.routes[copy.route].owes());
		let had = self.seen.delivered.or(self.seen.passed);
		if carried.or(serving).less(had) != Keys::default() {
			return self.fail("CleanEndIsComplete");
		}
		let skipped = self
			.seen
			.routes
			.iter()
			.fold(Keys::default(), |all, route| all.or(route.skipped));
		let late = all.less(had).less(skipped).iter().any(|key| {
			(copies.iter()).any(|copy| {
				let route = &self.seen.routes[copy.route];
				copy.replaced
					&& self.offers(copy, key)
					&& (route.landed().has(key) || route.may_land(key, copy.floor.is_some()))
			})
		});
		if late {
			self.fail("EndWaitsForReplaced");
		}
	}

	/// Look again as a fresh task: what a parked read would have missed.
	fn probe(&mut self) {
		if self.seen.ended != Ended::Open || self.broken.is_some() {
			return;
		}
		let parked = self.seen.parked.is_some();
		let settled = self.seen.routes[self.seen.serving].whole
			&& self.seen.delivered.or(self.seen.passed).or(self.known()) == Keys::below(self.end());
		if !parked && !settled {
			return;
		}
		let res = self.poll(&fresh());
		if parked && res.is_ready() {
			self.fail("NoLostWake");
		}
		if settled && !matches!(res, Poll::Ready(Ok(None))) {
			self.fail("QuietIsSettled");
		}
	}
}

impl Model {
	fn new(scope: Scope) -> Self {
		let (seen, broken) = World::new(scope).run(&[]).unwrap();
		Self {
			scope,
			events: Vec::new(),
			seen,
			broken,
		}
	}

	/// The model once `event` happens too.
	fn after(&self, event: Op) -> Result<Self, Disabled> {
		let mut events = self.events.clone();
		events.push(event);
		let (seen, broken) = World::new(self.scope).run(&events)?;
		Ok(Self {
			scope: self.scope,
			events,
			seen,
			broken,
		})
	}
}

impl Machine for Model {
	type Event = Op;

	fn step(&self, event: Op, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		cx.replace(self.after(event)?);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.broken.map_or(Ok(()), Err)
	}

	fn events(&self, out: &mut Vec<Op>) {
		let seen = &self.seen;
		// Bounded here rather than by the checker, which would step past its bound to report it.
		if seen.ended != Ended::Open || self.scope.depth == Some(self.events.len()) {
			return;
		}
		if seen.parked.is_none() {
			out.push(Op::Read);
		}
		let groups = self.scope.groups;
		let skipped = seen
			.routes
			.iter()
			.fold(Keys::default(), |all, route| all.or(route.skipped));
		let arrived = seen
			.routes
			.iter()
			.fold(Keys::default(), |all, route| all.or(route.arrived));
		let skips: u32 = seen.routes.iter().map(|route| route.skipped.len()).sum();
		let evicts: u32 = seen.routes.iter().map(|route| route.gone.len()).sum();
		let (skips, evicts) = (self.scope.skips - skips, self.scope.evicts - evicts);
		let switches = seen.switches < self.scope.switches || !seen.routes[seen.serving].live();
		for (at, route) in seen.routes.iter().enumerate() {
			// Routes are alike, so they come up in order.
			if route.failed || (!route.up && at > 0 && !seen.routes[at - 1].up) {
				continue;
			}
			let (landable, skippable) = (
				Keys::below(groups).less(route.arrived).less(skipped),
				Keys::below(groups - 1).less(route.skipped).less(arrived),
			);
			let serves = seen.front == Ended::Open && at != seen.serving && switches;
			if !seen.held(at) {
				if !serves {
					continue;
				}
				for lands in landable.subsets() {
					for skips in skippable.less(lands).subsets().filter(|keys| keys.len() <= skips) {
						let arrived = route.arrived.or(lands);
						for evicts in arrived.less(route.gone).subsets().filter(|keys| keys.len() <= evicts) {
							let finishes = !route.fin && arrived.has(groups - 1);
							for (finish, settle) in [(false, false), (true, false), (true, true), (false, true)] {
								if (finish && !finishes) || (settle && (route.settled || !(route.fin || finish))) {
									continue;
								}
								out.push(Op::Serve(
									at,
									Before {
										lands,
										skips,
										evicts,
										finish,
										settle,
									},
								));
							}
						}
					}
				}
				continue;
			}
			out.extend(landable.iter().map(|key| Op::Land(at, key)));
			if skips > 0 {
				out.extend(skippable.iter().map(|key| Op::Skip(at, key)));
			}
			if at != seen.serving && evicts > 0 {
				out.extend(route.landed().iter().map(|key| Op::Evict(at, key)));
			}
			if !route.fin && route.arrived.has(groups - 1) {
				out.push(Op::Finish(at));
			}
			if route.fin && !route.settled {
				out.push(Op::Settle(at));
			}
			if !route.fin {
				out.push(Op::Down(at));
			}
			if serves {
				out.push(Op::Serve(at, Before::default()));
			}
		}
		if seen.front == Ended::Open {
			if seen.routes[seen.serving].whole {
				out.push(Op::End);
			}
			// Routes out of sight may have failed too, unless they declared their end.
			if !(seen.routes.iter().enumerate()).any(|(at, route)| route.live() && (route.fin || seen.held(at))) {
				out.push(Op::Fail);
			}
		}
		out.extend(seen.reading.iter().map(|key| Op::Drop(*key)));
	}

	/// [`World::probe`] judges every parked read, not only one nothing can follow.
	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

/// Something a search must reach, and whether a state has.
type Goal = (&'static str, fn(&Model) -> bool);

/// Each rule's own case, without which it would hold of nothing.
fn goals(scope: Scope) -> Vec<Goal> {
	let mut goals: Vec<Goal> = vec![
		("a group landed again once read", |m| {
			let landed = |key| m.seen.routes.iter().filter(|route| route.arrived.has(key)).count();
			m.seen.delivered.iter().any(|key| landed(key) > 1)
		}),
		("a replaced copy capped", |m| {
			(m.seen.copies.iter()).any(|copy| copy.replaced && matches!(copy.until, Some(Some(_))))
		}),
		("two copies of a route", |m| {
			let copies = &m.seen.copies;
			(copies.iter().enumerate()).any(|(at, copy)| copies[..at].iter().any(|other| other.route == copy.route))
		}),
		("failed with no route left", |m| m.seen.ended == Ended::Failed),
		("ended past a switch", |m| {
			m.seen.ended == Ended::Clean && m.seen.serving > 0 && m.seen.delivered == Keys::below(m.scope.groups)
		}),
	];
	// An ordered reader passes such a group, and two leave none to wait for once both landed.
	if scope.groups > 2 && !scope.ordered {
		goals.push(("waited on a replaced copy", |m| {
			let serving = &m.seen.routes[m.seen.serving];
			m.seen.parked.is_some() && serving.whole && serving.arrived.less(m.seen.delivered) == Keys::default()
		}));
	}
	if scope.skips > 0 {
		goals.push(("ended past a skip only another route told", |m| {
			let serving = m.seen.routes[m.seen.serving];
			let told = m.seen.kept.less(serving.skipped).less(m.seen.delivered);
			m.seen.ended == Ended::Clean && told != Keys::default()
		}));
	}
	if scope.evicts > 0 {
		goals.push(("read a group its first route dropped", |m| {
			let dropped = m.events.iter().position(|event| matches!(event, Op::Evict(..)));
			let unread = |at: usize| !m.events[..at].iter().skip(1).any(|event| *event == Op::Read);
			let gone = m.seen.routes[0].gone.and(m.seen.delivered);
			gone != Keys::default() && dropped.is_some_and(unread)
		}));
	}
	if scope.hold {
		goals.push(("a read group held its replaced copy", |m| {
			(m.seen.copies.iter()).any(|copy| copy.replaced && !copy.reads.is_empty())
		}));
	}
	if scope.lets_go {
		goals.push(("a held group let go", |m| {
			let gone = m
				.seen
				.routes
				.iter()
				.fold(Keys::default(), |all, route| all.or(route.gone));
			m.seen.reading.iter().any(|key| gone.has(*key))
		}));
	}
	if scope.ordered {
		goals.push(("a later group waited", |m| {
			let landed = m.seen.routes[m.seen.serving].landed();
			m.seen.parked.is_some() && landed.less(m.seen.delivered) != Keys::default()
		}));
		goals.push(("a missing group passed", |m| m.seen.passed != Keys::default()));
	}
	goals
}

/// The goals of a scope, ticked off as its states are met.
struct Met {
	goals: Vec<Goal>,
	hits: AtomicU32,
}

impl Met {
	fn new(scope: Scope) -> Self {
		Self {
			goals: goals(scope),
			hits: AtomicU32::new(0),
		}
	}

	fn tick(&self, model: &Model) {
		let hits = (self.goals.iter().enumerate()).fold(0, |hits, (at, (_, goal))| hits | u32::from(goal(model)) << at);
		self.hits.fetch_or(hits, Ordering::Relaxed);
	}

	fn assert_all(self) {
		let hits = self.hits.into_inner();
		let unmet: Vec<_> = (self.goals.iter().enumerate())
			.filter(|(at, _)| hits & (1 << at) == 0)
			.map(|(_, (name, _))| name)
			.collect();
		assert!(unmet.is_empty(), "never reached {unmet:?}");
	}
}

/// Search `scope` on `threads`, reaching each of its goals.
fn search(scope: Scope, threads: NonZeroUsize) {
	let met = Met::new(scope);
	let stats = klaw::checker(Model::new(scope))
		// The sweeps visit millions of states: keeping each to match it exactly takes twice the
		// memory.
		.fingerprint()
		.canonical(|model: &Model| {
			met.tick(model);
			(model.seen.clone(), model.broken)
		})
		.threads(threads)
		.check()
		.unwrap_or_else(|err| panic!("{err}"))
		.stats;
	println!("{scope:?}: {stats:?}");
	met.assert_all();
}

/// Walk `scope` at random `walks` times, each until the read ends or nothing is left to happen:
/// for a scope too large to search, histories far longer than a bound would reach.
fn walk(scope: Scope, walks: u64, threads: NonZeroUsize) {
	let seed = std::env::var("MOQ_RESUME_SEED").map_or(0x6d6f71, |seed| seed.parse().expect("MOQ_RESUME_SEED"));
	println!("MOQ_RESUME_SEED={seed} {scope:?}");
	let met = Met::new(scope);
	let next = AtomicU64::new(0);
	std::thread::scope(|scoped| {
		for _ in 0..threads.get() {
			scoped.spawn(|| {
				loop {
					let walk = next.fetch_add(1, Ordering::Relaxed);
					if walk >= walks {
						break;
					}
					let mut rng = rand::rngs::StdRng::seed_from_u64(seed ^ (walk << 32));
					let mut model = Model::new(scope);
					let mut events = Vec::new();
					loop {
						events.clear();
						model.events(&mut events);
						// A switch comes in many forms, which must not crowd out the rest.
						let mut kinds: Vec<_> = events.iter().map(std::mem::discriminant).collect();
						kinds.dedup();
						let Some(kind) = kinds.choose(&mut rng) else {
							break;
						};
						events.retain(|event| std::mem::discriminant(event) == *kind);
						model = model.after(*events.choose(&mut rng).unwrap()).unwrap();
						met.tick(&model);
						assert_eq!(model.broken, None, "after {:?}", model.events);
					}
				}
			});
		}
	});
	met.assert_all();
}

/// Three groups over two routes, with two switches between live ones.
const ARRIVAL: Scope = Scope::new(3, 2, 2);
/// The reader holds each group it reads until it drops it.
const HELD: Scope = Scope { hold: true, ..ARRIVAL };
/// A replaced route's cache fails a group.
const EVICTED: Scope = Scope { evicts: 1, ..ARRIVAL };
/// A replaced route's cache lets go of a group, which the reader may hold.
const RELEASED: Scope = Scope {
	groups: 2,
	lets_go: true,
	hold: true,
	..EVICTED
};
/// The publisher skips a group, which one route may learn of and another not.
const SKIPPED: Scope = Scope { skips: 1, ..ARRIVAL };
/// A third route may come up after another failed.
const THREE: Scope = Scope::new(2, 3, 2);

/// `scope` cut to what a debug build searches in seconds, still reaching every goal.
fn brief(scope: Scope) {
	let scope = Scope {
		groups: 2,
		switches: 1,
		depth: Some(4),
		..scope
	};
	// `.config/nextest.toml` reserves as many threads.
	search(scope, NonZeroUsize::new(4).unwrap());
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn a_reader_follows_a_switch() {
	brief(ARRIVAL);
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn an_ordered_reader_follows_a_switch() {
	brief(ARRIVAL.ordered());
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn a_reader_outlives_an_eviction() {
	brief(EVICTED);
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn a_reader_holds_a_group_let_go() {
	brief(RELEASED);
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn a_reader_learns_a_skip_from_any_copy() {
	brief(SKIPPED);
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn a_reader_follows_a_third_route() {
	brief(THREE);
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn an_ordered_reader_outlives_an_eviction() {
	brief(EVICTED.ordered());
}

#[test]
#[cfg_attr(miri, ignore = "replays reader histories")]
fn an_ordered_reader_learns_a_skip_from_any_copy() {
	brief(SKIPPED.ordered());
}

/// A switch to the route, on which these happened out of the reader's sight.
fn onto(route: usize, lands: &[u64], skips: &[u64], finish: bool) -> Op {
	let keys = |keys: &[u64]| {
		keys.iter().fold(Keys::default(), |mut all, key| {
			all.insert(*key);
			all
		})
	};
	let before = Before {
		lands: keys(lands),
		skips: keys(skips),
		finish,
		..Before::default()
	};
	Op::Serve(route, before)
}

/// Each rule catches the fault it is there for, by the shortest history that shows it, which
/// breaks nothing without the fault.
#[test]
fn every_fault_breaks_its_rule() {
	use Op::*;
	let switch = [Land(0, 0), onto(1, &[], &[], false)];
	let cases: [(Fault, Scope, &[Op], &str); 5] = [
		(
			Fault::NoRearm,
			EVICTED,
			&[
				Read,
				Land(0, 0),
				Land(0, 1),
				onto(1, &[0, 1, 2], &[], true),
				Read,
				Evict(0, 0),
				Read,
				Read,
			],
			"CleanEndIsComplete",
		),
		(
			Fault::ForgetSkips,
			SKIPPED,
			&[Land(0, 0), Read, Land(0, 2), Read, onto(1, &[2], &[1], true)],
			"QuietIsSettled",
		),
		(Fault::Redeliver, ARRIVAL, &[Land(0, 0), Read, Read], "OnceEach"),
		(Fault::Uncap, ARRIVAL, &switch, "ReplacedCapped"),
		(Fault::LateCap, ARRIVAL, &switch, "SwitchCapsAtBoundary"),
	];
	for (fault, scope, events, rule) in cases {
		let (_, broken) = World::new(scope).run(events).unwrap();
		assert_eq!(broken, None, "without {fault:?}");
		let broken = (1..=events.len()).find_map(|end| {
			let world = World::new(Scope { fault, ..scope });
			world.run(&events[..end]).unwrap().1
		});
		assert_eq!(broken, Some(rule), "{fault:?}");
	}
}

/// The serving route joined at group 2 and has no more, but the one it replaced may still bring
/// group 1.
#[test]
fn an_end_waits_for_a_replaced_copy() {
	use Op::*;
	let mut events = vec![onto(1, &[0, 2], &[], false), Read, onto(0, &[2], &[], true), Read, Read];
	let (seen, broken) = World::new(ARRIVAL).run(&events).unwrap();
	assert_eq!((seen.parked.is_some(), seen.ended, broken), (true, Ended::Open, None));

	events.extend([Land(1, 1), Read, Read]);
	let (seen, broken) = World::new(ARRIVAL).run(&events).unwrap();
	assert_eq!(
		(seen.delivered, seen.ended, broken),
		(Keys::below(3), Ended::Clean, None)
	);
}

/// Every history within the whole scopes, on every core.
mod sweep {
	use super::*;

	fn whole(scope: Scope) {
		search(scope, std::thread::available_parallelism().unwrap());
	}

	fn walks(scope: Scope) {
		walk(scope, 200_000, std::thread::available_parallelism().unwrap());
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn ordered() {
		whole(ARRIVAL.ordered());
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn evicted() {
		whole(EVICTED);
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn evicted_ordered() {
		whole(EVICTED.ordered());
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn released_ordered() {
		whole(RELEASED.ordered());
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn skipped() {
		whole(SKIPPED);
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn skipped_ordered() {
		whole(SKIPPED.ordered());
	}

	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn three_routes() {
		whole(THREE);
	}

	/// Too large to search whole, so its first events are, and random walks go on to the end.
	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn three_routes_skipped() {
		let scope = Scope { routes: 3, ..SKIPPED };
		whole(scope.depth(6));
		walks(scope);
	}

	/// Two switches take 5 hours of CPU to search whole, so one is, and random walks take both.
	#[test]
	#[ignore = "takes minutes; run by just test resume-reader"]
	fn held() {
		whole(Scope { switches: 1, ..HELD });
		walks(HELD);
	}
}
