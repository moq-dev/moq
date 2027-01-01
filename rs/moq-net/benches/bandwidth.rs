//! What dividing a connection's estimate costs as its reservations fan out.
//!
//! - update: one reservation's ceiling moves and the session reads the new target.
//!   Swept over the reservations sharing the allocator, so an update that rescans
//!   every reservation shows up as a slope.
//! - viewers: one viewer's ceiling moves and the session reads the new PROBE target.
//!   Swept over the viewers sharing the connection, for the same slope.
//! - grants/estimate, grants/demand, grants/ceiling: one change (every connection's
//!   estimate, one track's demand on each connection, one ceiling on each connection),
//!   then every observer drains its parked [`Consumer`], as each sender's task does.
//! - grants/peek: every reservation reads its slice once, as a sender does per frame.
//! - lowest/estimate, lowest/audience, lowest/peek: one track published over several
//!   connections through [`Allocator::lowest`]. One connection's estimate moves, or the middle
//!   track's reader on one connection leaves or returns, then every sender drains its parked
//!   [`Consumer`]; or every sender reads its slice once. Swept over connections and tracks,
//!   every track read on every connection, so a cost per connection or per track shows as a slope.
//! - shared/estimate, shared/audience: one listener's tracks read by several sessions sharing
//!   its [`Allocator::unlimited`]. The best session's estimate moves, or it pauses or resumes,
//!   then every sender drains its parked [`Consumer`]. Swept over sessions and tracks.
//!
//! Each shape is connections x reservations, priority tiers, idle reservations and
//! observers per reservation. Every grant, read and polled, is checked against a
//! reference allocation before timing, so a variant cannot win by doing less.
//!
//! `BANDWIDTH_COUNTS=<iterations>` prints allocations, bytes allocated, wakes delivered
//! and waker clones per operation instead of benchmarking, checking every grant after every
//! operation. A parked task that mints a fresh waiter clones its waker twice.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench bandwidth`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use moq_net::bandwidth::{Allocator, Consumer, Producer, Rate, Reservation, Viewers};
use moq_net::{broadcast, fuzz, track};
use swole::bench;

/// Reservations sharing the allocator.
const RESERVATIONS: [usize; 4] = [1, 10, 1_000, 10_000];

/// An allocator holding `count` reservations, one track each, plus what keeps them alive.
fn table(count: usize) -> (Allocator, broadcast::Producer, Vec<track::Producer>, Vec<Reservation>) {
	let allocator = Allocator::unlimited();
	let broadcast = broadcast::Info::new().produce();
	let mut tracks = Vec::with_capacity(count);
	let mut reservations = Vec::with_capacity(count);
	for i in 0..count {
		let track = broadcast
			.create_track(format!("t{i}"), moq_net::track::Info::default().with_max_age(None))
			.unwrap();
		reservations.push(allocator.reserve(&track.demand(), Rate::from_kbps(1_000)));
		tracks.push(track);
	}
	(allocator, broadcast, tracks, reservations)
}

/// A target following one rate among many, and the rate it toggles.
struct Touched<T> {
	target: fuzz::ProbeTarget,
	/// Every handle, held so the target keeps counting them all.
	held: T,
	touched: usize,
	raised: bool,
}

impl<T> Touched<T> {
	/// The rate the next toggle sets.
	fn toggle(&mut self) -> Rate {
		self.raised = !self.raised;
		Rate::from_kbps(if self.raised { 2_000 } else { 1_000 })
	}
}

type Table = (Allocator, broadcast::Producer, Vec<track::Producer>, Vec<Reservation>);

fn update_table(count: usize) -> Touched<Table> {
	let held = table(count);
	let mut target = fuzz::ProbeTarget::new(&held.0);
	target.poll().expect("the first poll reports the target");
	Touched {
		target,
		held,
		touched: count / 2,
		raised: false,
	}
}

/// One reservation's ceiling moves and the session reads the new target.
#[bench(args = RESERVATIONS, setup = update_table)]
fn update(table: &mut Touched<Table>) -> u64 {
	let rate = table.toggle();
	table.held.3[table.touched].update(rate);
	table.target.poll().expect("the target moved")
}

fn watched(count: usize) -> Touched<(Viewers, Vec<moq_net::bandwidth::Viewer>)> {
	let viewers = Viewers::default();
	let watched: Vec<_> = (0..count)
		.map(|_| viewers.watch(Rate::from_kbps(1_000)).expect("within the limit"))
		.collect();
	let mut target = fuzz::ProbeTarget::viewers(&viewers);
	target.poll().expect("the first poll reports the target");
	Touched {
		target,
		held: (viewers, watched),
		touched: count / 2,
		raised: false,
	}
}

/// One viewer's ceiling moves and the session reads the new PROBE target.
#[bench(args = RESERVATIONS, setup = watched)]
fn viewers(viewers: &mut Touched<(Viewers, Vec<moq_net::bandwidth::Viewer>)>) -> u64 {
	let rate = viewers.toggle();
	viewers.held.1[viewers.touched].update(rate).expect("within the limit");
	viewers.target.poll().expect("the target moved")
}

// ── counting ───────────────────────────────────────────────────────────────

struct Counter;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
static WAKES: AtomicUsize = AtomicUsize::new(0);
static WAITERS: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: Counter = Counter;

fn count(size: usize) {
	if COUNTING.load(Ordering::Relaxed) {
		ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
		ALLOCATED.fetch_add(size, Ordering::Relaxed);
	}
}

// Counting only. Every call forwards to the system allocator unchanged.
// SAFETY: every operation forwards the caller's layout and pointer to System unchanged.
unsafe impl GlobalAlloc for Counter {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		count(layout.size());
		// SAFETY: the system allocator receives the caller-provided layout unchanged.
		unsafe { System.alloc(layout) }
	}

	unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
		count(layout.size());
		// SAFETY: the system allocator receives the caller-provided layout unchanged.
		unsafe { System.alloc_zeroed(layout) }
	}

	unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
		count(new_size);
		// SAFETY: the pointer and layout came from this allocator unchanged.
		unsafe { System.realloc(ptr, layout, new_size) }
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		// SAFETY: the pointer and layout came from this allocator unchanged.
		unsafe { System.dealloc(ptr, layout) }
	}
}

// A waker that only counts: each clone is a parked task minting a fresh waiter, each
// wake a list delivering one entry, duplicates included.
static VTABLE: RawWakerVTable = RawWakerVTable::new(
	|_| {
		WAITERS.fetch_add(1, Ordering::Relaxed);
		RawWaker::new(std::ptr::null(), &VTABLE)
	},
	|_| {
		WAKES.fetch_add(1, Ordering::Relaxed);
	},
	|_| {
		WAKES.fetch_add(1, Ordering::Relaxed);
	},
	|_| {},
);

fn counting_waker() -> Waker {
	// SAFETY: the vtable ignores the data pointer, so a null one is valid for every call.
	unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

// ── shapes ─────────────────────────────────────────────────────────────────

/// One benchmark configuration.
#[derive(Copy, Clone)]
struct Shape {
	/// Connections, each its own estimate and allocator.
	connections: usize,
	/// Reservations per connection.
	reservations: usize,
	/// Distinct priorities, assigned round-robin.
	tiers: usize,
	/// Every other reservation's track has no subscriber.
	idle: bool,
	/// Parked consumers per reservation.
	observers: usize,
}

impl Shape {
	const fn new(reservations: usize, tiers: usize) -> Self {
		Self {
			connections: 1,
			reservations,
			tiers,
			idle: false,
			observers: 1,
		}
	}
}

impl fmt::Display for Shape {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(
			f,
			"{}c_{}r_{}t_{}i_{}o",
			self.connections,
			self.reservations,
			self.tiers,
			if self.idle { self.reservations / 2 } else { 0 },
			self.observers
		)
	}
}

/// Reservations alone, then distinct priorities, then each other axis on its own.
const SHAPES: [Shape; 11] = [
	Shape::new(1, 1),
	Shape::new(16, 1),
	Shape::new(64, 1),
	Shape::new(256, 1),
	Shape::new(16, 16),
	Shape::new(64, 64),
	Shape::new(256, 256),
	Shape::new(64, 4),
	Shape {
		idle: true,
		..Shape::new(64, 1)
	},
	Shape {
		observers: 4,
		..Shape::new(64, 1)
	},
	Shape {
		connections: 4,
		..Shape::new(64, 1)
	},
];

/// The two estimates an estimate change alternates between, per reservation, chosen
/// so the lower tiers starve and the rest split unevenly.
const ESTIMATES_KBPS: [u64; 2] = [700, 450];

fn priority(shape: &Shape, index: usize) -> i8 {
	// Wraps past 127, which keeps up to 256 tiers distinct.
	(index % shape.tiers) as u8 as i8
}

fn ceiling(index: usize) -> Rate {
	// Five sizes, so tiers hold ties as well as distinct ceilings.
	Rate::from_kbps(500 + 250 * (index % 5) as u64)
}

// ── fixture ────────────────────────────────────────────────────────────────

/// A parked sender task reading one reservation's slice.
struct Observer {
	consumer: Consumer,
	park: kio::Park,
	/// The last slice reported, or `None` before any.
	last: Option<Option<Rate>>,
}

impl Observer {
	/// Poll until parked, as a woken task does.
	fn drain(&mut self, waker: &Waker) {
		let cx = Context::from_waker(waker);
		loop {
			match self.park.poll(&cx, |waiter| self.consumer.poll_changed(waiter)) {
				Poll::Ready(Ok(rate)) => self.last = Some(rate),
				Poll::Ready(Err(err)) => panic!("estimate closed: {err}"),
				Poll::Pending => return,
			}
		}
	}
}

/// One reservation, its track, and the subscriber keeping it active.
struct Slot {
	track: track::Producer,
	subscriber: Option<track::Subscriber>,
	reservation: Reservation,
	priority: i8,
	max: Rate,
	observers: Vec<Observer>,
}

struct Connection {
	estimate: Producer,
	kbps: u64,
	_allocator: Allocator,
	_broadcast: broadcast::Producer,
	slots: Vec<Slot>,
}

impl Connection {
	fn new(shape: &Shape) -> Self {
		let estimate = Producer::new();
		let allocator = Allocator::new(estimate.consume());
		let broadcast = broadcast::Info::new().produce();
		let slots = (0..shape.reservations)
			.map(|index| {
				let priority = priority(shape, index);
				let info = track::Info::default().with_max_age(None).with_priority(priority);
				let track = broadcast.create_track(format!("t{index}"), info).unwrap();
				let subscriber = (!shape.idle || index % 2 == 0).then(|| track.subscribe(None));
				let max = ceiling(index);
				let reservation = allocator.reserve(&track.demand(), max);
				let observers = (0..shape.observers)
					.map(|_| Observer {
						consumer: reservation.consume(),
						park: kio::Park::default(),
						last: None,
					})
					.collect();
				Slot {
					track,
					subscriber,
					reservation,
					priority,
					max,
					observers,
				}
			})
			.collect();
		let kbps = ESTIMATES_KBPS[0] * shape.reservations as u64;
		estimate.set(Some(Rate::from_kbps(kbps))).unwrap();
		Self {
			estimate,
			kbps,
			_allocator: allocator,
			_broadcast: broadcast,
			slots,
		}
	}

	/// The slice `index` should read, by the allocator's contract: strict priority, max-min
	/// fair within a tier in ascending (ceiling, registration) order, idle tracks claiming
	/// nothing but their own reader still seeing what it would get back.
	fn expected(&self, index: usize) -> Rate {
		let mut budget = Rate::from_kbps(self.kbps).as_bps();
		let mut claims: Vec<(i8, Rate, usize)> = self
			.slots
			.iter()
			.enumerate()
			.filter(|(other, slot)| *other == index || slot.subscriber.is_some())
			.map(|(other, slot)| (slot.priority, slot.max, other))
			.collect();
		claims.sort_by_key(|(priority, max, other)| (std::cmp::Reverse(*priority), *max, *other));
		let mut start = 0;
		while start < claims.len() {
			let end = start + claims[start..].iter().take_while(|c| c.0 == claims[start].0).count();
			let mut remaining = (end - start) as u64;
			for (_, max, other) in &claims[start..end] {
				let grant = max.as_bps().min(budget / remaining);
				if *other == index {
					return Rate::from_bps(grant);
				}
				budget -= grant;
				remaining -= 1;
			}
			start = end;
		}
		unreachable!("the reservation always counts for itself")
	}

	fn check(&self) {
		for (index, slot) in self.slots.iter().enumerate() {
			let expected = Some(self.expected(index));
			assert_eq!(slot.reservation.rate(), expected, "reservation {index} rate");
			for observer in &slot.observers {
				assert_eq!(observer.last, Some(expected), "reservation {index} observed");
			}
		}
	}

	fn drain(&mut self, waker: &Waker) {
		for slot in &mut self.slots {
			for observer in &mut slot.observers {
				observer.drain(waker);
			}
		}
	}

	fn toggle_estimate(&mut self) {
		let per = self.kbps / self.slots.len() as u64;
		let next = if per == ESTIMATES_KBPS[0] {
			ESTIMATES_KBPS[1]
		} else {
			ESTIMATES_KBPS[0]
		};
		self.kbps = next * self.slots.len() as u64;
		self.estimate.set(Some(Rate::from_kbps(self.kbps))).unwrap();
	}

	/// The middle track gains or loses its subscriber.
	fn toggle_demand(&mut self) {
		let index = self.slots.len() / 2;
		let slot = &mut self.slots[index];
		slot.subscriber = match slot.subscriber.take() {
			Some(_) => None,
			None => Some(slot.track.subscribe(None)),
		};
	}

	/// The middle reservation doubles or restores its ceiling.
	fn toggle_ceiling(&mut self) {
		let index = self.slots.len() / 2;
		let slot = &mut self.slots[index];
		let base = ceiling(index);
		slot.max = if slot.max == base {
			Rate::from_bps(base.as_bps() * 2)
		} else {
			base
		};
		slot.reservation.update(slot.max);
	}

	fn peek(&self) {
		for slot in &self.slots {
			std::hint::black_box(slot.reservation.rate());
		}
	}
}

struct Fixture {
	connections: Vec<Connection>,
	waker: Waker,
}

impl Fixture {
	fn new(shape: &Shape) -> Self {
		let mut fixture = Self {
			connections: (0..shape.connections).map(|_| Connection::new(shape)).collect(),
			waker: counting_waker(),
		};
		fixture.drain();
		fixture
	}

	fn drain(&mut self) {
		for connection in &mut self.connections {
			connection.drain(&self.waker);
		}
	}

	fn check(&self) {
		for connection in &self.connections {
			connection.check();
		}
	}

	fn run(&mut self, op: Op) {
		match op {
			Op::Peek => {
				for connection in &self.connections {
					connection.peek();
				}
				return;
			}
			Op::Estimate => self.connections.iter_mut().for_each(Connection::toggle_estimate),
			Op::Demand => self.connections.iter_mut().for_each(Connection::toggle_demand),
			Op::Ceiling => self.connections.iter_mut().for_each(Connection::toggle_ceiling),
		}
		self.drain();
	}
}

#[derive(Copy, Clone)]
enum Op {
	Estimate,
	Demand,
	Ceiling,
	Peek,
}

const OPS: [(Op, &str); 4] = [
	(Op::Estimate, "estimate"),
	(Op::Demand, "demand"),
	(Op::Ceiling, "ceiling"),
	(Op::Peek, "peek"),
];

/// A checked fixture for `op`: every grant matches the reference before and after both
/// directions of its toggle, so either one doing less work shows here.
fn checked(shape: Shape, op: Op) -> Fixture {
	let mut fixture = Fixture::new(&shape);
	fixture.check();
	for _ in 0..2 {
		fixture.run(op);
		fixture.check();
	}
	fixture
}

/// One change, then every observer drains its parked consumer; or, for `peek`, every
/// reservation reads its slice.
mod grants {
	use swole::bench;

	use super::{Fixture, Op, SHAPES, Shape, checked};

	macro_rules! grant {
		($name:ident, $setup:ident, $op:expr) => {
			fn $setup(shape: Shape) -> Fixture {
				checked(shape, $op)
			}

			#[bench(args = SHAPES, setup = $setup)]
			fn $name(fixture: &mut Fixture) {
				fixture.run($op);
			}
		};
	}

	grant!(estimate, estimate_fixture, Op::Estimate);
	grant!(demand, demand_fixture, Op::Demand);
	grant!(ceiling, ceiling_fixture, Op::Ceiling);
	grant!(peek, peek_fixture, Op::Peek);
}

/// Deterministic counts per operation, checking every grant after each one.
fn counts(iterations: usize) {
	println!("op,shape,allocations,bytes,wakes,waker_clones");
	for (op, name) in OPS {
		for shape in SHAPES {
			let mut fixture = Fixture::new(&shape);
			fixture.check();
			let (mut allocations, mut bytes, mut wakes, mut waiters) = (0, 0, 0, 0);
			for _ in 0..iterations {
				for counter in [&ALLOCATIONS, &ALLOCATED, &WAKES, &WAITERS] {
					counter.store(0, Ordering::Relaxed);
				}
				COUNTING.store(true, Ordering::Relaxed);
				fixture.run(op);
				COUNTING.store(false, Ordering::Relaxed);
				allocations += ALLOCATIONS.load(Ordering::Relaxed);
				bytes += ALLOCATED.load(Ordering::Relaxed);
				wakes += WAKES.load(Ordering::Relaxed);
				waiters += WAITERS.load(Ordering::Relaxed);
				fixture.check();
			}
			let per = |total: usize| total as f64 / iterations as f64;
			println!(
				"{name},{shape},{:.1},{:.0},{:.1},{:.1}",
				per(allocations),
				per(bytes),
				per(wakes),
				per(waiters)
			);
		}
	}
}

// ── lowest ─────────────────────────────────────────────────────────────────

/// Connections each track is published over.
const LOWEST_CONNECTIONS: [usize; 4] = [1, 2, 4, 8];
/// Tracks published over every connection.
const LOWEST_TRACKS: [usize; 3] = [1, 16, 256];

/// The slice `index` gets of `budget` among `claims` (priority, ceiling, registration), by the
/// allocator's contract, counting `index` itself whether or not it is among them.
fn divide(mut budget: u64, claims: &[(i8, Rate, usize)], index: usize, own: (i8, Rate)) -> u64 {
	let mut claims: Vec<_> = claims.iter().copied().filter(|claim| claim.2 != index).collect();
	claims.push((own.0, own.1, index));
	claims.sort_by_key(|(priority, max, other)| (std::cmp::Reverse(*priority), *max, *other));
	let mut start = 0;
	while start < claims.len() {
		let end = start + claims[start..].iter().take_while(|c| c.0 == claims[start].0).count();
		let mut remaining = (end - start) as u64;
		for (_, max, other) in &claims[start..end] {
			let grant = max.as_bps().min(budget / remaining);
			if *other == index {
				return grant;
			}
			budget -= grant;
			remaining -= 1;
		}
		start = end;
	}
	unreachable!("the claim always counts for itself")
}

/// One connection a track is published over: its estimate, allocator, and readers per track.
struct Link {
	estimate: Producer,
	kbps: u64,
	allocator: Allocator,
	readers: Vec<Option<track::Subscriber>>,
}

/// Tracks published over several connections, each sender following the lowest of them.
struct Lowest {
	links: Vec<Link>,
	_broadcast: broadcast::Producer,
	tracks: Vec<track::Producer>,
	reservations: Vec<Reservation>,
	observers: Vec<Observer>,
	waker: Waker,
}

impl Lowest {
	fn new(connections: usize, tracks: usize) -> Self {
		let mut links: Vec<Link> = (0..connections)
			.map(|connection| {
				let estimate = Producer::new();
				// Distinct per connection, so the lowest is one connection's and not a tie.
				let kbps = (ESTIMATES_KBPS[0] + 10 * connection as u64) * tracks as u64;
				estimate.set(Some(Rate::from_kbps(kbps))).unwrap();
				let allocator = Allocator::new(estimate.consume());
				Link {
					estimate,
					kbps,
					allocator,
					readers: Vec::with_capacity(tracks),
				}
			})
			.collect();
		let lowest = Allocator::lowest(links.iter().map(|link| link.allocator.clone()));
		let broadcast = broadcast::Info::new().produce();
		let mut producers = Vec::with_capacity(tracks);
		let mut reservations = Vec::with_capacity(tracks);
		let mut observers = Vec::with_capacity(tracks);
		for index in 0..tracks {
			let info = track::Info::default().with_max_age(None);
			let track = broadcast.create_track(format!("t{index}"), info).unwrap();
			for link in &mut links {
				link.readers.push(Some(fuzz::watch(&track, &link.allocator)));
			}
			let reservation = lowest.reserve(&track.demand(), ceiling(index));
			observers.push(Observer {
				consumer: reservation.consume(),
				park: kio::Park::default(),
				last: None,
			});
			reservations.push(reservation);
			producers.push(track);
		}
		let mut fixture = Self {
			links,
			_broadcast: broadcast,
			tracks: producers,
			reservations,
			observers,
			waker: counting_waker(),
		};
		fixture.drain();
		fixture
	}

	/// What `index` should read: readers first, then connections serving another track, then all.
	fn expected(&self, index: usize) -> Rate {
		let own = (track::Info::default().priority, ceiling(index));
		let slices: Vec<(bool, bool, u64)> = (self.links.iter())
			.map(|link| {
				let claims: Vec<_> = (link.readers.iter().enumerate())
					.filter(|(_, reader)| reader.is_some())
					.map(|(other, _)| (own.0, ceiling(other), other))
					.collect();
				let budget = Rate::from_kbps(link.kbps).as_bps();
				(
					link.readers[index].is_some(),
					!claims.is_empty(),
					divide(budget, &claims, index, own),
				)
			})
			.collect();
		let read = slices.iter().any(|(read, _, _)| *read);
		let serving = slices.iter().any(|(_, serving, _)| *serving);
		let lowest = slices
			.iter()
			.filter(|(reads, serves, _)| *reads || (!read && (*serves || !serving)))
			.map(|(_, _, slice)| *slice)
			.min();
		Rate::from_bps(lowest.expect("at least one connection"))
	}

	fn check(&self) {
		for (index, reservation) in self.reservations.iter().enumerate() {
			let expected = Some(self.expected(index));
			assert_eq!(reservation.rate(), expected, "track {index} rate");
			assert_eq!(self.observers[index].last, Some(expected), "track {index} observed");
		}
	}

	fn drain(&mut self) {
		for observer in &mut self.observers {
			observer.drain(&self.waker);
		}
	}

	fn run(&mut self, op: LowestOp) {
		match op {
			LowestOp::Peek => {
				for reservation in &self.reservations {
					std::hint::black_box(reservation.rate());
				}
				return;
			}
			// The lowest connection moves, which every sender follows.
			LowestOp::Estimate => {
				let link = &mut self.links[0];
				let per = link.kbps / self.tracks.len() as u64;
				let next = if per == ESTIMATES_KBPS[0] {
					ESTIMATES_KBPS[1]
				} else {
					ESTIMATES_KBPS[0]
				};
				link.kbps = next * self.tracks.len() as u64;
				link.estimate.set(Some(Rate::from_kbps(link.kbps))).unwrap();
			}
			// The middle track's reader on the lowest connection leaves or returns.
			LowestOp::Audience => {
				let index = self.tracks.len() / 2;
				let link = &mut self.links[0];
				link.readers[index] = match link.readers[index].take() {
					Some(_) => None,
					None => Some(fuzz::watch(&self.tracks[index], &link.allocator)),
				};
			}
		}
		self.drain();
	}
}

#[derive(Copy, Clone)]
enum LowestOp {
	Estimate,
	Audience,
	Peek,
}

const LOWEST_OPS: [(LowestOp, &str); 3] = [
	(LowestOp::Estimate, "estimate"),
	(LowestOp::Audience, "audience"),
	(LowestOp::Peek, "peek"),
];

/// Connections and tracks of one [`Lowest`] fixture, named `<connections>c_<tracks>t`.
#[derive(Clone, Copy)]
struct Spread {
	connections: usize,
	tracks: usize,
}

impl fmt::Display for Spread {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}c_{}t", self.connections, self.tracks)
	}
}

fn spreads() -> Vec<Spread> {
	LOWEST_CONNECTIONS
		.into_iter()
		.flat_map(|connections| LOWEST_TRACKS.map(|tracks| Spread { connections, tracks }))
		.collect()
}

/// A checked fixture for `op`: every grant matches the reference before and after both
/// directions of its toggle, so either one doing less work shows here.
fn lowest_checked(spread: Spread, op: LowestOp) -> Lowest {
	let mut fixture = Lowest::new(spread.connections, spread.tracks);
	fixture.check();
	for _ in 0..2 {
		fixture.run(op);
		fixture.check();
	}
	fixture
}

/// One change on the lowest connection, then every sender drains its parked consumer; or,
/// for `peek`, every sender reads its slice.
mod lowest {
	use swole::bench;

	use super::{Lowest, LowestOp, Spread, lowest_checked, spreads};

	macro_rules! lowest {
		($name:ident, $setup:ident, $op:expr) => {
			fn $setup(spread: Spread) -> Lowest {
				lowest_checked(spread, $op)
			}

			#[bench(args = spreads(), setup = $setup)]
			fn $name(fixture: &mut Lowest) {
				fixture.run($op);
			}
		};
	}

	lowest!(estimate, estimate_fixture, LowestOp::Estimate);
	lowest!(audience, audience_fixture, LowestOp::Audience);
	lowest!(peek, peek_fixture, LowestOp::Peek);
}

/// Deterministic counts per [`Allocator::lowest`] operation, checking every grant after each.
fn lowest_counts(iterations: usize) {
	for (op, name) in LOWEST_OPS {
		for connections in LOWEST_CONNECTIONS {
			for tracks in LOWEST_TRACKS {
				let mut fixture = Lowest::new(connections, tracks);
				fixture.check();
				let (mut allocations, mut bytes, mut wakes, mut waiters) = (0, 0, 0, 0);
				for _ in 0..iterations {
					for counter in [&ALLOCATIONS, &ALLOCATED, &WAKES, &WAITERS] {
						counter.store(0, Ordering::Relaxed);
					}
					COUNTING.store(true, Ordering::Relaxed);
					fixture.run(op);
					COUNTING.store(false, Ordering::Relaxed);
					allocations += ALLOCATIONS.load(Ordering::Relaxed);
					bytes += ALLOCATED.load(Ordering::Relaxed);
					wakes += WAKES.load(Ordering::Relaxed);
					waiters += WAITERS.load(Ordering::Relaxed);
					fixture.check();
				}
				let per = |total: usize| total as f64 / iterations as f64;
				println!(
					"lowest/{name},{connections}c_{tracks}t,{:.1},{:.0},{:.1},{:.1}",
					per(allocations),
					per(bytes),
					per(wakes),
					per(waiters)
				);
			}
		}
	}
}

// ── shared ─────────────────────────────────────────────────────────────────

/// Sessions reading one listener's tracks.
const SHARED_SESSIONS: [usize; 4] = [1, 16, 256, 1_024];
/// Tracks the listener's encoders reserve.
const SHARED_TRACKS: [usize; 2] = [1, 16];

/// A listener's encoders following the best of the sessions sharing their allocator.
struct Shared {
	/// Each session, ascending by estimate, its estimate, and its reader of the last track.
	sessions: Vec<(fuzz::Sharer, u64, Option<track::Subscriber>)>,
	_broadcast: broadcast::Producer,
	tracks: Vec<track::Producer>,
	reservations: Vec<Reservation>,
	observers: Vec<Observer>,
	park: kio::Park,
	waker: Waker,
}

impl Shared {
	fn new(sessions: usize, tracks: usize) -> Self {
		let allocator = Allocator::unlimited();
		let broadcast = broadcast::Info::new().produce();
		let mut producers = Vec::with_capacity(tracks);
		let mut reservations = Vec::with_capacity(tracks);
		let mut observers = Vec::with_capacity(tracks);
		for index in 0..tracks {
			let info = track::Info::default().with_max_age(None);
			let track = broadcast.create_track(format!("t{index}"), info).unwrap();
			let reservation = allocator.reserve(&track.demand(), Rate::from_kbps(10_000_000));
			observers.push(Observer {
				consumer: reservation.consume(),
				park: kio::Park::default(),
				last: None,
			});
			reservations.push(reservation);
			producers.push(track);
		}
		let last = &producers[tracks - 1];
		let sessions = (0..sessions)
			.map(|index| {
				let sharer = fuzz::Sharer::new(&allocator);
				let reader = fuzz::watch(last, &sharer.allocator);
				(sharer, 1_000 + index as u64, Some(reader))
			})
			.collect();
		let mut fixture = Self {
			sessions,
			_broadcast: broadcast,
			tracks: producers,
			reservations,
			observers,
			park: kio::Park::default(),
			waker: counting_waker(),
		};
		for index in 0..fixture.sessions.len() {
			fixture.turn(index);
		}
		fixture.drain();
		fixture
	}

	fn turn(&mut self, index: usize) {
		let (sharer, kbps, _) = &mut self.sessions[index];
		let cx = Context::from_waker(&self.waker);
		let _ = self.park.poll(&cx, |waiter| {
			sharer.turn(Rate::from_kbps(*kbps), waiter);
			Poll::<()>::Pending
		});
	}

	fn drain(&mut self) {
		for observer in &mut self.observers {
			observer.drain(&self.waker);
		}
	}

	/// The last track alone is read, so it gets the best reading session's whole estimate.
	fn check(&self) {
		let reading = self.sessions.iter().filter(|(.., reader)| reader.is_some());
		let best = reading.map(|(_, kbps, _)| Rate::from_kbps(*kbps)).max();
		let last = self.reservations.len() - 1;
		assert_eq!(self.reservations[last].rate(), best);
		assert_eq!(self.observers[last].last, Some(best));
	}

	fn run(&mut self, op: SharedOp) {
		let best = self.sessions.len() - 1;
		let (sharer, kbps, reader) = &mut self.sessions[best];
		match op {
			SharedOp::Estimate => *kbps ^= 1 << 20,
			SharedOp::Audience => {
				*reader = match reader.take() {
					Some(_) => None,
					None => Some(fuzz::watch(&self.tracks[self.tracks.len() - 1], &sharer.allocator)),
				}
			}
		}
		self.turn(best);
		self.drain();
	}
}

#[derive(Copy, Clone)]
enum SharedOp {
	Estimate,
	Audience,
}

fn shared_spreads() -> Vec<Spread> {
	SHARED_SESSIONS
		.into_iter()
		.flat_map(|connections| SHARED_TRACKS.map(|tracks| Spread { connections, tracks }))
		.collect()
}

/// A checked fixture for `op`, both directions of its toggle.
fn shared_checked(spread: Spread, op: SharedOp) -> Shared {
	let mut fixture = Shared::new(spread.connections, spread.tracks);
	fixture.check();
	for _ in 0..2 {
		fixture.run(op);
		fixture.check();
	}
	fixture
}

/// One change to the best session, then every sender drains its parked consumer.
mod shared {
	use swole::bench;

	use super::{Shared, SharedOp, Spread, shared_checked, shared_spreads};

	macro_rules! shared {
		($name:ident, $setup:ident, $op:expr) => {
			fn $setup(spread: Spread) -> Shared {
				shared_checked(spread, $op)
			}

			#[bench(args = shared_spreads(), setup = $setup)]
			fn $name(fixture: &mut Shared) {
				fixture.run($op);
			}
		};
	}

	shared!(estimate, estimate_fixture, SharedOp::Estimate);
	shared!(audience, audience_fixture, SharedOp::Audience);
}

fn main() {
	if let Ok(iterations) = std::env::var("BANDWIDTH_COUNTS") {
		let iterations = iterations.parse().expect("BANDWIDTH_COUNTS is an iteration count");
		counts(iterations);
		lowest_counts(iterations);
		return;
	}
	swole::main();
}
