use std::{collections::BTreeMap, task::Poll, time::Duration};

use super::{
	Acceptor, Dialing, Flow, Incoming, Switch,
	flow::{End, Half, Waiting, pair},
};
use crate::{
	Identity, NodeId, Path,
	clock::{Deadlines, Instant},
	link::ResetCode,
	stream::{BACKLOG, Claim, Dial, Error, RefuseCode},
	wire::MAX_DATAGRAM,
};
use bytes::Bytes;

const FULL: Duration = Duration::from_secs(10);

fn identity(name: &str) -> Identity {
	name.parse().unwrap()
}

fn dial() -> Dial {
	Dial::new(Path::new("svc").unwrap())
}

struct Pool {
	clock: Deadlines,
	_entered: kio::clock::Entered,
	switch: Switch,
	ends: BTreeMap<&'static str, Acceptor>,
}

struct Asked {
	at: &'static str,
	near: Dialing,
	incoming: Incoming,
}

impl Asked {
	fn accept(mut self) -> (Flow, Flow) {
		let far = self.incoming.accept();
		let Poll::Ready(Ok(near)) = self.near.poll_accepted(&kio::Waiter::noop()) else {
			panic!("the flow was accepted");
		};
		(near, far)
	}

	fn refuse(mut self, code: RefuseCode) {
		self.incoming.refuse(code);
		let Poll::Ready(Err(error)) = self.near.poll_accepted(&kio::Waiter::noop()) else {
			panic!("a refusal ends the dial");
		};
		assert_eq!(error, Error::Refused(code));
	}
}

impl Pool {
	fn new() -> Self {
		let clock = Deadlines::with_wall(Instant::ZERO, crate::clock::EPOCH);
		let entered = clock.enter();
		let (switch, _) = Switch::new(NodeId::new(1), clock.now());
		let mut pool = Self {
			_entered: entered,
			clock,
			switch,
			ends: BTreeMap::new(),
		};
		pool.claim("a");
		pool.claim("b");
		pool
	}

	fn claim(&mut self, name: &'static str) {
		let claim = Claim::new(dial().path).with_identity(identity(name));
		self.ends.insert(name, self.switch.accept(claim).unwrap());
	}

	fn pass(&self, duration: Duration) {
		self.clock.advance(self.clock.now().saturating_add(duration));
	}

	fn status(&self, name: &str) -> Option<(usize, Option<Instant>)> {
		self.switch.loads().status(&identity(name))
	}

	fn start(&self, dial: Dial) -> Dialing {
		let Poll::Ready(Ok(near)) = self.switch.poll_dial(&dial, &kio::Waiter::noop()) else {
			panic!("an end claims this path");
		};
		near
	}

	fn ask(&self, name: Option<&str>) -> Asked {
		let near = self.start(match name {
			Some(name) => dial().with_identity(identity(name)),
			None => dial(),
		});
		for (&at, end) in &self.ends {
			if let Poll::Ready(incoming) = end.poll_accept(&kio::Waiter::noop()) {
				if let Some(name) = name {
					assert_eq!(at, name);
				}
				return Asked { at, near, incoming };
			}
		}
		panic!("no offer");
	}

	fn fill(&self, name: &str) {
		self.ask(Some(name)).refuse(RefuseCode::NO_CAPACITY);
	}
}

#[test]
fn only_later_dials_avoid_a_full_end() {
	let pool = Pool::new();
	let _held = pool.ask(Some("b")).accept();
	let first = pool.ask(None);
	assert_eq!(first.at, "a");
	first.refuse(RefuseCode::NO_CAPACITY);
	assert!(pool.ends["b"].poll_accept(&kio::Waiter::noop()).is_pending());
	let next = pool.ask(None);
	assert_eq!(next.at, "b");
	next.refuse(RefuseCode::NO_CAPACITY);
	assert_eq!(pool.ask(None).at, "a", "both marked, a has fewer flows");
}

#[test]
fn a_named_refusal_refreshes_the_cooldown() {
	let pool = Pool::new();
	let _held = pool.ask(Some("b")).accept();
	pool.fill("a");
	pool.pass(FULL / 2);
	pool.fill("a");
	pool.pass(FULL - Duration::from_nanos(1));
	assert_eq!(pool.ask(None).at, "b");
	pool.pass(Duration::from_nanos(1));
	assert_eq!(pool.ask(None).at, "a");
	assert_eq!(pool.status("a"), None);
}

#[test]
fn only_the_last_half_of_an_accepted_flow_frees_room() {
	let pool = Pool::new();
	pool.fill("a");
	let (near, far) = pool.ask(Some("a")).accept();
	assert_eq!(pool.status("a"), Some((1, None)));
	pool.fill("a");
	let marked = Some((1, Some(pool.clock.now().saturating_add(FULL))));
	drop(near);
	assert_eq!(pool.status("a"), marked);
	pool.pass(FULL / 2);
	drop(pool.ask(Some("a")));
	pool.ask(Some("a")).refuse(RefuseCode::REFUSED);
	assert_eq!(pool.status("a"), marked);
	drop(far);
	assert_eq!(pool.status("a"), None);
}

#[test]
fn a_late_refusal_counts_only_for_the_original_claim() {
	let mut pool = Pool::new();
	let _held = pool.ask(Some("b")).accept();
	let asked = pool.ask(None);
	drop(asked.near);
	asked.incoming.refuse(RefuseCode::NO_CAPACITY);
	assert_eq!(pool.ask(None).at, "b");

	let first = pool.ask(Some("a"));
	let second = pool.ask(Some("a"));
	pool.ends.remove("a");
	assert_eq!(pool.status("a"), Some((2, None)));
	first.refuse(RefuseCode::NO_CAPACITY);
	assert_eq!(pool.status("a"), Some((1, None)));
	pool.claim("a");
	second.refuse(RefuseCode::NO_CAPACITY);
	assert_eq!(pool.status("a"), None);
	pool.fill("a");
	pool.ends.remove("a");
	assert_eq!(pool.status("a"), None);
}

#[test]
fn a_full_backlog_marks_the_end_before_dial_returns() {
	let pool = Pool::new();
	let start = || pool.start(dial().with_identity(identity("a")));
	for _ in 0..BACKLOG {
		drop(start());
	}
	let mut overflow = start();
	let until = pool.clock.now().saturating_add(FULL);
	assert_eq!(pool.status("a"), Some((BACKLOG + 1, Some(until))));
	assert!(matches!(
		overflow.poll_accepted(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Refused(RefuseCode::NO_CAPACITY)))
	));
	drop(overflow);
	for _ in 0..BACKLOG {
		assert!(pool.ends["a"].poll_accept(&kio::Waiter::noop()).is_ready());
	}
	assert_eq!(pool.status("a"), Some((0, Some(until))));
	assert_eq!(pool.ask(None).at, "b");
}

fn recv(flow: &Flow) -> Poll<Result<Option<Bytes>, Error>> {
	flow.poll_recv(&kio::Waiter::noop())
}

fn got(payload: &'static [u8]) -> Poll<Result<Option<Bytes>, Error>> {
	Poll::Ready(Ok(Some(Bytes::from_static(payload))))
}

/// A flow without room loses its oldest datagrams, never the newest, however large that is, and
/// each direction has room of its own.
#[test]
fn a_full_flow_loses_the_oldest() {
	let place = size_of::<Bytes>();
	let (near, far) = pair(2 * (place + 1), MAX_DATAGRAM);
	for payload in [&b"1"[..], b"2", b"3"] {
		near.send(payload).unwrap();
	}
	far.send(&b"back"[..]).unwrap();
	assert_eq!(recv(&far), got(b"2"));
	assert_eq!(recv(&far), got(b"3"));
	assert_eq!(recv(&far), Poll::Pending);
	assert_eq!(recv(&near), got(b"back"));

	near.send(&b"small"[..]).unwrap();
	near.send(vec![7; 10 * place]).unwrap();
	assert_eq!(recv(&far), Poll::Ready(Ok(Some(vec![7; 10 * place].into()))));

	// Empty ones take room too.
	for _ in 0..1000 {
		near.send(Bytes::new()).unwrap();
	}
	let held = std::iter::from_fn(|| match recv(&far) {
		Poll::Ready(Ok(Some(payload))) => Some(payload),
		_ => None,
	});
	assert_eq!(held.count(), 2);
}

/// A flow lines up once however much it has, until a turn leaves it empty, and hears of a reset
/// meanwhile.
#[test]
fn a_flow_lines_up_once() {
	let (noop, line) = (&kio::Waiter::noop(), &Waiting::default());
	let (near, far) = pair(1000, MAX_DATAGRAM);
	assert!(far.poll_line(line, noop).is_pending());
	near.send(&b"1"[..]).unwrap();
	let Poll::Ready(Ok(Some(half))) = far.poll_line(line, noop) else {
		panic!("nothing to line up with");
	};
	near.send(&b"2"[..]).unwrap();
	assert!(far.poll_line(line, noop).is_pending(), "in line already");
	assert_eq!(half.take(1000, 1), (Some(Bytes::from_static(b"1")), true));
	assert_eq!(half.take(1000, 1), (Some(Bytes::from_static(b"2")), false));
	assert!(far.poll_line(line, noop).is_pending());

	near.send(&b"3"[..]).unwrap();
	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(Some(_)))));
	near.end(End::Finished);
	assert!(far.poll_line(line, noop).is_pending(), "it still has a turn to take");
	assert_eq!(half.take(1000, 1), (Some(Bytes::from_static(b"3")), false));
	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(None))));

	let (near, far) = pair(1000, MAX_DATAGRAM);
	near.send(&b"lost"[..]).unwrap();
	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(Some(_)))));
	near.end(End::Reset(ResetCode::UNAUTHORIZED));
	assert!(matches!(
		far.poll_line(line, noop),
		Poll::Ready(Err(Error::Reset(ResetCode::UNAUTHORIZED)))
	));
}

/// Only while those in line hold too much between them does a turn shed what is over the flow's
/// share, and it always keeps one datagram.
#[test]
fn a_full_line_sheds_what_is_over_the_share() {
	let (noop, line) = (&kio::Waiter::noop(), &Waiting::default());
	let lined = |datagrams: u8| {
		let (near, far) = pair(1000, MAX_DATAGRAM);
		for n in 0..datagrams {
			near.send(vec![n; 100 - size_of::<Bytes>()]).unwrap();
		}
		let Poll::Ready(Ok(Some(half))) = far.poll_line(line, noop) else {
			panic!("nothing to line up with");
		};
		(near, far, half)
	};
	let (busy, quiet) = (lined(8), lined(1));
	assert_eq!(line.bytes(), 900);
	let turn = |half: &Half, limit, flows| {
		let (payload, lined) = half.take(limit, flows);
		(payload.map(|payload| payload[0]), lined)
	};
	// Far over its share, but there is room.
	assert_eq!(turn(&busy.2, 900, 100), (Some(0), true));
	// Only as much as makes room, and only from the one over its share.
	assert_eq!(turn(&quiet.2, 600, 2), (Some(0), false));
	assert_eq!(turn(&busy.2, 600, 2), (Some(2), true));
	assert_eq!(line.bytes(), 500);
	assert_eq!(turn(&busy.2, 0, 2), (Some(7), false));
	assert_eq!(turn(&busy.2, 0, 2), (None, false));
	assert_eq!(line.bytes(), 0);
}

/// What the flows in line hold is counted however each comes to leave it.
#[test]
fn the_line_counts_what_waits() {
	let (noop, line) = (&kio::Waiter::noop(), &Waiting::default());
	let (near, far) = pair(300, MAX_DATAGRAM);
	near.send(vec![0; 100]).unwrap();
	let Poll::Ready(Ok(Some(half))) = far.poll_line(line, noop) else {
		panic!("nothing to line up with");
	};
	let one = line.bytes();
	near.send(vec![0; 100]).unwrap();
	assert_eq!(line.bytes(), 2 * one);
	near.send(vec![0; 100]).unwrap();
	assert_eq!(line.bytes(), 2 * one, "it lost its oldest");
	half.leave();
	assert_eq!(line.bytes(), 0);
	near.send(vec![0; 100]).unwrap();
	assert_eq!(line.bytes(), 0, "no longer in line");

	assert!(matches!(far.poll_line(line, noop), Poll::Ready(Ok(Some(_)))));
	assert_eq!(line.bytes(), 2 * one);
	near.end(End::Reset(ResetCode::CANCELLED));
	assert_eq!(line.bytes(), 0);
}

/// What came before a clean end is still read, and a reset drops it.
#[test]
fn an_end_reaches_the_other_side() {
	let (near, far) = pair(1000, MAX_DATAGRAM);
	near.send(&b"last"[..]).unwrap();
	drop(near);
	assert_eq!(recv(&far), got(b"last"));
	assert_eq!(recv(&far), Poll::Ready(Ok(None)));
	assert_eq!(far.send(&b"late"[..]), Err(Error::Closed));

	let (near, far) = pair(1000, MAX_DATAGRAM);
	near.send(&b"last"[..]).unwrap();
	near.end(End::Reset(ResetCode::UNAUTHORIZED));
	drop(near);
	let cut = Error::Reset(ResetCode::UNAUTHORIZED);
	assert_eq!(recv(&far), Poll::Ready(Err(cut)));
	assert_eq!(far.send(&b"late"[..]), Err(cut));
}

/// With two ends, the switch always compares both. Model their rank from the offers,
/// answers and claim changes alone, including answers still in flight across a change.
#[test]
fn datagram_choices_follow_the_model() {
	use rand::{RngExt as _, SeedableRng as _, rngs::SmallRng};

	#[derive(Default)]
	struct Model {
		claim: usize,
		active: usize,
		until: Option<Instant>,
	}

	for seed in 0..100 {
		let mut rng = SmallRng::seed_from_u64(seed);
		let mut pool = Pool::new();
		pool.switch.loads().reseed(seed);
		let mut model = BTreeMap::from([("a", Model::default()), ("b", Model::default())]);
		let mut pending: Vec<(Asked, usize)> = Vec::new();
		let mut open = Vec::new();
		for step in 0..150 {
			let now = pool.clock.now();
			let name = ["a", "b"][rng.random_range(0..2)];
			match rng.random_range(0..10) {
				0..=3 => {
					let named = rng.random_bool(0.25);
					let asked = pool.ask(named.then_some(name));
					if !named {
						let rank = |end: &Model| (end.until.is_some_and(|until| now < until), end.active);
						assert_eq!(
							rank(&model[asked.at]),
							model.values().map(rank).min().unwrap(),
							"seed {seed}, step {step}"
						);
					}
					let end = model.get_mut(asked.at).unwrap();
					end.active += 1;
					pending.push((asked, end.claim));
				}
				answer @ 4..=6 if !pending.is_empty() => {
					let (asked, claim) = pending.swap_remove(rng.random_range(0..pending.len()));
					let end = model.get_mut(asked.at).unwrap();
					if answer == 4 {
						end.until = None;
						open.push((asked.at, asked.accept()));
					} else {
						end.active -= 1;
						if claim == end.claim {
							end.until = Some(now.saturating_add(FULL));
						}
						if answer == 5 {
							asked.refuse(RefuseCode::NO_CAPACITY);
						} else {
							drop(asked.near);
							asked.incoming.refuse(RefuseCode::NO_CAPACITY);
						}
					}
				}
				7 if !open.is_empty() => {
					let (at, flow) = open.swap_remove(rng.random_range(0..open.len()));
					drop(flow);
					let end = model.get_mut(at).unwrap();
					end.active -= 1;
					end.until = None;
				}
				8 => {
					pool.ends.remove(name);
					pool.claim(name);
					let end = model.get_mut(name).unwrap();
					end.claim += 1;
					end.until = None;
				}
				9 => pool.pass(FULL / 3),
				_ => {}
			}
			let now = pool.clock.now();
			for (name, end) in &model {
				let (count, mark) = pool.status(name).unwrap_or_default();
				assert_eq!(count, end.active, "seed {seed}, step {step}, {name}");
				// Expired marks are pruned lazily when the routes compete.
				assert_eq!(
					mark.filter(|t| now < *t),
					end.until.filter(|t| now < *t),
					"seed {seed}, step {step}, {name}"
				);
			}
		}
	}
}
