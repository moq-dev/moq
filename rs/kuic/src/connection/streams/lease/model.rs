//! ReceiveCredit. The peer delivers one byte at a time, in order, with FIN on the
//! last byte. Ingest may take any chunk through a seal or the rest of a frame.
//! Connection grants arrive immediately, stream grants race the next hand back.
//! Each transport edge runs kuic on a compact snapshot. The group reader, pace
//! gate and session budget are the environment on the other side of its API.

#[path = "budget.rs"]
mod budget;

use super::*;
use crate::connection::waits::Counter;
use crate::{Dir, Side, frame};
use klaw::{Disabled, Fair, Fairness, Machine, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Scenario {
	frame: u8,
	len: u8,
	segment: u8,
	window: u8,
	stream: u8,
	ahead: u8,
	/// The live tail: a paced frame that fits within it is admitted, so what was granted drains
	/// into it, and one that does not parks the stream.
	tail: u8,
	late: bool,
	leave: bool,
	reopen: bool,
	shrink: u8,
}

const BASE: Scenario = Scenario {
	frame: 2,
	len: 4,
	segment: 2,
	window: 4,
	stream: 2,
	ahead: 2,
	tail: 4,
	late: true,
	leave: true,
	reopen: false,
	shrink: 0,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
enum Interest {
	Late,
	#[default]
	Reading,
	Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
enum Task {
	#[default]
	New,
	Read,
	Waiting,
	/// Too far ahead to admit the next frame, and not reading meanwhile.
	Parked {
		awake: bool,
	},
	Out,
	Write,
	Done,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Group {
	task: Task,
	interest: Interest,
	read: u8,
	written: u8,
	slot: Option<u8>,
	arrived: u8,
	filled: u8,
	taken: u8,
	held: u8,
	limit: u8,
	window: u8,
	/// The pace gate closed: every hand back grants nothing until it opens.
	paused: bool,
	ranked: bool,
	want: bool,
	ready: bool,
	evicted: bool,
	due: bool,
}

impl Group {
	fn wake(&mut self) {
		match &mut self.task {
			Task::Waiting => self.task = Task::Read,
			Task::Parked { awake } => *awake = true,
			_ => {}
		}
	}

	fn outstanding(self) -> u8 {
		if self.evicted || self.task == Task::Done {
			self.held
		} else {
			self.held + self.arrived - self.filled
		}
	}

	fn shape(&mut self, c: Scenario, allowance: u8, written: u8, unsealed: u8) -> Option<u64> {
		let room = budget::room(c.ahead, written, self.read, self.interest != Interest::Gone)
			.map(|room| room.saturating_sub(c.frame));
		let target = budget::window(c.stream, self.window, allowance, room, unsealed)?;
		self.window = target;
		Some(target.into())
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Credit<const N: usize> {
	scenario: Scenario,
	groups: [Group; N],
	limit: u8,
	debt: Option<u8>,
	waiting: bool,
	// A pass can find either an outstanding lease or another unlooked reader first.
	choose: bool,
}

#[derive(Clone, Copy, Debug)]
enum Action {
	Send,
	Grant,
	Accept,
	Poll,
	Back(u8),
	Write,
	Take,
	Arrive,
	Pass,
	Leave,
	Again,
}

#[derive(Clone, Copy, Debug)]
enum Event {
	Stream(usize, Action),
	Shrink,
	First(bool),
}

fn id(i: usize) -> StreamId {
	StreamId::new(Side::Client, Dir::Uni, i as u64)
}

impl<const N: usize> Credit<N> {
	fn done(&self) -> bool {
		self.groups.iter().all(|g| g.task == Task::Done)
	}

	/// The state to match by: a stream whose last byte arrived has no use for its credit.
	fn without_spent_credit(&self) -> Self {
		let mut state = *self;
		for g in &mut state.groups {
			if g.arrived == self.scenario.len {
				g.limit = 0;
			}
		}
		state
	}

	fn open(&self) -> (StreamsState, Retransmits, [Option<Counter>; N]) {
		let c = self.scenario;
		let window = if self.debt.is_some() {
			c.window - c.shrink
		} else {
			c.window
		};
		let mut s = StreamsState::new(
			Side::Server,
			(N as u32).into(),
			0u32.into(),
			0,
			u32::from(window + self.debt.unwrap_or_default()).into(),
			u32::from(c.stream).into(),
		);
		s.set_receive_window(u32::from(window).into());
		s.local_max_data = self.limit.into();
		s.window_max_data = s.local_max_data;
		s.next_remote[Dir::Uni as usize] = N as u64;
		s.stuck_waiting = self.waiting;
		let mut pending = Retransmits::default();
		let mut readers = [const { None }; N];
		for (i, g) in self.groups.iter().enumerate() {
			let id = id(i);
			s.data_recvd += u64::from(g.arrived);
			if g.task == Task::Done || g.taken == c.len {
				continue;
			}
			let mut recv = Recv::contiguous(g.arrived, g.filled, g.limit, g.arrived == c.len);
			recv.set_window(g.window.into());
			let lease = &mut recv.lease;
			lease.held = g.held.into();
			s.held += lease.held;
			if g.evicted {
				recv.reader = Reader::Evicted { has_gaps: false };
				s.evicted_held += lease.held;
				recv.assembler.clear();
			} else {
				let len = g.filled - g.taken;
				lease.out = g.task == Task::Out;
				if lease.out {
					lease.lent = len.into();
				} else if len > 0 {
					lease.len = len.into();
					lease
						.chunks
						.queue
						.push_back(Bytes::from_static(&[0; 8][..len as usize]));
				}
				lease.end = (g.filled == c.len).then_some(End::Fin);
				lease.want = g.want.then_some(1);
				lease.ready = g.ready;
				lease.ranked = g.ranked;
				if g.ranked {
					s.ranks.insert(lease.rank(id));
				}
			}
			if recv.holds_eviction_off() {
				s.unlooked.insert(id);
			}
			if g.due {
				pending.max_stream_data.insert(id);
			}
			s.recv.insert(id, Some(recv));
			// Restore the registration from a pending lease. Parked readers watch for a reset.
			if matches!(g.task, Task::Waiting | Task::Parked { awake: false }) {
				let reader = Counter::new();
				if g.task == Task::Waiting {
					s.waits.register(id, Wait::Read, &reader);
				} else {
					let mut stream = Stream {
						state: &mut s,
						pending: &mut pending,
						id,
					};
					assert!(stream.poll_received_reset(&reader).is_pending());
				}
				readers[i] = Some(reader);
			}
		}
		(s, pending, readers)
	}

	fn snapshot(&mut self, s: &StreamsState, pending: &Retransmits, readers: &[Option<Counter>; N]) {
		s.check_leases();
		self.limit = s.local_max_data.try_into().unwrap();
		self.debt = (s.receive_window < self.scenario.window.into()).then(|| s.shrink_debt().try_into().unwrap());
		self.waiting = s.stuck_waiting;
		let mut holders = [false; 2];
		for (i, g) in self.groups.iter_mut().enumerate() {
			let Some(recv) = s.recv.get(&id(i)).and_then(Option::as_deref) else {
				assert!(g.task == Task::Done || g.taken == self.scenario.len);
				g.held = 0;
				g.filled = g.arrived;
				g.due = false;
				continue;
			};
			if g.task == Task::Done {
				assert_eq!(recv.reader, Reader::Stopped);
				assert_eq!(recv.lease.held, 0);
				continue;
			}
			let lease = &recv.lease;
			g.arrived = recv.end.try_into().unwrap();
			g.filled = recv.assembler.bytes_read().try_into().unwrap();
			g.held = lease.held.try_into().unwrap();
			g.limit = recv.advertised().try_into().unwrap();
			g.want = lease.want.is_some();
			g.ready = lease.ready;
			g.ranked = lease.ranked;
			g.due = pending.max_stream_data.contains(&id(i));
			g.evicted = recv.reader.is_evicted();
			if readers[i].as_ref().is_some_and(|reader| reader.wakes() > 0) {
				g.wake();
			}
			if recv.reader == Reader::Reading {
				assert_eq!(recv.taken(), u64::from(g.taken));
				assert_eq!(recv.shaped_window(), u64::from(g.window));
				if recv.holds_eviction_off() {
					holders[lease.out as usize] = true;
				}
			}
		}
		// Resolve the hash iteration order before the next externally visible step.
		self.choose = s.holds.by == Some(Holder::Readers) && holders == [true, true];
	}

	fn transport(&mut self, i: usize, action: Action) {
		let c = self.scenario;
		let (mut s, mut pending, readers) = self.open();
		let slot = self.groups[i].slot.unwrap_or_else(|| {
			(0..N as u8)
				.find(|&n| self.groups.iter().all(|g| g.slot != Some(n)))
				.unwrap()
		});
		let allowance = budget::allowance(c.window, c.stream, slot);
		let g = &mut self.groups[i];
		let id = id(i);
		let mut stream = Stream {
			state: &mut s,
			pending: &mut pending,
			id,
		};
		match action {
			Action::Send => {
				s.received(
					frame::Stream {
						id,
						offset: g.arrived.into(),
						fin: g.arrived + 1 == c.len,
						data: Bytes::from_static(&[0]),
					},
					&mut pending,
				)
				.unwrap();
			}
			Action::Grant => {
				// Only this grant fits in this packet. Its value is computed at transmit.
				pending.max_stream_data.remove(&id);
				let mut packet = Retransmits::default();
				packet.max_stream_data.insert(id);
				s.write_control_frames(
					&mut Vec::new(),
					&mut packet,
					&mut Default::default(),
					&mut Default::default(),
					32,
				);
			}
			Action::Poll if g.evicted || g.taken == c.len => {
				if g.evicted {
					stream.stop(0u32.into()).unwrap();
				}
				*g = Group {
					task: Task::Done,
					arrived: g.arrived,
					filled: g.arrived,
					..Group::default()
				};
			}
			Action::Poll => {
				g.slot = Some(slot);
				let inside = g.written % c.frame;
				let committed = g.written - inside;
				let partial = if inside == 0 { c.frame } else { inside };
				let paced = budget::paced(c.ahead, committed, partial, g.read);
				// A paused stream returned what it took partway through a segment, so it looks at the
				// gate again wherever it stopped.
				let sealed = g.paused || g.taken.is_multiple_of(c.segment);
				if sealed && paced && g.interest != Interest::Gone {
					let fresh = !std::mem::replace(&mut g.paused, true);
					// Admitting must leave what the fastest reader has yet to take in the tail.
					if inside == 0 && budget::paced(c.tail, committed, partial, g.read) {
						if let Task::Parked { awake } = &mut g.task {
							*awake = false;
							return;
						}
						// A pause already handed its last lease back with a zero window.
						if fresh {
							g.window = 0;
							stream.set_window(0);
						}
						assert_eq!(g.window, 0);
						let evicted = stream.received_reset() == Err(Error::Evicted);
						g.task = Task::Parked { awake: evicted };
						self.snapshot(&s, &pending, &readers);
						return;
					}
				} else if sealed {
					if std::mem::take(&mut g.paused) {
						g.window = 0;
					}
					if inside == 0
						&& let Some(window) = g.shape(c, allowance, g.written, 0)
					{
						stream.set_window(window);
					}
					if let Some(window) = g.shape(c, allowance, g.written, c.segment) {
						stream.set_window(window);
					}
				}
				let reader = Counter::new();
				g.task = match stream.poll_lease(&reader, 1) {
					Poll::Pending => {
						assert!(s.waits.is_waiting(id, Wait::Read));
						Task::Waiting
					}
					Poll::Ready(Ok(lease)) => {
						assert_eq!(lease.remaining(), (g.arrived - g.taken) as usize);
						assert_eq!(lease.is_fin(), g.arrived == c.len);
						Task::Out
					}
					Poll::Ready(Err(e)) => {
						assert_eq!(e, Error::Evicted);
						Task::Read
					}
				};
			}
			Action::Back(n) => {
				let len = (g.filled - g.taken) as usize;
				let mut lease = Lease {
					id,
					tag: stream.state.tag,
					len,
					chunks: Chunks {
						queue: VecDeque::from([Bytes::from_static(&[0; 8][..len])]),
						spent: 0,
					},
					fin: g.filled == c.len,
					window: None,
				};
				lease.advance(n.into());
				g.taken += n;
				let unsealed = if g.taken.is_multiple_of(c.frame) {
					0
				} else {
					c.segment - g.taken % c.segment
				};
				if g.paused {
					g.window = 0;
					lease.set_window(0);
				} else if let Some(window) = g.shape(c, allowance, g.taken, unsealed) {
					lease.set_window(window);
				}
				if g.paused || g.taken.is_multiple_of(c.segment) {
					stream.release(lease);
				} else {
					stream.restore(lease);
				}
				g.task = Task::Write;
			}
			_ => unreachable!(),
		}
		self.snapshot(&s, &pending, &readers);
	}
}

impl<const N: usize> Credit<N> {
	/// The fairness class that promises `event` eventually runs, if one does.
	fn promises(&self, event: &Event) -> Option<usize> {
		match event {
			Event::Stream(_, Action::Leave | Action::Again) | Event::Shrink => None,
			Event::First(_) => Some(N),
			Event::Stream(i, _) => Some(*i),
		}
	}
}

impl<const N: usize> Machine for Credit<N> {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		match event {
			Event::First(out) => {
				next.choose = false;
				next.waiting = out;
			}
			Event::Shrink => {
				let (mut state, pending, readers) = next.open();
				state.set_receive_window(u32::from(next.scenario.window - next.scenario.shrink).into());
				next.snapshot(&state, &pending, &readers);
			}
			Event::Stream(i, action) => {
				let g = &mut next.groups[i];
				match action {
					Action::Accept => g.task = Task::Read,
					Action::Write => {
						g.written = g.taken;
						g.task = Task::Read;
					}
					Action::Arrive => g.interest = Interest::Reading,
					Action::Again => g.interest = Interest::Late,
					Action::Take | Action::Leave | Action::Pass => {
						if matches!(action, Action::Take) {
							g.read += next.scenario.frame;
						} else {
							g.interest = Interest::Gone;
						}
						// Both the wait for more and the park register with the gate.
						if g.paused {
							g.wake();
						}
					}
					_ => next.transport(i, action),
				}
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let c = self.scenario;
		let received: u8 = self.groups.iter().map(|g| g.arrived).sum();
		let held: u8 = self.groups.iter().map(|g| g.outstanding()).sum();
		let credited = self.limit - c.window + self.debt.map_or(0, |debt| c.shrink - debt);
		if received != held + credited {
			return Err("Books");
		}
		if held > c.window || received > self.limit {
			return Err("WithinWindow");
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Event>) {
		if self.choose {
			out.extend([Event::First(false), Event::First(true)]);
			return;
		}
		let c = self.scenario;
		let room = self.groups.iter().map(|g| g.arrived).sum::<u8>() < self.limit;
		for (i, g) in self.groups.iter().enumerate() {
			let mut offer = |a| out.push(Event::Stream(i, a));
			if g.task == Task::Done {
				continue;
			}
			if room && g.arrived < g.limit.min(c.len) {
				offer(Action::Send);
			}
			if g.due {
				offer(Action::Grant);
			}
			match g.task {
				Task::New if g.arrived > 0 => offer(Action::Accept),
				Task::Read | Task::Parked { awake: true } => offer(Action::Poll),
				Task::Out => {
					let available = g.filled - g.taken;
					let rest = c.frame - g.taken % c.frame;
					let segment = c.segment - g.taken % c.segment;
					for n in 1..=available.min(segment) {
						offer(Action::Back(n));
					}
					if rest > segment && available >= rest {
						offer(Action::Back(rest));
					}
				}
				Task::Write => offer(Action::Write),
				_ => {}
			}
			match g.interest {
				Interest::Reading => {
					if g.read + c.frame <= g.written {
						offer(Action::Take);
					}
					if c.leave {
						offer(Action::Leave);
					}
				}
				Interest::Late => {
					offer(Action::Arrive);
					offer(Action::Pass);
				}
				Interest::Gone if c.reopen => offer(Action::Again),
				Interest::Gone => {}
			}
		}
		// Even with a voluntary leave, reopening or shrink available, the system
		// itself must have an enabled successor. No second copy of its guards.
		assert!(
			self.done() || out.iter().any(|e| self.promises(e).is_some()),
			"Ends: {self:?}"
		);
		if c.shrink != 0 && self.debt.is_none() {
			out.push(Event::Shrink);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		self.done().then_some(()).ok_or("Ends")
	}

	fn transition(&self, _: &Event, next: &Self) -> Result<(), &'static str> {
		for (i, g) in next.groups.iter().enumerate() {
			let prior = &self.groups[i];
			if prior.window == 0 && g.window == 0 && g.limit > prior.limit {
				return Err("a paused stream was granted credit");
			}
			if g.evicted
				&& !prior.evicted
				&& next.groups[i + 1..]
					.iter()
					.any(|other| !other.evicted && other.outstanding() > 0)
			{
				return Err("evicted ahead of a lower-ranked holder");
			}
		}
		Ok(())
	}
}

impl<const N: usize> Fair for Credit<N> {
	type Class = usize;
	fn fairness(&self, event: &Event, _: &Self, out: &mut Vec<Fairness<usize>>) {
		out.extend(self.promises(event).map(Fairness::Weak));
	}
}

fn initial<const N: usize>(c: Scenario) -> Credit<N> {
	Credit {
		scenario: c,
		limit: c.window,
		debt: None,
		waiting: false,
		choose: false,
		groups: [Group {
			limit: c.stream,
			window: c.stream,
			interest: if c.late { Interest::Late } else { Interest::Reading },
			..Group::default()
		}; N],
	}
}

fn check<const N: usize>(c: Scenario) {
	check_reaching::<N>(c, &[]);
}

/// A named state the search must reach.
type Goal<const N: usize> = (&'static str, fn(&Credit<N>) -> bool);

/// Check one scenario, requiring the search to reach each goal.
fn check_reaching<const N: usize>(c: Scenario, goals: &[Goal<N>]) {
	// Starting late subsumes starting with the reader present: Arrive is enabled
	// before any byte arrives, independently on every stream.
	let mut check =
		klaw::checker(initial::<N>(c)).cover("every group out", |s| s.groups.iter().all(|g| g.task == Task::Out));
	for &(name, goal) in goals {
		check = check.cover(name, goal);
	}
	let stats = if c.reopen {
		// A reader can alternate pass-over and renewed interest forever.
		check.check()
	} else {
		check.live(&[Property::eventually("AllEnd", Credit::done)])
	}
	.unwrap()
	.stats;
	eprintln!("{stats:?}");
}

#[test]
fn guards() {
	check::<2>(Scenario {
		frame: 1,
		len: 2,
		segment: 1,
		window: 2,
		stream: 1,
		ahead: 1,
		..BASE
	});
}

#[test]
fn mixed_guards() {
	let c = Scenario {
		window: 2,
		len: 2,
		late: false,
		leave: false,
		shrink: 1,
		..BASE
	};
	check_reaching::<2>(
		c,
		&[
			("waiting", |s| s.waiting),
			("evicted", |s| s.groups.iter().any(|g| g.evicted)),
			("taken mid-frame", |s| {
				s.groups.iter().any(|g| g.taken == 1 && g.held > 0)
			}),
			("shrink settled over the window", |s| s.debt == Some(0) && s.limit > 2),
		],
	);
}

#[test]
#[ignore = "full graph in just rs quic-sim"]
fn owed() {
	// What was granted drains into the tail until nothing is left in kuic.
	check_reaching::<2>(
		BASE,
		&[("drained into the tail", |s| {
			s.groups
				.iter()
				.any(|g| g.paused && g.window == 0 && g.arrived > 0 && g.outstanding() == 0)
		})],
	);
}

/// No paced frame fits the tail, so every pause parks before its next frame, holding what
/// arrived until its reader moves or a stuck window evicts it.
#[test]
#[ignore = "full graph in just rs quic-sim"]
fn parked() {
	let c = Scenario { tail: 2, ..BASE };
	check_reaching::<2>(
		c,
		&[("parked holding bytes", |s| {
			s.groups
				.iter()
				.any(|g| matches!(g.task, Task::Parked { .. }) && g.outstanding() > 0)
		})],
	);
}

#[test]
#[ignore = "full graph in just rs quic-sim"]
fn reopen() {
	let c = Scenario { reopen: true, ..BASE };
	check::<2>(c);
	// So can a gate that closes again over credit granted while nobody was owed the group.
	let c = Scenario { tail: 2, ..c };
	// Then parked streams can fill the window between them, and one gives way.
	check_reaching::<2>(
		c,
		&[("a parked stream evicted", |s| {
			s.groups
				.iter()
				.any(|g| matches!(g.task, Task::Parked { .. }) && g.evicted)
		})],
	);
}

#[test]
#[ignore = "full graph in just rs quic-sim"]
fn mixed() {
	check::<3>(Scenario {
		frame: 3,
		len: 3,
		segment: 3,
		stream: 3,
		ahead: 3,
		late: false,
		leave: false,
		shrink: 3,
		..BASE
	});
}

#[test]
#[ignore = "full graph in just rs quic-sim"]
fn segments() {
	let c = Scenario {
		frame: 4,
		len: 8,
		leave: false,
		..BASE
	};
	check::<2>(c);
	assert!(
		klaw::checker(initial::<2>(Scenario { reopen: true, ..c }))
			.find(|s| s
				.groups
				.iter()
				.any(|g| g.paused && g.task == Task::Waiting && g.written % c.frame != 0))
			.unwrap()
			.is_some()
	);
}

#[test]
#[ignore = "full graph in just rs quic-sim"]
fn wide() {
	check::<2>(Scenario {
		len: 6,
		segment: 1,
		window: 8,
		stream: 3,
		ahead: 4,
		late: false,
		leave: false,
		..BASE
	});
}

#[test]
#[ignore = "full graph in just rs quic-sim"]
fn three() {
	// Only here do enough streams finish arriving to repay the quotient: the smaller graphs
	// spend longer on the audit than they save.
	let stats = klaw::checker(initial::<3>(Scenario {
		late: false,
		leave: false,
		..BASE
	}))
	.quotient(Credit::without_spent_credit)
	// Merging a stream one byte short of its end fails within 20,000 states, and not in 5,000.
	.audit_limit(20_000)
	.cover("every group out", |s| s.groups.iter().all(|g| g.task == Task::Out))
	.live(&[Property::eventually("AllEnd", Credit::done)])
	.unwrap()
	.stats;
	eprintln!("{stats:?}");
}
