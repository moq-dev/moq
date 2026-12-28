use std::{
	collections::BTreeSet,
	sync::Arc,
	task::{Context, Wake, Waker},
};

use klaw::{Disabled, History, Machine, ReplayCx, Step};
use test_env::schedule::Signal;

use super::{
	levels::{Bucket, Levels},
	tickets::Tickets,
	*,
};

// ---- State graph of the level path: the shipped `Levels`, `WaitKey` and `Held`, with a
// waiter being a task's index, so states merge.

const TASKS: usize = 3;
const TOP: u64 = 2;
const SERIAL: u64 = 1;

impl Bucket for BTreeSet<usize> {
	fn take(&mut self) -> Self {
		std::mem::take(self)
	}

	fn is_empty(&self) -> bool {
		BTreeSet::is_empty(self)
	}
}

/// A task, cut where another thread can run: between judging and registering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Phase {
	/// About to poll.
	Ready,
	/// Its poll returned this token, not registered yet.
	Pending(WaitToken<()>),
	/// Registered.
	Parked(WaitToken<()>),
	Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LevelModel<const N: usize> {
	/// Whether publishing keeps the highest level, as `Keyed::publish` does.
	monotone: bool,
	/// Whether registering judges the key again under the lock, as `Keyed::join` does.
	recheck: bool,
	facts: Facts,
	levels: Levels<BTreeSet<usize>>,
	/// Writers past their publish that have yet to drain.
	drains: u8,
	writes: u8,
	tasks: [(Phase, bool, Option<Held>); N],
	/// Polls left that nothing woke, as when another arm of the task's select fires.
	spurious: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LevelEvent {
	Publish(u64),
	Close,
	Drain,
	Judge(usize),
	Register(usize),
	Spurious(usize),
}

impl<const N: usize> LevelModel<N> {
	fn new() -> Self {
		Self {
			monotone: true,
			recheck: true,
			facts: Facts::default(),
			levels: Levels::default(),
			drains: 0,
			writes: 3,
			tasks: [(Phase::Ready, true, None); N],
			spurious: 1,
		}
	}

	/// The last task waits for the second level and the rest for the first, so a write can
	/// meet some keys and not others.
	fn wants(task: usize) -> u64 {
		1 + u64::from(task == N - 1)
	}

	/// The side-effect-free oracle: whoever is parked on a met key has been woken, once no
	/// writer is between its publish and its drain.
	fn stranded(&self) -> bool {
		self.drains == 0
			&& self.tasks.iter().any(
				|(phase, woken, _)| matches!(phase, Phase::Parked(token) if token.key.met(token.seen, &self.facts) && !woken),
			)
	}

	fn judge(&mut self, task: usize) {
		let key = WaitKey::AtLeast(0, Self::wants(task));
		self.tasks[task].1 = false;
		self.tasks[task].0 = match key.met(self.facts.generation, &self.facts) {
			true => Phase::Done,
			false => Phase::Pending(WaitToken {
				target: (),
				// No level waiter reads its generation, so it only splits states.
				seen: 0,
				key,
			}),
		};
	}
}

impl<const N: usize> Machine for LevelModel<N> {
	type Event = LevelEvent;

	fn events(&self, out: &mut Vec<LevelEvent>) {
		use LevelEvent::*;
		// Only a level that may fall can tell a write of zero from no write.
		out.extend((u64::from(self.monotone)..=TOP).map(Publish));
		out.extend([Close, Drain]);
		for task in 0..N {
			out.extend([Judge(task), Register(task), Spurious(task)]);
		}
	}

	fn step(&self, event: LevelEvent, cx: &mut Step<'_, Self>) -> Result<(), Disabled> {
		use LevelEvent::*;
		let mut next = self.clone();
		match event {
			Publish(level) if self.writes > 0 && !self.facts.closed => {
				next.writes -= 1;
				next.drains += 1;
				next.facts.levels[0] = if self.monotone {
					level.max(self.facts.levels[0])
				} else {
					level
				};
			}
			Close if !self.facts.closed => {
				next.drains += 1;
				next.facts.closed = true;
			}
			Drain if self.drains > 0 => {
				next.drains -= 1;
				let reached = if self.facts.closed {
					u64::MAX
				} else {
					self.facts.levels[0]
				};
				let mut met = BTreeSet::new();
				next.levels.drain(reached, |bucket| met.extend(bucket));
				for task in met {
					next.tasks[task].1 = true;
				}
			}
			Judge(task) if matches!(self.tasks[task], (Phase::Ready | Phase::Parked(_), true, _)) => next.judge(task),
			Spurious(task) if self.spurious > 0 && matches!(self.tasks[task], (Phase::Parked(_), false, _)) => {
				next.spurious -= 1;
				next.judge(task);
			}
			Register(task) => {
				let (Phase::Pending(token), _, held) = self.tasks[task] else {
					return Err(Disabled);
				};
				let WaitKey::AtLeast(_, level) = token.key else {
					unreachable!()
				};
				next.tasks[task].0 = Phase::Parked(token);
				let stands =
					held.is_some_and(|held| held.stands(SERIAL, level, self.facts.levels[0], self.facts.closed));
				if !stands {
					next.levels.join(level).insert(task);
					next.tasks[task].2 = Some(Held {
						target: SERIAL,
						level,
						tag: 0,
					});
					if self.recheck && token.key.met(token.seen, &self.facts) {
						next.tasks[task].1 = true;
					}
				}
			}
			_ => return Err(Disabled),
		}
		cx.replace(next);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if self.stranded() { Err("LostWake") } else { Ok(()) }
	}

	fn quiet(&self) -> Result<(), &'static str> {
		let done = self.tasks.iter().all(|(phase, ..)| *phase == Phase::Done);
		if done { Ok(()) } else { Err("Unfinished") }
	}
}

#[test]
fn a_level_waiter_is_woken_exactly_when_its_key_is_met() {
	let report = klaw::checker(LevelModel::<TASKS>::new())
		.audit_limit(2_000)
		.cover("a write woke some and not others", |m| {
			m.tasks[0].1 && matches!(m.tasks[2], (Phase::Parked(_), false, _))
		})
		.cover("published between judging and registering", |m| {
			m.drains == 0 && matches!(m.tasks[0].0, Phase::Pending(token) if token.key.met(0, &m.facts))
		})
		.cover_step("skipped registering", |m, event, next| {
			matches!(event, LevelEvent::Register(_)) && m.levels == next.levels
		})
		.check()
		.unwrap();
	println!("levels: {:?}", report.stats);
	assert!(report.stats.quiet > 0);
}

#[test]
fn a_level_that_falls_strands_a_waiter_that_skipped_registering() {
	let error = klaw::checker(LevelModel {
		monotone: false,
		..LevelModel::<TASKS>::new()
	})
	.check()
	.unwrap_err();
	println!("not monotone: {error}");
	assert_eq!(error.rule(), Some("LostWake"));
}

#[test]
fn registering_without_judging_again_strands_a_waiter() {
	let error = klaw::checker(LevelModel {
		recheck: false,
		..LevelModel::<TASKS>::new()
	})
	.check()
	.unwrap_err();
	println!("no recheck: {error}");
	assert_eq!(error.rule(), Some("LostWake"));
}

// ---- State graph of the queue's tickets.

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TicketModel {
	/// Whether a pop that leaves passes its wake on, as `Queue::leave` does.
	forward: bool,
	tickets: Tickets<usize>,
	items: usize,
	pushes: u8,
	cancels: u8,
	spurious: u8,
	/// Each pop's ticket and pending wake, or `None` once it is done or dropped.
	pops: [Option<(Option<u64>, bool)>; TASKS],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TicketEvent {
	Push,
	/// A pop that holds no ticket takes an item first.
	Barge,
	Poll(usize),
	Spurious(usize),
	Cancel(usize),
}

impl TicketModel {
	fn new() -> Self {
		Self {
			forward: true,
			tickets: Tickets::default(),
			items: 0,
			pushes: 3,
			cancels: 1,
			spurious: 1,
			pops: [Some((None, true)); TASKS],
		}
	}

	fn settle(&mut self) {
		let pops = &mut self.pops;
		self.tickets.settle(self.items, |pop| {
			pops[pop].as_mut().expect("a ticket's pop is live").1 = true
		});
	}

	/// `Queue::poll_ticket`, whose one critical section is one step.
	fn poll(&mut self, pop: usize) {
		let (ticket, _) = self.pops[pop].take().expect("live");
		if let Some(id) = ticket {
			self.tickets.leave(id);
		}
		match self.items.checked_sub(1) {
			Some(items) => {
				self.items = items;
				self.settle();
			}
			None => self.pops[pop] = Some((Some(self.tickets.wait(pop)), false)),
		}
	}

	/// The key oracle: everyone whose key is met is woken.
	fn everyone_met_is_woken(&self) -> bool {
		self.items == 0 || self.tickets.waiting() == 0
	}
}

impl Machine for TicketModel {
	type Event = TicketEvent;

	fn events(&self, out: &mut Vec<TicketEvent>) {
		use TicketEvent::*;
		out.extend([Push, Barge]);
		for pop in 0..TASKS {
			out.extend([Poll(pop), Spurious(pop), Cancel(pop)]);
		}
	}

	fn step(&self, event: TicketEvent, cx: &mut Step<'_, Self>) -> Result<(), Disabled> {
		use TicketEvent::*;
		let mut next = self.clone();
		match event {
			Push if self.pushes > 0 => {
				next.pushes -= 1;
				next.items += 1;
				next.settle();
			}
			Barge if self.items > 0 => next.items -= 1,
			Poll(pop) if matches!(self.pops[pop], Some((_, true))) => next.poll(pop),
			Spurious(pop) if self.spurious > 0 && matches!(self.pops[pop], Some((_, false))) => {
				next.spurious -= 1;
				next.poll(pop);
			}
			Cancel(pop) if self.cancels > 0 && self.pops[pop].is_some() => {
				next.cancels -= 1;
				if let Some((Some(id), _)) = next.pops[pop].take() {
					next.tickets.leave(id);
					if self.forward {
						next.settle();
					}
				}
			}
			_ => return Err(Disabled),
		}
		cx.replace(next);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let awake = self.pops.iter().flatten().filter(|(_, woken)| *woken).count();
		if self.tickets.waiting() > 0 && awake < self.items {
			return Err("LostWake");
		}
		Ok(())
	}

	fn quiet(&self) -> Result<(), &'static str> {
		// Barging can take every item, so pops may be left waiting, but never beside one.
		if self.items > 0 && self.pops.iter().any(Option::is_some) {
			return Err("ItemBesideASleepingPop");
		}
		Ok(())
	}
}

/// Ticket numbers only say who came first, and which pop is whose.
fn tickets_key(model: &TicketModel) -> impl Clone + Eq + std::hash::Hash + use<> {
	let mut ids: Vec<u64> = model.pops.iter().flatten().filter_map(|(ticket, _)| *ticket).collect();
	ids.sort_unstable();
	let rank = |id: u64| ids.binary_search(&id).ok();
	let pops = model
		.pops
		.map(|pop| pop.map(|(ticket, woken)| (ticket.and_then(rank), woken)));
	(model.items, model.pushes, model.cancels, model.spurious, pops)
}

#[test]
fn a_pop_is_woken_for_every_item() {
	let merged = klaw::checker(TicketModel::new())
		.quotient(tickets_key)
		.audit_limit(2_000)
		.cover("one item woke one of several", |m| {
			m.items == 1 && m.tickets.waiting() > 0
		})
		.check()
		.unwrap();
	println!("tickets: {:?}", merged.stats);
	assert!(merged.stats.quiet > 0);
}

#[test]
fn waking_one_without_passing_it_on_strands_an_item() {
	let error = klaw::checker(TicketModel {
		forward: false,
		..TicketModel::new()
	})
	.quotient(tickets_key)
	.check()
	.unwrap_err();
	println!("no forwarding: {error}");
	assert_eq!(error.rule(), Some("LostWake"));
}

/// `NonEmpty` can't be the oracle for waking one: a correct wake-one queue breaks "whoever's
/// key is met is woken" on its first push.
#[test]
fn a_key_cannot_judge_waking_one() {
	let found = klaw::checker(TicketModel::new())
		.quotient(tickets_key)
		.find(|m| !m.everyone_met_is_woken())
		.unwrap();
	println!("key oracle: {found:?}");
}

// ---- The same rules over the real locks, lists and wakers, by replay.

/// The level path, cut at its lock boundaries as the model is.
struct RealLevel;

struct Observed {
	enabled: Vec<LevelEvent>,
	stranded: bool,
	done: bool,
}

impl History for RealLevel {
	type Event = LevelEvent;
	type Observation = Observed;

	fn events(&self, _: &[LevelEvent], seen: &Observed, out: &mut Vec<LevelEvent>) {
		out.extend_from_slice(&seen.enabled);
	}

	fn replay(&self, trace: &[LevelEvent], _: &mut ReplayCx) -> Result<Observed, Disabled> {
		use LevelEvent::*;
		const READERS: usize = 2;
		const WRITES: usize = 2;
		let channel = Channel::with_levels(std::cell::Cell::new(0u64), |value| [value.get(), 0]);
		let readers: [_; READERS] = std::array::from_fn(|_| {
			let (signal, waker) = Signal::new();
			(signal, Waiter::new(waker))
		});
		let mut woken = [true; READERS];
		let mut tokens: [Option<WaitToken<_>>; READERS] = [const { None }; READERS];
		let mut parked = [false; READERS];
		let mut held = [const { None }; READERS];
		let mut done = [false; READERS];
		let mut drains = 0;
		for event in trace {
			match *event {
				Publish(level) => {
					// `Mut`'s drop, up to its wake.
					let guard = channel.read();
					guard.set(level);
					channel.publish_level(&guard);
					channel.publish(false);
					drains += 1;
				}
				Close => {
					let _guard = channel.read();
					channel.publish(true);
					drains += 1;
				}
				Drain => {
					channel.wake(channel.is_closed());
					drains -= 1;
				}
				Judge(reader) | Spurious(reader) => {
					woken[reader] = false;
					parked[reader] = false;
					match channel.poll_level(0, 1 + reader as u64) {
						Poll::Ready(_) => done[reader] = true,
						Poll::Pending(token) => tokens[reader] = Some(token),
					}
				}
				Register(reader) => {
					let token = tokens[reader].take().expect("enabled");
					held[reader] = token.park(&readers[reader].1, held[reader]);
					parked[reader] = true;
				}
			}
			for (reader, (signal, _)) in readers.iter().enumerate() {
				woken[reader] |= signal.take();
			}
		}
		let facts = channel.facts();
		let stranded = drains == 0
			&& (0..READERS).any(|reader| {
				parked[reader] && !woken[reader] && WaitKey::AtLeast(0, 1 + reader as u64).met(0, &facts)
			});
		let mut enabled = Vec::new();
		let writes = trace.iter().filter(|event| matches!(event, Publish(_))).count();
		if !facts.closed {
			enabled.push(Close);
			if writes < WRITES {
				enabled.extend([Publish(1), Publish(2)]);
			}
		}
		if drains > 0 {
			enabled.push(Drain);
		}
		let spurious = trace.iter().any(|event| matches!(event, Spurious(_)));
		for reader in 0..READERS {
			if tokens[reader].is_some() {
				enabled.push(Register(reader));
			} else if !done[reader] && woken[reader] {
				enabled.push(Judge(reader));
			} else if parked[reader] && !spurious {
				enabled.push(Spurious(reader));
			}
		}
		Ok(Observed {
			enabled,
			stranded,
			done: done == [true; READERS],
		})
	}

	fn invariant(&self, seen: &Observed) -> Result<(), &'static str> {
		if seen.stranded { Err("LostWake") } else { Ok(()) }
	}

	fn quiet(&self, seen: &Observed) -> Result<(), &'static str> {
		seen.done.then_some(()).ok_or("Unfinished")
	}
}

#[test]
fn real_level_waiters_lose_no_wake() {
	let report = klaw::history(RealLevel)
		.max_depth(16)
		.threads(4.try_into().unwrap())
		.check()
		.unwrap();
	println!("real levels: {:?}", report.stats);
	assert!(report.stats.quiet > 0);

	// The same bounds as a state graph, where histories that meet merge.
	let merged = klaw::checker(LevelModel::<2> {
		writes: 2,
		..LevelModel::new()
	})
	.check()
	.unwrap();
	println!("the same, merged: {:?}", merged.stats);
}

/// The queue's `&Waiter` polls, now registering in a second critical section, against its
/// tickets on the same queue.
struct RealQueue;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueEvent {
	Push,
	Close,
	/// A `poll_pop` that takes an item, or its first half.
	Judge,
	/// Its second half.
	Register,
	Poll(usize),
	Cancel(usize),
}

struct QueueSeen {
	enabled: Vec<QueueEvent>,
	stranded: bool,
	done: bool,
}

impl History for RealQueue {
	type Event = QueueEvent;
	type Observation = QueueSeen;

	fn events(&self, _: &[QueueEvent], seen: &QueueSeen, out: &mut Vec<QueueEvent>) {
		out.extend_from_slice(&seen.enabled);
	}

	fn replay(&self, trace: &[QueueEvent], _: &mut ReplayCx) -> Result<QueueSeen, Disabled> {
		use QueueEvent::*;
		const PUSHES: usize = 2;
		let queue = Queue::new();
		let (signal, waker) = Signal::new();
		let waiter = Waiter::new(waker);
		let mut token = None;
		let (mut woken, mut parked, mut finished) = (true, false, false);
		let mut pops: [_; 2] = std::array::from_fn(|_| {
			let (signal, waker) = Signal::new();
			(Some(Pop::new(queue.clone())), signal, waker, true)
		});
		for event in trace {
			match *event {
				Push => assert!(queue.try_push(()).is_ok()),
				Close => queue.close(),
				Judge => {
					(woken, parked) = (false, false);
					match queue.pop_token() {
						super::Poll::Ready(_) => finished = true,
						super::Poll::Pending(wait) => token = Some(wait),
					}
				}
				Register => {
					token.take().expect("enabled").park(&waiter, None);
					parked = true;
				}
				Poll(pop) => {
					let (slot, _, waker, woken) = &mut pops[pop];
					*woken = false;
					let polled = slot.as_mut().expect("enabled").poll(&Context::from_waker(waker));
					if polled.is_ready() {
						*slot = None;
					}
				}
				Cancel(pop) => pops[pop].0 = None,
			}
			woken |= signal.take();
			for (_, signal, _, woken) in &mut pops {
				*woken |= signal.take();
			}
		}
		let facts = Facts {
			len: queue.len(),
			closed: queue.is_closed(),
			..Facts::default()
		};
		// The waiter's rule is its key. The tickets' is the count, unless the queue closed.
		let asleep = pops.iter().filter(|(pop, _, _, woken)| pop.is_some() && !woken).count();
		let awake = pops.iter().filter(|(pop, _, _, woken)| pop.is_some() && *woken).count();
		let stranded = (parked && !woken && WaitKey::NonEmpty.met(0, &facts))
			|| (asleep > 0 && (facts.closed || awake < facts.len));

		let mut enabled = Vec::new();
		if !facts.closed {
			enabled.push(Close);
			if trace.iter().filter(|event| **event == Push).count() < PUSHES {
				enabled.push(Push);
			}
		}
		if token.is_some() {
			enabled.push(Register);
		} else if woken && !finished {
			enabled.push(Judge);
		}
		let cancelled = trace.iter().any(|event| matches!(event, Cancel(_)));
		for (at, (pop, _, _, woken)) in pops.iter().enumerate() {
			if pop.is_some() {
				if *woken {
					enabled.push(Poll(at));
				}
				if !cancelled {
					enabled.push(Cancel(at));
				}
			}
		}
		let done = finished && pops.iter().all(|(pop, ..)| pop.is_none());
		Ok(QueueSeen {
			enabled,
			stranded,
			done,
		})
	}

	fn invariant(&self, seen: &QueueSeen) -> Result<(), &'static str> {
		if seen.stranded { Err("LostWake") } else { Ok(()) }
	}

	fn quiet(&self, seen: &QueueSeen) -> Result<(), &'static str> {
		seen.done.then_some(()).ok_or("Unfinished")
	}
}

#[test]
fn real_queue_waiters_lose_no_wake() {
	let report = klaw::history(RealQueue)
		.max_depth(16)
		.threads(4.try_into().unwrap())
		.check()
		.unwrap();
	println!("real queue: {:?}", report.stats);
	assert!(report.stats.quiet > 0);
}

// ---- What tokens leave as it is.

/// Runs `poll` inline when woken, as an executor may.
struct Inline<F>(F);

impl<F: Fn() + Send + Sync + 'static> Wake for Inline<F> {
	fn wake(self: Arc<Self>) {
		(self.0)();
	}
}

/// Deferring the registration doesn't defer the wake: the writer still wakes from inside
/// whatever locks its caller holds, so `Hold` is needed as before.
#[test]
fn a_token_waiter_still_needs_hold() {
	for hold in [false, true] {
		let outer = Arc::new(std::sync::Mutex::new(()));
		let reentered = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let waker = Waker::from(Arc::new(Inline({
			let (outer, reentered) = (outer.clone(), reentered.clone());
			move || reentered.store(outer.try_lock().is_err(), std::sync::atomic::Ordering::SeqCst)
		})));

		let producer = producer(0u64, |value| [*value, 0]);
		let level = Level::new(producer.consume(), 0);
		let mut park = Park::default();
		assert!(park.poll(&Context::from_waker(&waker), || level.token(1)).is_pending());

		{
			// Declared first, so it drops last: the wakes go out once `outer` is unlocked.
			let _hold = hold.then(crate::hold);
			let _outer = outer.lock().unwrap();
			*producer.write().ok().unwrap() = 1;
		}
		assert_eq!(
			reentered.load(std::sync::atomic::Ordering::SeqCst),
			!hold,
			"woken under the writer's outer lock (hold: {hold})"
		);
	}
}

/// A waiter whose registration is skipped by address would trust a dead target's.
#[test]
fn a_registration_never_carries_over_to_another_channel() {
	let (signal, waker) = Signal::new();
	let mut park = Park::default();
	let cx = Context::from_waker(&waker);
	for _ in 0..8 {
		// Each likely lands where the last was freed, with an equal level and generation.
		let producer = producer(0u64, |value| [*value, 0]);
		let level = Level::new(producer.consume(), 0);
		assert!(park.poll(&cx, || level.token(1)).is_pending());
		*producer.write().ok().unwrap() = 1;
		assert!(signal.take(), "the wake went to the last channel's list");
	}
}
