//! Which ends a switch remembers had no room, on a clock the tests move.

use std::collections::BTreeSet;

use super::*;
use crate::clock::Deadlines;

fn noop() -> kio::Waiter {
	kio::Waiter::noop()
}

/// A relay whose ends all accept at `svc` right here.
struct Pool {
	clock: Deadlines,
	/// Every dial and answer reads the ambient clock.
	_entered: kio::clock::Entered,
	switch: Switch,
	ends: BTreeMap<String, Acceptor>,
}

/// A dial an end has yet to answer. Dropping the dialer's side would hang up.
struct Asked {
	at: String,
	near: Dialed,
	incoming: Incoming,
}

impl Asked {
	fn accept(self) -> Open {
		let far = self.incoming.accept();
		Open {
			_near: self.near,
			_far: far,
		}
	}
}

/// A tunnel an end took.
struct Open {
	_near: Dialed,
	_far: (SendStream, RecvStream),
}

impl Pool {
	fn new(names: impl IntoIterator<Item = impl ToString>) -> Self {
		let clock = Deadlines::with_wall(Instant::ZERO, crate::clock::EPOCH);
		let (switch, _) = Switch::new(NodeId::new(1), clock.now());
		switch.reseed(1);
		let mut pool = Self {
			_entered: clock.enter(),
			clock,
			switch,
			ends: BTreeMap::new(),
		};
		for name in names {
			pool.claim(&name.to_string());
		}
		pool
	}

	fn claim(&mut self, name: &str) {
		let claim = Claim::new(path()).with_identity(identity(name));
		let acceptor = self.switch.accept(claim).unwrap();
		self.ends.insert(name.to_owned(), acceptor);
	}

	fn withdraw(&mut self, name: &str) {
		self.ends.remove(name).unwrap();
	}

	fn pass(&self, time: Duration) {
		self.clock.advance(self.clock.now().saturating_add(time));
	}

	/// Whom the last dial, or refusal, asks.
	fn asks(&self) -> Option<(String, Incoming)> {
		(self.ends.iter()).find_map(|(name, end)| match end.poll_accept(&noop()) {
			Poll::Ready(incoming) => Some((name.clone(), incoming)),
			Poll::Pending => None,
		})
	}

	fn send(&self, dial: Dial) -> Asked {
		let Poll::Ready(Ok(near)) = self.switch.poll_dial(&dial, &noop()) else {
			panic!("an end claims the path");
		};
		let (at, incoming) = self.asks().unwrap();
		Asked { at, near, incoming }
	}

	fn dial(&self) -> Asked {
		self.send(Dial::new(path()))
	}

	fn dial_to(&self, name: &str) -> Asked {
		let asked = self.send(Dial::new(path()).with_identity(identity(name)));
		assert_eq!(asked.at, name);
		asked
	}

	/// The end `asked` went to has no room. The next one asked, unless the dialer hears so.
	fn full(&self, asked: Asked) -> Option<Asked> {
		let Asked { mut near, incoming, .. } = asked;
		incoming.refuse(RefuseCode::NO_CAPACITY);
		let next = self.asks();
		let answer = near.answer.poll_accepted(&noop());
		match next {
			Some((at, incoming)) => {
				assert!(answer.is_pending());
				Some(Asked { at, near, incoming })
			}
			None => {
				let Poll::Ready(Err(Error::Refused(code))) = answer else {
					panic!("nobody else was asked");
				};
				assert_eq!(code, RefuseCode::NO_CAPACITY);
				None
			}
		}
	}

	/// Mark `name` full.
	fn fill(&self, name: &str) {
		assert!(self.full(self.dial_to(name)).is_none());
		assert!(self.marked().contains(name));
	}

	/// The ends that rank behind the others now.
	fn marked(&self) -> BTreeSet<String> {
		let now = self.clock.now();
		(self.switch.loads.lock().ends.iter())
			.filter(|(_, end)| end.full.is_some_and(|until| now < until))
			.map(|(identity, _)| identity.to_string())
			.collect()
	}

	/// The ends something is remembered of.
	fn known(&self) -> BTreeSet<String> {
		(self.switch.loads.lock().ends.keys())
			.map(Identity::to_string)
			.collect()
	}
}

fn path() -> Path {
	Path::new("svc").unwrap()
}

fn identity(name: &str) -> Identity {
	name.parse().unwrap()
}

fn names<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
	names.map(str::to_owned).into()
}

/// An end that had no room is not asked again while another takes every dial, however many tunnels
/// that has.
#[test]
fn a_full_end_ranks_behind_a_loaded_one() {
	let pool = Pool::new(["a", "b"]);
	let mut held: Vec<_> = (0..5).map(|_| pool.dial_to("b").accept()).collect();
	let next = pool.full(pool.dial_to("a"));
	assert!(next.is_none(), "it named its end");
	for _ in 0..50 {
		let asked = pool.dial();
		assert_eq!(asked.at, "b");
		held.push(asked.accept());
	}
}

/// The mark a refusal leaves outlasts the attempt it ends, though the dial goes on elsewhere.
#[test]
fn a_mark_outlasts_the_refused_attempt() {
	let pool = Pool::new(["a", "b"]);
	let _held = pool.dial_to("b").accept();
	let asked = pool.dial();
	assert_eq!(asked.at, "a", "the less loaded");
	let next = pool.full(asked).unwrap();
	assert_eq!(next.at, "b");
	assert_eq!(pool.marked(), names(["a"]));
	let _open = next.accept();
	assert_eq!(pool.marked(), names(["a"]), "another end took it");
	assert_eq!(pool.switch.loads.lock().ends[&identity("a")].tunnels, 0);
}

/// However many ends are full, dials get past them: each is asked no more than once, and few dials
/// find only full ones.
#[test]
fn dials_get_past_more_full_ends_than_one_may_ask() {
	const FULL_ENDS: usize = 3 * MAX_TRIES;
	for seed in 0..20 {
		let mut pool = Pool::new(0..FULL_ENDS);
		pool.switch.reseed(seed);
		pool.claim("room");
		let mut asked = BTreeSet::new();
		let mut held = Vec::new();
		let mut refused = 0;
		while held.len() < 2 * FULL_ENDS {
			let mut next = Some(pool.dial());
			while let Some(now) = next {
				if now.at == "room" {
					held.push(now.accept());
					break;
				}
				assert!(asked.insert(now.at.clone()), "{} is asked again", now.at);
				next = pool.full(now);
				refused += usize::from(next.is_none());
			}
		}
		assert!(refused <= FULL_ENDS / MAX_TRIES, "{refused} dials reached no room");
	}
}

/// With nobody else to ask, a dial still goes to the ends that had no room, and to whichever has
/// some by now.
#[test]
fn full_ends_are_asked_when_none_is_left() {
	let pool = Pool::new(["a", "b", "c"]);
	for _ in 0..2 {
		let mut asked = BTreeSet::new();
		let mut next = Some(pool.dial());
		while let Some(now) = next {
			asked.insert(now.at.clone());
			next = pool.full(now);
		}
		assert_eq!(asked, names(["a", "b", "c"]));
	}
	let open = pool.dial();
	let at = open.at.clone();
	let _open = open.accept();
	let again = pool.dial();
	assert_eq!(again.at, at, "the only one known to have room");
}

/// It has room again once it takes a tunnel, one it took ends, or its claim changes. A dial it
/// turned away, or that hung up, says nothing of the kind.
#[test]
fn a_mark_clears_once_the_end_may_have_room() {
	let mut pool = Pool::new(["a", "b"]);
	let early = pool.dial_to("a").accept();

	pool.fill("a");
	pool.fill("b");
	let open = pool.dial_to("a").accept();
	assert_eq!(pool.marked(), names(["b"]), "it took a tunnel");

	pool.fill("a");
	drop(early);
	assert_eq!(pool.marked(), names(["b"]), "one it took ended");
	pool.fill("a");
	drop(open);
	assert_eq!(pool.marked(), names(["b"]));

	pool.fill("a");
	let hung = pool.dial_to("a");
	drop(hung.near);
	drop(hung.incoming);
	let mut other = pool.dial_to("a");
	other.incoming.refuse(RefuseCode(0x40));
	assert!(other.near.answer.poll_accepted(&noop()).is_ready());
	drop(other.near);
	assert_eq!(pool.marked(), names(["a", "b"]));

	pool.withdraw("a");
	assert_eq!(pool.known(), names(["b"]), "nothing is remembered of an end that left");
	pool.claim("a");
	assert_eq!(pool.marked(), names(["b"]));
	pool.fill("a");
	pool.claim("c");
	assert_eq!(pool.marked(), names(["a", "b"]), "another end's claim says nothing");
}

/// It ranks with the others again after a while, though nothing was heard of it.
#[test]
fn a_mark_expires() {
	let pool = Pool::new(["a", "b"]);
	let _held = pool.dial_to("b").accept();
	pool.fill("a");
	pool.pass(FULL - Duration::from_nanos(1));
	let asked = pool.dial();
	assert_eq!(asked.at, "b");
	drop(asked);
	pool.pass(Duration::from_nanos(1));
	let asked = pool.dial();
	assert_eq!(asked.at, "a", "the less loaded");
	let _next = pool.full(asked);
	assert_eq!(pool.marked(), names(["a"]), "still full");
}

/// A refusal of a dial that went out before the end's claim changed marks neither an end that is
/// gone nor the one that claims in its place.
#[test]
fn a_late_refusal_marks_no_newer_claim() {
	let mut pool = Pool::new(["a", "b"]);
	let (first, second) = (pool.dial_to("a"), pool.dial_to("a"));
	pool.withdraw("a");
	pool.full(first);
	assert!(pool.marked().is_empty());
	pool.claim("a");
	pool.full(second);
	assert!(pool.marked().is_empty());
	assert!(pool.known().is_empty());
	pool.fill("a");

	// Nor is it known what a claim did while the dial's way was found.
	let mut pool = Pool::new(["a"]);
	let loads = pool.switch.loads.clone();
	let seen = loads.changes();
	pool.withdraw("a");
	let load = loads.enter(&identity("a"), seen);
	load.0.refuse();
	drop(load);
	assert!(pool.known().is_empty());
}

/// What the switch should remember, told by nothing but what the ends did.
#[derive(Default)]
struct Model {
	/// Until when each end ranks behind.
	marks: BTreeMap<String, Instant>,
	/// How many times each end claimed or withdrew.
	turns: BTreeMap<String, u64>,
}

/// A dial an end has, and what matters of it.
struct Waiting {
	asked: Asked,
	/// Its end's, when it was asked.
	turn: u64,
	tried: BTreeSet<String>,
	/// It goes on to others.
	retries: bool,
}

/// Whatever ends do, in whatever order, the switch marks those the model does, asks no marked end
/// while an unmarked one is left, and remembers no others.
#[test]
fn marks_follow_the_model() {
	for seed in 0..200 {
		let mut rng = SmallRng::seed_from_u64(seed);
		let mut pool = Pool::new(["a", "b", "c", "d"]);
		pool.switch.reseed(seed);
		let mut model = Model::default();
		let mut waiting: Vec<Waiting> = Vec::new();
		let mut open: Vec<(String, Open)> = Vec::new();
		// Whoever is asked ranks no worse than anyone else who could be.
		let ranks = |pool: &Pool, model: &Model, at: &str, tried: &BTreeSet<String>| {
			let now = pool.clock.now();
			let full = |name: &str| model.marks.get(name).is_some_and(|until| now < *until);
			let left = || pool.ends.keys().filter(|name| !tried.contains(*name));
			assert!(left().any(|name| name == at), "seed {seed}: {at} may not be asked");
			assert!(!full(at) || left().all(|name| full(name)), "seed {seed}: {at} is full");
		};
		for _ in 0..150 {
			let name = ["a", "b", "c", "d"][rng.random_range(0..4)];
			match rng.random_range(0..12) {
				0..=3 if !pool.ends.is_empty() => {
					let named = pool.ends.contains_key(name) && rng.random_bool(0.3);
					let asked = match named {
						true => pool.dial_to(name),
						false => pool.dial(),
					};
					if !named {
						ranks(&pool, &model, &asked.at, &BTreeSet::new());
					}
					waiting.push(Waiting {
						turn: model.turns.get(&asked.at).copied().unwrap_or(0),
						tried: BTreeSet::from([asked.at.clone()]),
						retries: !named && pool.ends.len() > 1,
						asked,
					});
				}
				4..=6 if !waiting.is_empty() => {
					let was = waiting.swap_remove(rng.random_range(0..waiting.len()));
					let Waiting {
						asked,
						turn,
						mut tried,
						retries,
					} = was;
					let at = asked.at.clone();
					if turn == model.turns.get(&at).copied().unwrap_or(0) {
						model.marks.insert(at, pool.clock.now().saturating_add(FULL));
					}
					let left = pool.ends.keys().any(|name| !tried.contains(name));
					let next = pool.full(asked);
					assert_eq!(next.is_some(), retries && left, "seed {seed}");
					if let Some(asked) = next {
						ranks(&pool, &model, &asked.at, &tried);
						tried.insert(asked.at.clone());
						waiting.push(Waiting {
							turn: model.turns.get(&asked.at).copied().unwrap_or(0),
							asked,
							tried,
							retries,
						});
					}
				}
				7 if !waiting.is_empty() => {
					let was = waiting.swap_remove(rng.random_range(0..waiting.len()));
					model.marks.remove(&was.asked.at);
					open.push((was.asked.at.clone(), was.asked.accept()));
				}
				8 if !waiting.is_empty() => {
					let was = waiting.swap_remove(rng.random_range(0..waiting.len()));
					was.asked.incoming.refuse(RefuseCode::REFUSED);
				}
				9 if !open.is_empty() => {
					let (at, tunnel) = open.swap_remove(rng.random_range(0..open.len()));
					drop(tunnel);
					model.marks.remove(&at);
				}
				10 => {
					match pool.ends.contains_key(name) {
						true => pool.withdraw(name),
						false => pool.claim(name),
					}
					model.marks.remove(name);
					*model.turns.entry(name.to_owned()).or_default() += 1;
				}
				11 => pool.pass(FULL.mul_f64(rng.random_range(0.0..0.7))),
				_ => {}
			}
			let now = pool.clock.now();
			model.marks.retain(|_, until| now < *until);
			let marks: BTreeSet<String> = model.marks.keys().cloned().collect();
			assert_eq!(pool.marked(), marks, "seed {seed}");
			let mut tunnels = BTreeMap::<String, usize>::new();
			let ends = (waiting.iter().map(|was| &was.asked.at)).chain(open.iter().map(|(at, _)| at));
			ends.for_each(|at| *tunnels.entry(at.clone()).or_default() += 1);
			for (identity, end) in &pool.switch.loads.lock().ends {
				let name = identity.to_string();
				let count = tunnels.remove(&name).unwrap_or(0);
				assert_eq!(end.tunnels, count, "seed {seed}: {name}");
				assert!(
					count > 0 || pool.ends.contains_key(&name),
					"seed {seed}: {name} is gone"
				);
			}
			assert!(tunnels.is_empty(), "seed {seed}: {tunnels:?} are not counted");
		}
	}
}

#[test]
fn only_the_first_answer_changes_the_load() {
	let pool = Pool::new(["a"]);
	let loads = &pool.switch.loads;
	let a = identity("a");
	let load = loads.enter(&a, loads.changes());
	let full = Verdict::Refused(RefuseCode::NO_CAPACITY);
	let (mut judge, awaited) = answer(full);
	judge.attach(&load);
	judge.settle(full);
	let until = pool.clock.now().saturating_add(FULL);
	pool.pass(FULL / 2);
	judge.settle(Verdict::Accepted);
	judge.settle(full);
	drop(judge);
	assert!(matches!(
		awaited.poll(&noop()),
		Poll::Ready(Verdict::Refused(RefuseCode::NO_CAPACITY))
	));
	drop(load);
	assert_eq!(loads.status(&a), Some((0, Some(until))));
}
