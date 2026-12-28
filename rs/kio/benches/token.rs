//! moq-dev/moq#13169's two halves, timed apart: keys a writer can decide, and polls that
//! return a token instead of taking a waiter. Every arm runs in one process, so the arms
//! compare without a base revision.
//!
//! - `opaque`: `Consumer::poll` with a closure and a `&Waiter`, as today.
//! - `watch`: the same through a [`kio::Watch`].
//! - `keyed`: a key the channel decides, still with a `&Waiter`.
//! - `borrowed`: that key in a token borrowing the channel.
//! - `erased`: that key in a token holding an `Arc<dyn Target>`.
//!
//! Readers are polled only when woken, so a wake that finds nothing costs what it costs.
//!
//! Run with `cargo bench -p kio --bench token`.

use std::{
	fmt,
	hint::black_box,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Context, Poll, Wake, Waker},
};

use kio::{
	Consumer, Park, Producer, Queue, Watch,
	token::{self, Level},
};
use swole::bench;

/// Whether a task was woken, as an executor's run queue would record.
struct Flag(AtomicBool);

impl Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

fn flag() -> (Arc<Flag>, Waker) {
	let flag = Arc::new(Flag(AtomicBool::new(false)));
	(flag.clone(), Waker::from(flag))
}

#[derive(Clone, Copy, PartialEq)]
enum Arm {
	Opaque,
	Watch,
	Keyed,
	Borrowed,
	Erased,
}

const ARMS: [Arm; 5] = [Arm::Opaque, Arm::Watch, Arm::Keyed, Arm::Borrowed, Arm::Erased];

/// How one reader waits for a level.
enum Wait {
	Opaque(Consumer<u64>, Park),
	Watch(Watch<u64>, Park),
	Keyed(Level<u64>, Park),
	Borrowed(Level<u64>, token::Park),
	Erased(Level<u64>, token::Park),
}

impl Wait {
	fn new(arm: Arm, consumer: Consumer<u64>) -> Self {
		match arm {
			Arm::Opaque => Self::Opaque(consumer, Park::default()),
			Arm::Watch => Self::Watch(Watch::new(consumer), Park::default()),
			Arm::Keyed => Self::Keyed(Level::new(consumer, 0), Park::default()),
			Arm::Borrowed => Self::Borrowed(Level::new(consumer, 0), token::Park::default()),
			Arm::Erased => Self::Erased(Level::new(consumer, 0), token::Park::default()),
		}
	}

	#[inline(always)]
	fn poll(&mut self, cx: &Context<'_>, target: u64) -> Poll<u64> {
		let reached = |value: &kio::Ref<'_, u64>| match **value >= target {
			true => Poll::Ready(**value),
			false => Poll::Pending,
		};
		match self {
			Self::Opaque(consumer, park) => park.poll(cx, |waiter| {
				consumer.poll(waiter, reached).map(|res| res.ok().expect("open"))
			}),
			Self::Watch(watch, park) => park.poll(cx, |waiter| {
				watch.poll(waiter, reached).map(|res| res.ok().expect("open"))
			}),
			Self::Keyed(level, park) => {
				park.poll(cx, |waiter| level.poll(waiter, target).map(|res| res.expect("open")))
			}
			Self::Borrowed(level, park) => park.poll(cx, || level.token(target)).map(|res| res.expect("open")),
			Self::Erased(level, park) => park
				.poll(cx, || level.token_erased(target))
				.map(|res| res.expect("open")),
		}
	}
}

struct Reader {
	wait: Wait,
	flag: Arc<Flag>,
	waker: Waker,
	target: u64,
}

struct Readers {
	producer: Producer<u64>,
	readers: Vec<Reader>,
	/// How far a reader moves its target once it is reached.
	stride: u64,
	next: u64,
}

impl Readers {
	/// `count` readers whose targets are spread over `stride` levels.
	fn new(arm: Arm, count: usize, stride: u64) -> Self {
		let producer = match arm {
			// Without a level, so it pays nothing for one.
			Arm::Opaque | Arm::Watch => Producer::new(0),
			_ => token::producer(0, |value| [*value, 0]),
		};
		let readers = (0..count)
			.map(|index| {
				let (flag, waker) = flag();
				let mut wait = Wait::new(arm, producer.consume());
				let target = 1 + index as u64 % stride;
				assert!(wait.poll(&Context::from_waker(&waker), target).is_pending());
				Reader {
					wait,
					flag,
					waker,
					target,
				}
			})
			.collect();
		Self {
			producer,
			readers,
			stride,
			next: 0,
		}
	}

	/// Write one level, then run whoever it woke until they wait again.
	fn cycle(&mut self) {
		self.next += 1;
		*self.producer.write().ok().expect("open") = self.next;
		for reader in &mut self.readers {
			if !reader.flag.0.swap(false, Ordering::Relaxed) {
				continue;
			}
			let cx = Context::from_waker(&reader.waker);
			while let Poll::Ready(value) = reader.wait.poll(&cx, reader.target) {
				black_box(value);
				reader.target += self.stride;
			}
		}
	}
}

#[derive(Clone, Copy)]
struct Case {
	arm: Arm,
	count: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		let arm = match self.arm {
			Arm::Opaque => "opaque",
			Arm::Watch => "watch",
			Arm::Keyed => "keyed",
			Arm::Borrowed => "borrowed",
			Arm::Erased => "erased",
		};
		write!(f, "{arm}/{}", self.count)
	}
}

fn cases(counts: &'static [usize]) -> Vec<Case> {
	counts
		.iter()
		.flat_map(|&count| ARMS.into_iter().map(move |arm| Case { arm, count }))
		.collect()
}

fn spread(case: Case) -> Readers {
	Readers::new(case.arm, case.count, case.count as u64)
}

fn level(case: Case) -> Readers {
	Readers::new(case.arm, case.count, 1)
}

/// Every reader waits for its own level, so a write is news to one of them.
#[bench(args = cases(&[8, 128]), setup = spread)]
fn token_selective(readers: &mut Readers) {
	readers.cycle();
}

/// Every reader waits for the next level, as a relay's subscribers do for the next group,
/// so a write is news to all of them and a key has nobody to spare.
#[bench(args = cases(&[1, 8, 128]), setup = level)]
fn token_broadcast(readers: &mut Readers) {
	readers.cycle();
}

/// Poll again with nothing changed, as when another arm of the task's select woke it.
#[bench(args = cases(&[1]), setup = level)]
fn token_repoll(readers: &mut Readers) {
	let reader = &mut readers.readers[0];
	let cx = Context::from_waker(&reader.waker);
	assert!(reader.wait.poll(&cx, reader.target).is_pending());
}

/// A select whose first arm waits and whose second is ready. Taking a waiter registers the
/// first arm for nothing. A token of it is dropped.
#[bench(args = cases(&[1]), setup = level)]
fn token_select_ready(readers: &mut Readers) {
	let reader = &mut readers.readers[0];
	let cx = Context::from_waker(&reader.waker);
	let target = reader.target;
	let ready = match &mut reader.wait {
		Wait::Opaque(consumer, park) => park.poll(&cx, |waiter| {
			let pending = consumer.poll(waiter, |value| match **value >= target {
				true => Poll::Ready(()),
				false => Poll::Pending,
			});
			assert!(pending.is_pending());
			Poll::Ready(())
		}),
		Wait::Watch(watch, park) => park.poll(&cx, |waiter| {
			let pending = watch.poll(waiter, |value| match **value >= target {
				true => Poll::Ready(()),
				false => Poll::Pending,
			});
			assert!(pending.is_pending());
			Poll::Ready(())
		}),
		Wait::Keyed(level, park) => park.poll(&cx, |waiter| {
			assert!(level.poll(waiter, target).is_pending());
			Poll::Ready(())
		}),
		Wait::Borrowed(level, park) => park.poll(&cx, || match level.token(target) {
			token::Poll::Pending(token) => ready_beside(token),
			token::Poll::Ready(_) => unreachable!("nothing was written"),
		}),
		Wait::Erased(level, park) => park.poll(&cx, || match level.token_erased(target) {
			token::Poll::Pending(token) => ready_beside(token),
			token::Poll::Ready(_) => unreachable!("nothing was written"),
		}),
	};
	assert!(ready.is_ready());
}

/// The second arm is ready, so the first's token goes unused.
fn ready_beside<W>(token: W) -> token::Poll<(), W> {
	black_box(&token);
	token::Poll::Ready(())
}

/// How a queue wakes the pops waiting on it.
#[derive(Clone, Copy)]
struct Herd {
	tickets: bool,
	pops: usize,
}

impl fmt::Display for Herd {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		let arm = if self.tickets { "one" } else { "all" };
		write!(f, "{arm}/{}", self.pops)
	}
}

enum Pop {
	All(Queue<u64>, Park),
	One(token::Pop<u64>),
}

impl Pop {
	fn poll(&mut self, cx: &Context<'_>) -> Poll<u64> {
		match self {
			Self::All(queue, park) => park.poll(cx, |waiter| queue.poll_pop(waiter)),
			Self::One(pop) => pop.poll(cx),
		}
		.map(|res| res.expect("open"))
	}
}

struct Popping {
	queue: Queue<u64>,
	pops: Vec<(Pop, Arc<Flag>, Waker)>,
}

fn popping(herd: Herd) -> Popping {
	let queue = Queue::new();
	let pops = (0..herd.pops)
		.map(|_| {
			let (flag, waker) = flag();
			let mut pop = match herd.tickets {
				true => Pop::One(token::Pop::new(queue.clone())),
				false => Pop::All(queue.clone(), Park::default()),
			};
			assert!(pop.poll(&Context::from_waker(&waker)).is_pending());
			(pop, flag, waker)
		})
		.collect();
	Popping { queue, pops }
}

fn herds() -> Vec<Herd> {
	[1, 8, 32]
		.into_iter()
		.flat_map(|pops| [false, true].map(|tickets| Herd { tickets, pops }))
		.collect()
}

/// Push one item, then run whoever it woke until they wait again. `all/1` is the
/// single consumer nearly every queue in the workspace has.
#[bench(args = herds(), setup = popping)]
fn token_queue_herd(popping: &mut Popping) {
	assert!(popping.queue.try_push(black_box(1)).is_ok());
	for (pop, flag, waker) in &mut popping.pops {
		if !flag.0.swap(false, Ordering::Relaxed) {
			continue;
		}
		let cx = Context::from_waker(waker);
		while let Poll::Ready(item) = pop.poll(&cx) {
			black_box(item);
		}
	}
}

fn main() {
	swole::main();
}
