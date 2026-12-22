//! Close the real line and cursor over a finite peer, cache and scheduler. A poll is one
//! TrackRun pass, with all the open's effects applied before the cursor gets another group.
//! A finished or reset stream still spends credit until the peer frees it. A live producer
//! never finishes. No expiry, retunes, budgets or transport failures rescue a blocked open.
//!
//! The five counts are TLC's distinct states for SendCredit. The initial turns are tied
//! until first use, and an unconstrained cache may return *any* group when no open waits
//! (including the ranked refill after a give-back). The driver assigns distinct turns at
//! group creation and narrows the cache choice.
//!
//! Every pending poll also checks that the line resets exactly the streams a walk over all of
//! them picks, and every state that its index matches what is open and waiting.

use super::walk::Walk;
use super::*;
use crate::{priority, track};
use klaw::{Disabled, Explore, Fair, Machine, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Config {
	// Two subscriptions, newest and oldest first respectively, sharing one stream.
	Base,
	// The newest-first subscription can preempt the other.
	Priority,
	// Swap their orders and grant two streams.
	Streams,
	// Each subscription's group 2 never finishes.
	Live,
	// One subscription, late arrivals, group 1 history, 2 overlapping, 3 live, 4 newest.
	Mixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Group {
	Pending,
	Cached,
	Opening,
	Serving,
	Fin,
	Reset,
	Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Sub<const G: usize> {
	groups: [Group; G],
	cursor: Cursor,
	place: Option<Key>,
	awake: bool,
	asked: bool,
	turn: u64,
}

impl<const G: usize> Sub<G> {
	fn opening(&self) -> Option<usize> {
		self.groups.iter().position(|&g| g == Group::Opening)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct World<const S: usize, const G: usize> {
	config: Config,
	state: StateMachine,
	subs: [Sub<G>; S],
	closed: u64,
	// Mixed alone has one overlapping group (key 2), which ages into history.
	aged: bool,
	// The witness records whether any group ever gave way, even after its re-read.
	gave: bool,
}

#[derive(Clone, Copy, Debug)]
enum Event {
	Poll(usize, Option<usize>),
	Finish(usize, usize),
	Free(usize, usize),
	Arrive(usize),
	Age,
}

impl<const S: usize, const G: usize> World<S, G> {
	fn new(config: Config) -> Self {
		let initial = if config == Config::Mixed {
			Group::Pending
		} else {
			Group::Cached
		};
		Self {
			config,
			state: StateMachine::default(),
			subs: [Sub {
				groups: [initial; G],
				cursor: Cursor::default(),
				place: None,
				awake: true,
				asked: false,
				turn: 0,
			}; S],
			closed: 0,
			aged: false,
			gave: false,
		}
	}

	fn live(&self, k: usize) -> bool {
		matches!((self.config, k), (Config::Live, 1) | (Config::Mixed, 2))
	}

	fn limit(&self) -> u64 {
		self.closed + 1 + u64::from(self.config == Config::Streams)
	}

	fn history(&self, k: usize) -> bool {
		self.config == Config::Mixed && (k == 0 || (k == 1 && self.aged))
	}

	fn ascending(&self, s: usize, k: usize) -> bool {
		self.history(k) || if self.config == Config::Streams { s == 0 } else { s == 1 }
	}

	fn rank(&self, s: usize, k: usize) -> track::Rank {
		let order = if self.ascending(s, k) {
			track::Order::Ascending
		} else {
			track::Order::Descending
		};
		(i8::from(!self.history(k)), priority::in_group(k as u64 + 1, 0, order))
	}

	fn stream(&self, s: usize, k: usize) -> Rank {
		let high = self.config == Config::Priority && s == 0;
		// In Mixed the lower-priority history is ascending (negative stream ranks)
		// and the live range descending (positive), so this preserves the full order.
		Rank::new(Some((i64::from(high), self.subs[s].turn)), self.rank(s, k).1)
	}

	fn class(&self, s: usize) -> Class {
		self.stream(s, 0).split().0
	}

	/// The listing key of a group's stream.
	fn id(&self, s: usize, k: usize) -> u64 {
		(s * G + k) as u64
	}

	/// The open streams, as the session would list them.
	fn serving(&self) -> BTreeSet<Stream> {
		let groups = (0..S).flat_map(|s| (0..G).map(move |k| (s, k)));
		groups
			.filter(|&(s, k)| self.subs[s].groups[k] == Group::Serving)
			.map(|(s, k)| (self.stream(s, k), self.id(s, k)))
			.collect()
	}

	fn wake(&mut self, wake: Option<Key>) {
		if let Some(key) = wake {
			self.subs
				.iter_mut()
				.find(|sub| sub.place == Some(key))
				.expect("queued head")
				.awake = true;
		}
	}

	fn poll_open(&mut self, s: usize, k: usize) {
		let rank = self.stream(s, k);
		let place = self.subs[s].place.take();
		let key = match self.state.request(place, rank) {
			Request::Ask(place) if self.state.admitted < self.limit() => {
				let wake = self.state.leave(place, true);
				self.wake(wake);
				self.state.line.list((self.stream(s, k), self.id(s, k)));
				let from = self.class(s);
				self.subs[s].turn = self.state.admitted;
				self.state.line.regroup(from, self.class(s));
				self.subs[s].groups[k] = Group::Serving;
				return;
			}
			Request::Ask(place) => {
				self.subs[s].asked = true;
				place.unwrap_or_else(|| self.state.line.join(rank))
			}
			Request::Wait { key, wake } => {
				self.wake(wake);
				key
			}
		};
		self.subs[s].place = Some(key);
		let mut walk = Walk {
			waiting: self.subs.iter().filter_map(|sub| sub.place).collect(),
			resets: self.state.line.owed.len(),
		};
		let expected = walk.make_room(&self.serving(), |_| false);
		let mut last = None;
		let mut resets = Vec::new();
		while let Some((open, stream)) = self.state.line.victim(last) {
			let (t, j) = (stream.1 as usize / G, stream.1 as usize % G);
			self.subs[t].groups[j] = Group::Reset;
			self.subs[t].awake = true;
			self.state.line.reset(stream);
			last = Some(open);
			resets.push((open, stream));
		}
		assert_eq!(resets, expected, "the line resets what the walk does");
		assert_eq!(self.state.line.owed.len(), walk.resets);

		// TLC records rank at join. Run the real re-key and all its effects first,
		// then project the surviving place back to that label for state comparison.
		// Only Mixed can age a queued group. There is no competing place, so every
		// subsequent poll observes the current rank before any decision uses it.
		if let Some(old) = place
			&& old != key
		{
			assert_eq!(self.config, Config::Mixed);
			assert_eq!(self.state.line.len(), 1);
			assert_eq!(old.arrival, key.arrival);
			self.subs[s].place = Some(self.state.line.rerank(key, old.rank.0));
		}
	}

	fn poll(&mut self, s: usize, pick: Option<usize>) {
		let before = self.clone();
		if self.subs[s].cursor.can_open()
			&& let Some(k) = self.subs[s].opening()
		{
			self.poll_open(s, k);
		}
		let mut waiting = self.subs[s].opening();
		let groups = &self.subs[s].groups;
		let held = (0..G).filter(|&j| groups[j] == Group::Serving).map(|j| self.rank(s, j));
		let admit = self.subs[s].cursor.admit(
			waiting.map(|k| self.rank(s, k)),
			held,
			self.gave || self.config == Config::Mixed,
		);
		let next = match admit {
			Admit::All | Admit::Best => pick,
			Admit::None => None,
			Admit::Above(rank) => (0..G)
				.filter(|&j| groups[j] == Group::Cached)
				.max_by_key(|&j| self.rank(s, j))
				.filter(|&j| self.rank(s, j) > rank),
		};
		let Some(k) = next else {
			self.subs[s].cursor.take_rerank();
			if *self == before {
				self.subs[s].awake = false;
			}
			return;
		};
		if let Some(old) = self.subs[s].cursor.take(&mut waiting) {
			self.gave = true;
			self.subs[s].groups[old] = Group::Cached;
			let wake = self.state.leave(self.subs[s].place.take(), false);
			self.wake(wake);
		}
		self.subs[s].groups[k] = Group::Opening;
	}

	// Independent specification of Enabled, checked against actual successor generation.
	fn enabled(&self) -> bool {
		(self.config == Config::Mixed && !self.aged)
			|| self.subs.iter().any(|sub| {
				sub.awake
					|| sub.groups.iter().enumerate().any(|(k, g)| match g {
						Group::Fin | Group::Reset | Group::Pending => true,
						Group::Serving => !self.live(k),
						_ => false,
					})
			})
	}

	// Check the postcondition independently of the candidate search. Only a lower
	// subscription priority or a lower-ranked stream of this subscription may lose.
	fn blocked(&self, s: usize, k: usize) -> bool {
		self.state.admitted == self.limit()
			&& self.subs.iter().enumerate().all(|(t, sub)| {
				sub.groups.iter().enumerate().all(|(j, g)| {
					*g != Group::Serving
						|| !(self.config == Config::Priority && s == 0 && t == 1
							|| s == t && self.rank(s, k) > self.rank(t, j))
				})
			})
	}

	// Progress's lexicographic (Counted, Waits). State and age outweigh all changes
	// to places and waiting rank, and moving up one rank outweighs giving up a place.
	fn measure(&self) -> (i64, i64) {
		let g = G as i64;
		let scale = 2 * g + 1;
		let weight = S as i64 * (1 + 2 * (scale + 2 * g)) + 1;
		let mut counted = weight * i64::from(self.aged);
		let mut waits = 0;
		for (s, sub) in self.subs.iter().enumerate() {
			waits += i64::from(sub.asked) + i64::from(!sub.awake) + i64::from(sub.cursor.can_open());
			counted += i64::from(sub.place.is_some());
			for (k, group) in sub.groups.iter().enumerate() {
				let stage = match group {
					Group::Pending => 0,
					Group::Cached => 2,
					Group::Opening => {
						let key = k as i64 + 1;
						let rank = if self.history(k) {
							-key
						} else if self.ascending(s, k) {
							scale - key
						} else {
							scale + key
						};
						counted += 2 * (rank + g);
						4
					}
					Group::Serving => 7,
					Group::Fin | Group::Reset => 9,
					Group::Closed => 10,
				};
				counted += weight * stage;
			}
		}
		(counted, waits)
	}
}

impl<const S: usize, const G: usize> Machine for World<S, G> {
	type Event = Event;
	type Output = ();

	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		match event {
			Event::Poll(s, pick) => self.poll(s, pick),
			Event::Finish(s, k) => {
				self.state.line.unlist((self.stream(s, k), self.id(s, k)));
				self.subs[s].groups[k] = Group::Fin;
				self.subs[s].awake = true;
			}
			Event::Free(s, k) => {
				self.subs[s].groups[k] = Group::Closed;
				self.closed += 1;
				for sub in &mut self.subs {
					sub.awake |= std::mem::take(&mut sub.asked);
				}
			}
			Event::Arrive(k) => {
				self.subs[0].groups[k] = Group::Cached;
				self.subs[0].awake = true;
			}
			Event::Age => {
				let from = self.stream(0, 1);
				self.aged = true;
				if self.subs[0].groups[1] == Group::Serving {
					self.state.line.unlist((from, self.id(0, 1)));
					self.state.line.list((self.stream(0, 1), self.id(0, 1)));
				}
				let sub = &mut self.subs[0];
				sub.awake = true;
				if sub.opening() == Some(1) {
					sub.cursor.rerank();
				}
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if self.state.admitted > self.limit() {
			return Err("WithinCredit");
		}
		let line = &self.state.line;
		if !line.owed.iter().chain(&line.waiting).is_sorted()
			|| line.owed.union(&line.waiting).copied().collect::<BTreeSet<_>>()
				!= self.subs.iter().filter_map(|sub| sub.place).collect()
		{
			return Err("Line");
		}
		let serving = self.serving();
		if !line.streams().eq(serving.iter().copied()) {
			return Err("Listed");
		}
		// The classes where some open not yet owed credit outranks an open stream of its own.
		let newer = line.waiting.iter().filter_map(|key| {
			let (class, _) = key.split();
			let older = |(rank, _): &Stream| rank.split().0 == class && key.rank.0.preempts(*rank);
			serving.iter().any(older).then_some(Reverse(class))
		});
		if newer.collect::<BTreeSet<_>>() != line.newer {
			return Err("Newer");
		}
		for (s, sub) in self.subs.iter().enumerate() {
			if let Some(k) = sub.opening()
				&& !sub.awake
			{
				let stuck = (0..G).all(|j| sub.groups[j] != Group::Serving || self.rank(s, j) > self.rank(s, k));
				if stuck && (0..G).any(|j| sub.groups[j] == Group::Cached && self.rank(s, j) >= self.rank(s, k)) {
					return Err("NoHeadOfLine");
				}
			}
		}
		Ok(())
	}
}

impl<const S: usize, const G: usize> Explore for World<S, G> {
	fn events(&self, out: &mut Vec<Event>) {
		for (s, sub) in self.subs.iter().enumerate() {
			let mut cached = false;
			for (k, group) in sub.groups.iter().enumerate() {
				match group {
					Group::Pending => out.push(Event::Arrive(k)),
					Group::Cached if sub.awake => {
						out.push(Event::Poll(s, Some(k)));
						cached = true;
					}
					Group::Serving if !self.live(k) => out.push(Event::Finish(s, k)),
					Group::Fin | Group::Reset => out.push(Event::Free(s, k)),
					_ => {}
				}
			}
			if sub.awake && !cached {
				out.push(Event::Poll(s, None));
			}
		}
		if self.config == Config::Mixed && !self.aged {
			out.push(Event::Age);
		}
	}

	fn transition(&self, _: &Event, next: &Self, _: &[()]) -> Result<(), &'static str> {
		if !self.enabled() {
			return Err("Guarded");
		}
		if next.measure() <= self.measure() {
			return Err("Progress");
		}
		Ok(())
	}

	fn quiet(&self) -> Result<(), &'static str> {
		if self.enabled() {
			return Err("Guarded");
		}
		for (s, sub) in self.subs.iter().enumerate() {
			let top = (0..G).max_by_key(|&k| self.rank(s, k)).unwrap();
			if matches!(sub.groups[top], Group::Cached | Group::Opening) && !self.blocked(s, top) {
				return Err("TopDelivered");
			}
			for (k, g) in sub.groups.iter().enumerate() {
				match g {
					Group::Closed => {}
					Group::Serving if self.live(k) => {}
					Group::Opening if self.blocked(s, k) => {}
					Group::Cached if sub.opening().is_some_and(|w| self.blocked(s, w)) => {}
					_ => return Err("Ends"),
				}
			}
		}
		Ok(())
	}
}

// WF_vars(System) promises only that *some* enabled step eventually runs.
impl<const S: usize, const G: usize> Fair for World<S, G> {
	type Class = ();
	fn fairness(&self, _: &Event) -> Option<()> {
		Some(())
	}
	fn strong(_: &()) -> bool {
		false
	}
}

fn check<const S: usize, const G: usize>(config: Config, tlc: usize) {
	// live performs the exhaustive safety BFS and checks fair cycles on the same graph.
	let stats = klaw::checker(World::<S, G>::new(config))
		.exact()
		.live(&[Property::settles("Quiet", |w: &World<S, G>| !w.enabled())])
		.unwrap();
	assert_eq!(stats.distinct, tlc, "{config:?} {stats:?}");
}

#[test]
fn send_credit() {
	check::<2, 3>(Config::Base, 88_290);
}

#[test]
fn send_credit_live() {
	check::<2, 3>(Config::Live, 44_924);
}

#[test]
fn send_credit_priority() {
	check::<2, 3>(Config::Priority, 101_912);
}

#[test]
fn send_credit_streams() {
	check::<2, 3>(Config::Streams, 330_928);
}

#[test]
fn send_credit_mixed() {
	check::<1, 4>(Config::Mixed, 5_881);
}

/// Reach the four counterexamples to the model's Never* witnesses, so a missing
/// environment event cannot make a rule pass just by removing its premise.
#[test]
fn witnesses() {
	type Credit = World<2, 3>;
	let reaches =
		|config, goal: fn(&Credit, bool) -> bool| klaw::checker(Credit::new(config)).find(goal).unwrap().is_some();
	assert!(
		reaches(Config::Priority, |w, _| w
			.subs
			.iter()
			.any(|s| s.groups.contains(&Group::Reset))),
		"NeverPreempts"
	);
	assert!(reaches(Config::Base, |w, _| !w.state.line.is_empty()), "NeverWaits");
	assert!(reaches(Config::Base, |w, _| w.gave), "NeverGivesWay");
	assert!(
		reaches(Config::Base, |w, _| w.state.line.len() == 2
			&& w.subs.iter().any(
				|s| s.place != w.state.line.head() && s.groups.contains(&Group::Reset)
			)),
		"NeverResetsFromBehind"
	);
	assert!(
		reaches(Config::Live, |w, quiet| quiet
			&& w.subs.iter().any(|s| s.opening().is_some())),
		"NeverBlocked"
	);
}
