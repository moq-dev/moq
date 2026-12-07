//! Delivery-path benchmarks for the group and track models.
//!
//! Small frames expose control and frame-slot allocation costs. The write sweep
//! includes the initial deque capacity and its first growth boundary, as well as
//! groups with thousands of tiny frames.
//!
//! `track_recv_groups` covers the layer above: how much it costs to hand out one
//! cached group, swept over cache depth so a per-delivery scan shows up as a slope.
//! It also covers the steady-state path after a subscriber has reached the edge.
//!
//! `track_stamp_groups` covers appending a group opened by its first frame, which checks it
//! against its neighbors' starts, swept over cache depth so a scan shows as a slope.
//!
//! `group_contended` reads one live multi-frame group from readers spread over worker
//! threads, swept over threads, readers, and frames appended per round, so contention
//! on the group's shared state shows up as a slope across cores. Its `subscribed` arm
//! hands each reader the group through its own track subscription, as a relay does, so
//! every read that parks at the edge also judges the group's expiry.
//!
//! `group_stream_read` reads one frame while it arrives from readers spread over worker
//! threads, swept over arrival chunks, threads, and readers, so contention on the bytes
//! the readers share shows up as a slope across cores.
//!
//! `group_shed` writes one live group far past what it holds, swept over the frames it
//! holds (a small pool's debt, or the 32 MiB live tail) and the frames it sheds, so
//! shedding the front stays a flat cost per frame.
//!
//! `group_paced` keeps a writer one frame past the 16 MiB window ahead of its fastest
//! reader, as a paced ingest runs, swept over readers: each frame read reports progress,
//! and the fastest reader's read wakes the parked writer.
//!
//! `group_flights` replays a live group half again past its 32 MiB tail to late readers
//! through flights, swept over readers and how far apart they join: within what a flight
//! admits behind its fastest reader (its tail less the 2 MiB its local writer runs ahead)
//! they share one, further apart each asks its own. Each reader hands over to the live copy
//! once it catches up, and its flight stops.
//!
//! `group_compressed_updates` republishes single-frame compressed groups, swept over
//! tracks and overlapping groups, to expose encoder allocation on the update path.
//!
//! Run with `cargo bench -p moq-net`.

#![expect(
	clippy::disallowed_methods,
	clippy::disallowed_types,
	reason = "`iter_custom` timings measure the host clock on purpose"
)]

use moq_net::frame::Frame;
use std::{
	hint::black_box,
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	},
	task::Poll,
	thread,
	time::{Duration, Instant},
};

use bytes::Bytes;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use futures::FutureExt;
use moq_net::{Timestamp, broadcast, frame, group, track};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> track::Info {
	track::Info::default()
		.with_max_age(None)
		.with_timescale(moq_net::Timescale::MILLI)
}

/// Where the group at `key` starts on a [`timed`] track: groups start strictly in key order.
fn at(key: u64) -> Timestamp {
	Timestamp::from_millis(key).unwrap()
}

/// A small, fixed payload shared across every frame. Cloning a `Bytes` is a
/// refcount bump (no allocation), so the benchmark isolates the per-frame control
/// overhead rather than payload allocation.
const PAYLOAD: usize = 64;

/// Frame counts to sweep. The top end is a long group of tiny frames, the most the
/// group cap used to allow. Counts 32 and 33 straddle a full write batch and its next
/// flush.
const COUNTS: [usize; 7] = [4, 5, 32, 33, 512, 2_048, 8_192];

/// Cached group counts to sweep for the track-level delivery benchmarks. A track
/// publishing one group per frame inside the default 30s cache expiry sits in the hundreds,
/// so the top end is deliberately past anything realistic: a per-delivery scan over
/// the cache shows up as a slope here, while a seek stays flat.
const DEPTHS: [usize; 3] = [64, 512, 4_096];

/// Groups appended and received in one caught-up benchmark iteration.
const LIVE_BATCH: usize = 128;

/// Keeps the broadcast/track producers alive alongside the group so the group
/// isn't torn down mid-benchmark. Only `group` is written to.
struct Ctx<G = group::Producer> {
	_broadcast: broadcast::Producer,
	_track: track::Producer,
	group: G,
}

/// Build a fresh group via the public producer path, opened by an empty frame since a group
/// starts at its first.
fn fresh_group() -> Ctx {
	seeded_group(Bytes::new())
}

/// Build a fresh group via the public producer path, opened by `first`.
fn seeded_group(first: Bytes) -> Ctx {
	let broadcast = broadcast::Producer::new(broadcast::Info::default());
	let track = broadcast.create_track("bench", timed()).unwrap();
	let group = track.append_group(Frame::new(Timestamp::ZERO, first)).unwrap();
	Ctx {
		_broadcast: broadcast,
		_track: track,
		group,
	}
}

/// Write N small frames into a fresh group (producer-side per-frame cost).
///
/// `single` is one `write_frame` per frame: a group lock plus a track-level eviction
/// settle each. `batch32` fills a `moq_net::fuzz::FrameBatch` and hands the whole thing to
/// `write_frames`, paying both once per batch.
fn bench_write(c: &mut Criterion) {
	let payload = Bytes::from(vec![0u8; PAYLOAD]);
	let mut g = c.benchmark_group("group_write_frames");
	for &n in &COUNTS {
		g.throughput(Throughput::Elements(n as u64));
		g.bench_with_input(BenchmarkId::new("batch32", n), &n, |b, &n| {
			b.iter_batched(
				|| (fresh_group(), moq_net::fuzz::FrameBatch::<32>::new()),
				|(mut ctx, mut buf)| {
					for _ in 0..n {
						let frame = frame::Frame::new(Timestamp::ZERO, payload.clone());
						// A full buffer hands the frame back: flush, then take it.
						if let Err(frame) = buf.push(frame) {
							buf.write(&mut ctx.group).unwrap();
							buf.push(frame).unwrap();
						}
					}
					buf.write(&mut ctx.group).unwrap();
					(ctx, buf)
				},
				BatchSize::SmallInput,
			);
		});
		g.bench_with_input(BenchmarkId::new("single", n), &n, |b, &n| {
			b.iter_batched(
				fresh_group,
				|mut ctx| {
					for _ in 0..n {
						ctx.group
							.write_frame(Frame::new(Timestamp::ZERO, payload.clone()))
							.unwrap();
					}
					// Return so the drop happens outside the timed region.
					ctx
				},
				BatchSize::SmallInput,
			);
		});
	}
	g.finish();
}

/// A pre-filled, finished group plus a consumer positioned at its first frame.
fn filled_group(n: usize, payload: &Bytes) -> (Ctx<group::Finished>, group::Consumer) {
	let Ctx {
		_broadcast,
		_track,
		mut group,
	} = seeded_group(payload.clone());
	for _ in 1..n {
		group.write_frame(Frame::new(Timestamp::ZERO, payload.clone())).unwrap();
	}
	let group = group.finish().unwrap();
	let consumer = group.consume();
	(
		Ctx {
			_broadcast,
			_track,
			group,
		},
		consumer,
	)
}

/// Drain a whole group through a reused `moq_net::fuzz::FrameBatch<N>`.
fn drain_batched<const N: usize>(consumer: &mut group::Consumer, buf: &mut moq_net::fuzz::FrameBatch<N>) {
	loop {
		let batch = buf.read(consumer).now_or_never().unwrap().unwrap();
		if batch.is_empty() {
			break;
		}
		for frame in batch.iter() {
			black_box(frame);
		}
	}
}

/// Drain N small frames from a pre-filled group (consumer-side per-frame cost).
///
/// `single` is one frame at a time via [`group::Consumer::read_frame`]: a lock and a
/// waker each. `batch{N}` is [`group::Consumer::read_frames`] cloning the ready tail
/// into a reused `N`-frame buffer, amortizing both across the batch.
///
/// Throughput keeps climbing to 32 and stalls after (128 falls out of L1), but the
/// default capacity is 8: the tail of that curve only pays off for a reader draining a
/// backlog, while every buffer pays its stack whether or not the batch fills.
fn bench_read(c: &mut Criterion) {
	let payload = Bytes::from(vec![0u8; PAYLOAD]);
	let mut g = c.benchmark_group("group_read_frames");
	for &n in &COUNTS {
		g.throughput(Throughput::Elements(n as u64));
		g.bench_with_input(BenchmarkId::new("single", n), &n, |b, &n| {
			b.iter_batched(
				|| filled_group(n, &payload),
				|(ctx, mut consumer)| {
					for _ in 0..n {
						// All frames are already present and finished, so a single poll
						// resolves immediately (no runtime needed).
						let frame = consumer.read_frame().now_or_never().unwrap().unwrap();
						black_box(frame);
					}
					(ctx, consumer)
				},
				BatchSize::SmallInput,
			);
		});

		// The buffer is allocated in setup and refilled for the whole group, like a
		// real reader that keeps one per task.
		macro_rules! batched {
			($cap:expr) => {
				g.bench_with_input(BenchmarkId::new(concat!("batch", $cap), n), &n, |b, &n| {
					b.iter_batched(
						|| {
							let (ctx, consumer) = filled_group(n, &payload);
							(ctx, consumer, moq_net::fuzz::FrameBatch::<$cap>::new())
						},
						|(ctx, mut consumer, mut buf)| {
							drain_batched(&mut consumer, &mut buf);
							(ctx, consumer, buf)
						},
						BatchSize::SmallInput,
					);
				});
			};
		}

		batched!(4);
		batched!(8);
		batched!(32);
		batched!(128);
	}
	g.finish();
}

/// Keeps the broadcast alive alongside the track being drained.
struct TrackCtx {
	_broadcast: broadcast::Producer,
	track: track::Producer,
}

/// Build a track holding N cached groups, each with a single small frame.
fn filled_track(n: usize, payload: &Bytes) -> TrackCtx {
	let broadcast = broadcast::Producer::new(broadcast::Info::default());
	let track = broadcast.create_track("bench", timed()).unwrap();
	for key in 0..n as u64 {
		let group = track.append_group(Frame::new(at(key), payload.clone())).unwrap();
		group.finish().unwrap();
	}
	TrackCtx {
		_broadcast: broadcast,
		track,
	}
}

/// Request the full cache window instead of the default live edge.
fn replay() -> track::Subscription {
	track::Subscription::default().with_ranges([track::Range::from(track::Start::Time(0))])
}

/// Drain N cached groups from a track, in arrival order and in key order.
///
/// The two differ in how they find the next group: `recv_group` walks an arrival
/// index, while `next_group` seeks by key. Both should be flat in the cache
/// depth; a per-delivery scan over the cache makes the key-ordered arm
/// quadratic in N.
fn bench_track_recv(c: &mut Criterion) {
	let payload = Bytes::from(vec![0u8; PAYLOAD]);
	let mut g = c.benchmark_group("track_recv_groups");
	for &n in &DEPTHS {
		g.throughput(Throughput::Elements(n as u64));
		g.bench_with_input(BenchmarkId::new("arrival", n), &n, |b, &n| {
			b.iter_batched(
				|| {
					let ctx = filled_track(n, &payload);
					let subscriber = ctx.track.subscribe(replay());
					(ctx, subscriber)
				},
				|(ctx, mut subscriber)| {
					for _ in 0..n {
						let group = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
						black_box(group);
					}
					(ctx, subscriber)
				},
				BatchSize::SmallInput,
			);
		});
		g.bench_with_input(BenchmarkId::new("key", n), &n, |b, &n| {
			b.iter_batched(
				|| {
					let ctx = filled_track(n, &payload);
					let subscriber = ctx.track.subscribe(replay()).ordered();
					(ctx, subscriber)
				},
				|(ctx, mut subscriber)| {
					for _ in 0..n {
						let group = subscriber.next_group().now_or_never().unwrap().unwrap().unwrap();
						black_box(group);
					}
					(ctx, subscriber)
				},
				BatchSize::SmallInput,
			);
		});
		g.throughput(Throughput::Elements(LIVE_BATCH as u64));
		g.bench_with_input(BenchmarkId::new("caught_up", n), &n, |b, &n| {
			b.iter_batched(
				|| {
					let ctx = filled_track(n, &payload);
					let mut subscriber = ctx.track.subscribe(None);
					let edge = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
					assert_eq!(edge.start, n as u64 - 1);
					(ctx, subscriber)
				},
				|(ctx, mut subscriber)| {
					for key in (n..n + LIVE_BATCH).map(|key| key as u64) {
						let group = ctx.track.append_group(Frame::new(at(key), payload.clone())).unwrap();
						group.finish().unwrap();
						let group = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
						black_box(group);
					}
					(ctx, subscriber)
				},
				BatchSize::SmallInput,
			);
		});
	}
	g.finish();
}

/// The full lifecycle: build a group, write N frames, then drain them.
fn bench_roundtrip(c: &mut Criterion) {
	let payload = Bytes::from(vec![0u8; PAYLOAD]);
	let mut g = c.benchmark_group("group_roundtrip");
	for &n in &COUNTS {
		g.throughput(Throughput::Elements(n as u64));
		g.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, &n| {
			b.iter_batched(
				fresh_group,
				|mut ctx| {
					for _ in 0..n {
						ctx.group
							.write_frame(Frame::new(Timestamp::ZERO, payload.clone()))
							.unwrap();
					}
					let group = ctx.group.finish().unwrap();
					let mut consumer = group.consume();
					for _ in 0..n {
						let frame = consumer.read_frame().now_or_never().unwrap().unwrap();
						black_box(frame);
					}
					(ctx._broadcast, ctx._track, group, consumer)
				},
				BatchSize::SmallInput,
			);
		});
	}
	g.finish();
}

/// Sweep payload depth and subscribers for both plain and property-bearing frames.
fn bench_relay_frames(c: &mut Criterion) {
	#[cfg(feature = "fuzz")]
	{
		let mut g = c.benchmark_group("group_relay_objects");
		for frames in [4, 512, 8192] {
			for subscribers in [1, 8, 64] {
				for properties in [false, true] {
					let context = moq_net::fuzz::object_group(frames, properties);
					let mode = if properties { "properties" } else { "plain" };
					g.throughput(Throughput::Elements((frames * subscribers) as u64));
					g.bench_function(BenchmarkId::new(mode, format!("{frames}/{subscribers}")), |b| {
						b.iter_batched(
							|| (0..subscribers).map(|_| context.2.consume()).collect::<Vec<_>>(),
							|mut readers| {
								let mut buffer = moq_net::fuzz::ObjectBatch::<16>::new();
								let waiter = kio::Waiter::noop();
								for reader in &mut readers {
									loop {
										let Poll::Ready(count) = buffer.poll_read(&waiter, reader) else {
											panic!("finished group blocked")
										};
										if count.unwrap() == 0 {
											break;
										}
										buffer.inspect();
									}
								}
								readers
							},
							BatchSize::SmallInput,
						);
					});
				}
			}
		}
		g.finish();
	}
	#[cfg(not(feature = "fuzz"))]
	let _ = c;
}

/// Append groups, each opened by its first frame, on a track already holding N cached groups.
///
/// A group's first frame is checked against the nearest starts on either side, once per
/// group. Each fresh track takes at most N more groups, so the cache stays within 2N for the
/// whole measurement.
fn bench_stamp(c: &mut Criterion) {
	let payload = Bytes::from(vec![0u8; PAYLOAD]);
	let mut g = c.benchmark_group("track_stamp_groups");
	for &n in &DEPTHS {
		for waiting in [false, true] {
			let name = if waiting { "append_waiting" } else { "append" };
			g.bench_with_input(BenchmarkId::new(name, n), &n, |b, &n| {
				b.iter_custom(|iters| {
					let mut total = Duration::ZERO;
					let mut left = iters;
					while left > 0 {
						let ctx = filled_track(n, &payload);
						// A pending fetch keeps the landing index occupied beyond this batch,
						// separating the no-reader fast path from an unrelated parked read.
						let dynamic = waiting.then(|| ctx.track.requests());
						let mut fetching = dynamic
							.as_ref()
							.map(|_| ctx.track.consume().fetch_group((2 * n + 1) as u64, None));
						let waiter = kio::Waiter::noop();
						if let Some(fetching) = &mut fetching {
							assert!(kio::Task::poll(&mut **fetching, &waiter).is_pending());
						}
						let batch = left.min(n as u64);
						let start = Instant::now();
						for key in n as u64..n as u64 + batch {
							let group = ctx.track.append_group(Frame::new(at(key), payload.clone())).unwrap();
							group.finish().unwrap();
						}
						total += start.elapsed();
						left -= batch;
					}
					total
				});
			});
		}
	}
	g.finish();
}

/// Read every frame of fresh compressed groups with N plain readers each.
///
/// The group inflates once into a copy every plain reader shares, so the cost should
/// slope with the groups and stay nearly flat in the readers; a per-reader inflate
/// shows up as a slope over the readers.
fn bench_inflate(c: &mut Criterion) {
	const FRAMES: usize = 32;
	let payloads: Vec<Bytes> = (0..FRAMES)
		.map(|index| Bytes::from(format!("{{\"frame\":{index},\"status\":\"{}\"}}", "ok".repeat(100))))
		.collect();
	let mut g = c.benchmark_group("group_inflate");
	for groups in [1usize, 16] {
		for readers in [1usize, 8, 64] {
			g.throughput(Throughput::Elements((groups * readers * FRAMES) as u64));
			let id = BenchmarkId::new(format!("groups{groups}"), readers);
			g.bench_with_input(id, &readers, |b, &readers| {
				b.iter_batched(
					|| {
						let broadcast = broadcast::Producer::new(broadcast::Info::default());
						let track = broadcast
							.create_track("bench", timed().with_compression(moq_net::track::Compression::Deflate))
							.unwrap();
						let consumers: Vec<group::Consumer> = (0..groups as u64)
							.flat_map(|key| {
								let mut group = track.append_group(Frame::new(at(key), payloads[0].clone())).unwrap();
								for payload in &payloads[1..] {
									group.write_frame(Frame::new(at(key), payload.clone())).unwrap();
								}
								let group = group.finish().unwrap();
								(0..readers).map(move |_| group.consume()).collect::<Vec<_>>()
							})
							.collect();
						(broadcast, track, consumers)
					},
					|(broadcast, track, mut consumers)| {
						for consumer in &mut consumers {
							while let Some(frame) = consumer.read_frame().now_or_never().unwrap().unwrap() {
								black_box(frame);
							}
						}
						(broadcast, track, consumers)
					},
					BatchSize::SmallInput,
				);
			});
		}
	}
	g.finish();
}

/// Repeated single-frame compressed updates on independent tracks. Groups overlap
/// within each update so only the one spare per track can be reused.
fn bench_compressed_updates(c: &mut Criterion) {
	const UPDATES: usize = 32;
	let payload = Bytes::from(format!("{{\"status\":\"{}\"}}", "ready".repeat(100)));
	let mut g = c.benchmark_group("group_compressed_updates");
	for tracks in [1usize, 16] {
		for concurrent in [1usize, 4] {
			g.throughput(Throughput::Elements((UPDATES * tracks * concurrent) as u64));
			g.bench_function(BenchmarkId::new(format!("tracks{tracks}"), concurrent), |b| {
				b.iter_batched(
					|| {
						let broadcast = broadcast::Info::default().produce();
						let producers: Vec<_> = (0..tracks)
							.map(|i| {
								let track = broadcast
									.create_track(
										format!("bench{i}"),
										track::Info::default().with_compression(moq_net::track::Compression::Deflate),
									)
									.unwrap();
								let group = track
									.append_group(Frame::new(Timestamp::unscaled(0), payload.clone()))
									.unwrap();
								group.finish().unwrap();
								track
							})
							.collect();
						(broadcast, producers, Vec::with_capacity(concurrent))
					},
					|(broadcast, producers, mut groups)| {
						for update in 0..UPDATES {
							for track in &producers {
								for index in 0..concurrent {
									let key = (1 + update * concurrent + index) as u64;
									let group = track
										.append_group(Frame::new(Timestamp::unscaled(key), payload.clone()))
										.unwrap();
									groups.push(group);
								}
								for group in groups.drain(..) {
									group.finish().unwrap();
								}
							}
						}
						(broadcast, producers, groups)
					},
					BatchSize::SmallInput,
				);
			});
		}
	}
	g.finish();
}

/// Worker threads the contended readers are spread over.
const THREADS: [usize; 3] = [1, 4, 16];

/// Readers of the one contended group.
const READERS: [usize; 3] = [16, 256, 1_024];

/// Frames appended per contended round: one at the edge, or a burst that readers drain
/// several at a time.
const BURSTS: [usize; 2] = [1, 8];

/// Frames a contended group takes before the driver rolls to the next one.
const ROLL: usize = 4_096;

/// One pass of a worker over its readers.
type Work = Box<dyn FnMut() + Send>;

/// Worker threads that each run one pass when the driver releases a round.
struct Crew {
	control: Arc<Control>,
	threads: Vec<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Control {
	/// Rounds released so far, or [`STOP`].
	round: AtomicU64,
	/// Workers done with the current round.
	done: AtomicUsize,
}

const STOP: u64 = u64::MAX;

impl Crew {
	fn new(work: Vec<Work>) -> Self {
		let control = Arc::new(Control::default());
		let threads = work
			.into_iter()
			.map(|mut work| {
				let control = control.clone();
				thread::spawn(move || {
					let mut seen = 0;
					loop {
						seen = spin(|| {
							let round = control.round.load(Ordering::Acquire);
							(round != seen).then_some(round)
						});
						if seen == STOP {
							return;
						}
						work();
						control.done.fetch_add(1, Ordering::AcqRel);
					}
				})
			})
			.collect();
		Self { control, threads }
	}

	/// Run one pass on every worker and wait for all of them.
	fn run(&self) {
		self.control.done.store(0, Ordering::Relaxed);
		self.control.round.fetch_add(1, Ordering::Release);
		let threads = self.threads.len();
		spin(|| {
			// A panicked worker never reports done, so fail instead of spinning forever.
			assert!(!self.threads.iter().any(|t| t.is_finished()), "worker panicked");
			(self.control.done.load(Ordering::Acquire) == threads).then_some(())
		});
	}
}

impl Drop for Crew {
	fn drop(&mut self) {
		self.control.round.store(STOP, Ordering::Release);
		for thread in self.threads.drain(..) {
			let result = thread.join();
			// Already unwinding from `run`'s check: a second panic would abort.
			if !thread::panicking() {
				result.expect("worker panicked");
			}
		}
	}
}

/// Busy-wait for `f`, yielding once spinning has gone on long enough that the machine
/// may be oversubscribed.
fn spin<R>(mut f: impl FnMut() -> Option<R>) -> R {
	let mut spins = 0u32;
	loop {
		if let Some(r) = f() {
			return r;
		}
		if spins < 1_000 {
			spins += 1;
			std::hint::spin_loop();
		} else {
			thread::yield_now();
		}
	}
}

/// Read one live group from readers on several threads.
///
/// Each round the driver appends a burst of frames; every reader drains them with
/// [`group::Consumer::poll_read_frame`] and parks at the edge again. Every [`ROLL`]
/// frames the driver publishes the next group and finishes the current one, and each
/// reader moves on once it reads the end, so the group stays under its frame cap.
///
/// A `subscribed` reader receives each group from its own [`track::Subscriber`], so the
/// group carries the subscription's expiry and every park judges it.
fn bench_contended(c: &mut Criterion) {
	let payload = Bytes::from(vec![0u8; PAYLOAD]);
	let mut g = c.benchmark_group("group_contended");
	g.warm_up_time(Duration::from_secs(1));
	g.measurement_time(Duration::from_secs(3));
	for subscribed in [false, true] {
		for burst in BURSTS {
			for threads in THREADS {
				for readers in READERS {
					g.throughput(Throughput::Elements((readers * burst) as u64));
					let source = if subscribed { "subscribed/" } else { "" };
					let id = BenchmarkId::new(format!("{source}burst_{burst}/threads_{threads}"), readers);
					g.bench_function(id, |b| contended(b, &payload, subscribed, burst, threads, readers));
				}
			}
		}
	}
	g.finish();
}

/// One [`bench_contended`] case.
fn contended(
	b: &mut criterion::Bencher,
	payload: &Bytes,
	subscribed: bool,
	burst: usize,
	threads: usize,
	readers: usize,
) {
	let broadcast = broadcast::Producer::new(broadcast::Info::default());
	let track = broadcast
		.create_track("bench", track::Info::default().with_max_age(None))
		.unwrap();
	let mut key = 0;
	let mut group = track
		.append_group(Frame::new(Timestamp::unscaled(key), payload.clone()))
		.unwrap();
	// The group readers move to once theirs ends.
	let next = Arc::new(Mutex::new(group.consume()));
	let mut sets: Vec<Vec<(Option<track::Subscriber>, group::Consumer)>> = (0..threads).map(|_| Vec::new()).collect();
	let waiter = kio::Waiter::noop();
	for i in 0..readers {
		let mut reader = match subscribed {
			true => {
				let mut subscriber = track.subscribe(None);
				let group = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
				assert_eq!(group.start, 0, "the subscriber starts at the live group");
				(Some(subscriber), group)
			}
			false => (None, group.consume()),
		};
		// Past the frame that opened the group, so each round reads only its burst.
		assert!(matches!(reader.1.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
		sets[i % threads].push(reader);
	}
	let work = sets
		.into_iter()
		.map(|mut set| -> Work {
			let next = next.clone();
			let waiter = kio::Waiter::noop();
			Box::new(move || {
				for (subscriber, reader) in &mut set {
					let mut read = 0;
					loop {
						match reader.poll_read_frame(&waiter) {
							Poll::Ready(Ok(Some(frame))) => {
								black_box(frame);
								read += 1;
							}
							Poll::Ready(Ok(None)) => {
								*reader = match subscriber {
									Some(subscriber) => {
										let next = subscriber.recv_group().now_or_never();
										next.unwrap().unwrap().expect("the next group is live")
									}
									None => next.lock().unwrap().clone(),
								}
							}
							Poll::Ready(Err(err)) => panic!("read failed: {err}"),
							Poll::Pending => break,
						}
					}
					assert_eq!(read, burst, "every appended frame is ready");
				}
			})
		})
		.collect();
	let crew = Crew::new(work);

	let mut written = 1;
	b.iter_custom(|iters| {
		let start = Instant::now();
		for _ in 0..iters {
			// A rolled group opens with the round's first frame.
			let mut opened = 0;
			if written + burst > ROLL {
				key += 1;
				let rolled = track
					.append_group(Frame::new(Timestamp::unscaled(key), payload.clone()))
					.unwrap();
				*next.lock().unwrap() = rolled.consume();
				let done = std::mem::replace(&mut group, rolled);
				done.finish().unwrap();
				written = 0;
				opened = 1;
			}
			for _ in opened..burst {
				group
					.write_frame(Frame::new(moq_net::Timestamp::unscaled(group.start), payload.clone()))
					.unwrap();
			}
			written += burst;
			crew.run();
		}
		start.elapsed()
	});
}

/// Bytes each round of [`bench_streaming`] adds to the frame in flight.
const STREAM_CHUNK: usize = 1024;

/// Chunks a streamed frame arrives in.
const STREAM_ARRIVALS: [usize; 2] = [4, 16];

/// Readers of the one streamed frame.
const STREAM_READERS: [usize; 2] = [16, 256];

/// Read one frame while it arrives from readers on several threads, as a relay forwards
/// a large frame to its subscribers.
///
/// Each round the driver writes one chunk of the frame in flight, and every reader reads
/// it with [`frame::Consumer::poll_read_chunk`] and parks again. Readers at the same
/// published length share one owner of its bytes, so contention on that owner shows up
/// as a slope across cores. A finished frame is followed by the next in the same group,
/// rolling to a new group every [`ROLL`] frames.
fn bench_streaming(c: &mut Criterion) {
	let chunk = Bytes::from(vec![0u8; STREAM_CHUNK]);
	let mut g = c.benchmark_group("group_stream_read");
	g.warm_up_time(Duration::from_secs(1));
	g.measurement_time(Duration::from_secs(3));
	for arrivals in STREAM_ARRIVALS {
		for threads in THREADS {
			for readers in STREAM_READERS {
				g.throughput(Throughput::Elements(readers as u64));
				let id = BenchmarkId::new(format!("arrivals_{arrivals}/threads_{threads}"), readers);
				g.bench_function(id, |b| streaming(b, &chunk, arrivals, threads, readers));
			}
		}
	}
	g.finish();
}

/// One [`bench_streaming`] case.
fn streaming(b: &mut criterion::Bencher, chunk: &Bytes, arrivals: usize, threads: usize, readers: usize) {
	let broadcast = broadcast::Producer::new(broadcast::Info::default());
	let track = broadcast
		.create_track("bench", track::Info::default().with_max_age(None))
		.unwrap();
	let info = |key| frame::Info {
		size: (arrivals * chunk.len()) as u64,
		timestamp: moq_net::Timestamp::unscaled(key),
	};
	let mut key = 0;
	// The group opens with the frame in flight.
	let first = track.append_frame(info(key)).unwrap();
	// The group readers move to once theirs ends.
	let next = Arc::new(Mutex::new(first.group().consume()));
	let mut sets: Vec<Vec<(group::Consumer, Option<frame::Consumer>)>> = (0..threads).map(|_| Vec::new()).collect();
	for i in 0..readers {
		sets[i % threads].push((first.group().consume(), None));
	}
	let work = sets
		.into_iter()
		.map(|mut set| -> Work {
			let next = next.clone();
			let waiter = kio::Waiter::noop();
			Box::new(move || {
				for (group, frame) in &mut set {
					let mut read = 0;
					loop {
						let reading = match frame {
							Some(frame) => frame,
							None => match group.next_frame().now_or_never() {
								Some(Ok(Some(next))) => frame.insert(next),
								Some(Ok(None)) => {
									*group = next.lock().unwrap().clone();
									continue;
								}
								Some(Err(err)) => panic!("next frame failed: {err}"),
								None => break,
							},
						};
						match reading.poll_read_chunk(&waiter) {
							Poll::Ready(Ok(Some(chunk))) => {
								black_box(chunk);
								read += 1;
							}
							Poll::Ready(Ok(None)) => *frame = None,
							Poll::Ready(Err(err)) => panic!("read failed: {err}"),
							Poll::Pending => break,
						}
					}
					assert_eq!(read, 1, "every written chunk is ready");
				}
			})
		})
		.collect();
	let crew = Crew::new(work);

	let mut frames = 0;
	let mut writing = Some(first);
	b.iter_custom(|iters| {
		let start = Instant::now();
		for _ in 0..iters {
			let mut frame = writing.take().unwrap();
			frame.write(chunk.clone()).unwrap();
			writing = Some(match frame.remaining() {
				0 => {
					let group = frame.finish().unwrap();
					frames += 1;
					if frames == ROLL {
						key += 1;
						let rolled = track.append_frame(info(key)).unwrap();
						*next.lock().unwrap() = rolled.group().consume();
						group.finish().unwrap();
						frames = 0;
						rolled
					} else {
						group.create_frame(info(key)).unwrap()
					}
				}
				_ => frame,
			});
			crew.run();
		}
		start.elapsed()
	});
}

/// A frame for the shedding benchmark: large enough that a group outgrows a small pool
/// in a few hundred frames.
const SHED_PAYLOAD: usize = 16 * 1024;

/// A live group cached in a pool of `capacity` bytes, or an unbounded one, opened by an empty
/// frame.
fn pooled_group(capacity: Option<u64>) -> Ctx {
	let mut info = broadcast::Info::default();
	if let Some(capacity) = capacity {
		info.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(capacity));
	}
	let broadcast = broadcast::Producer::new(info);
	let track = broadcast.create_track("bench", timed()).unwrap();
	let group = track.append_group(Frame::new(Timestamp::ZERO, Bytes::new())).unwrap();
	Ctx {
		_broadcast: broadcast,
		_track: track,
		group,
	}
}

/// Write a live group far past what it holds, which sheds its front to make room: under
/// a small pool's debt, or past the 32 MiB live tail with no pool capacity.
///
/// The time per frame should stay flat across both axes: a shed costs the frames it
/// drops, never the frames the group still holds.
fn bench_shed(c: &mut Criterion) {
	let payload = Bytes::from(vec![0u8; SHED_PAYLOAD]);
	let mut g = c.benchmark_group("group_shed");
	for (held, pool) in [
		("pool-1MiB", Some(1 << 20)),
		("pool-16MiB", Some(16 << 20)),
		("tail-32MiB", None),
	] {
		// Twice what the tail holds, and sixteen times.
		for frames in [4_096, 32_768] {
			g.throughput(Throughput::Elements(frames as u64));
			g.bench_function(BenchmarkId::new(held, frames), |b| {
				b.iter_batched(
					|| pooled_group(pool),
					|mut ctx| {
						for _ in 0..frames {
							ctx.group
								.write_frame(Frame::new(Timestamp::ZERO, payload.clone()))
								.unwrap();
						}
						ctx
					},
					BatchSize::PerIteration,
				);
			});
		}
	}
	g.finish();
}

/// Counts wakes, so a bench can check that reads let a parked writer on.
#[derive(Default)]
struct Wakes(AtomicU64);

impl std::task::Wake for Wakes {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, Ordering::Relaxed);
	}
}

/// A writer held at the pacing window: each round it polls [`group::Producer::poll_ready`],
/// parking whenever it is past the window, every reader takes one frame, and the writer
/// writes the next. A reader reports a prefetched batch at once, so the fastest one's batch
/// read wakes the parked writer. Throughput counts frames read, so the per-read progress
/// report and the park and wake show up together, and the readers trailing the fastest one
/// as a slope across readers.
fn bench_paced(c: &mut Criterion) {
	// Payloads are shared clones, so a megabyte costs a refcount and the window is 16 frames.
	let payload = Bytes::from(vec![0u8; 1 << 20]);
	let mut g = c.benchmark_group("group_paced");
	for readers in [1, 8, 64] {
		g.throughput(Throughput::Elements(readers as u64));
		g.bench_function(BenchmarkId::from_parameter(readers), |b| {
			let mut ctx = fresh_group();
			let mut consumers: Vec<_> = (0..readers).map(|_| ctx.group.consume()).collect();
			// One frame past the window, so the writer is paced from the first round.
			for _ in 0..17 {
				ctx.group
					.write_frame(Frame::new(Timestamp::ZERO, payload.clone()))
					.unwrap();
			}
			let wakes = Arc::new(Wakes::default());
			let writer = kio::Waiter::new(wakes.clone().into());
			let reader = kio::Waiter::noop();
			let mut parked = 0u64;
			let next = moq_net::frame::Info {
				size: payload.len() as u64,
				timestamp: Timestamp::ZERO,
			};
			b.iter(|| {
				parked += ctx.group.poll_ready(&writer, &next).is_pending() as u64;
				for consumer in &mut consumers {
					let Poll::Ready(Ok(Some(frame))) = consumer.poll_read_frame(&reader) else {
						panic!("a frame is ready");
					};
					black_box(frame);
				}
				ctx.group
					.write_frame(Frame::new(Timestamp::ZERO, payload.clone()))
					.unwrap();
			});
			// A writer still paced parks again on the next round, so wakes trail parks.
			assert!(parked > 0, "the writer never parked");
			assert!(wakes.0.load(Ordering::Relaxed) > 0, "no read woke the writer");
		});
	}
	g.finish();
}

/// 48 MiB of 16 KiB frames: half again the live tail.
const FLIGHT_FRAMES: usize = 3_072;

/// A live group of [`FLIGHT_FRAMES`] on a track with a handler, its live reader at the edge.
struct Flights {
	_broadcast: broadcast::Producer,
	// Held so the handler keeps serving: the track's last producer leaving ends its fills.
	_track: track::Producer,
	pool: moq_net::cache::Pool,
	requests: track::Requests,
	live: group::Producer,
	_reader: group::Consumer,
}

fn shed_live_group(payloads: &[Bytes]) -> Flights {
	let info = broadcast::Info::default();
	let pool = info.pool.clone();
	let broadcast = broadcast::Producer::new(info);
	let track = broadcast.create_track("bench", track::Info::default()).unwrap();
	let requests = track.requests();
	let mut live = track
		.append_group(Frame::new(Timestamp::unscaled(0), payloads[0].clone()))
		.unwrap();
	let mut reader = live.consume();
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(_))) = reader.poll_read_frame(&waiter) {}
	for payload in &payloads[1..] {
		live.write_frame(Frame::new(moq_net::Timestamp::unscaled(live.start), payload.clone()))
			.unwrap();
		while let Poll::Ready(Ok(Some(_))) = reader.poll_read_frame(&waiter) {}
	}
	Flights {
		_broadcast: broadcast,
		_track: track,
		pool,
		requests,
		live,
		_reader: reader,
	}
}

/// A flight the handler writes, from the frame it was asked at.
struct Flight {
	group: group::Producer,
	demand: group::Demand,
	next: usize,
	ridden: bool,
}

/// Replay the live group from frame 0 to `readers` late readers, each joining once the one
/// before it has read `apart` frames, and return how many flights the handler served, the
/// frames it wrote, and the most the pool held.
fn replay_flights(ctx: &Flights, payloads: &[Bytes], readers: usize, apart: usize) -> (usize, usize, u64) {
	let waiter = kio::Waiter::noop();
	let mut riders: Vec<(group::Consumer, usize)> = Vec::new();
	let mut flights: Vec<Flight> = Vec::new();
	let (mut served, mut written) = (0, 0);
	let mut peak = 0;
	while riders.len() < readers || riders.iter().any(|(_, read)| *read < payloads.len()) {
		while riders.len() < readers && riders.last().is_none_or(|(_, read)| *read >= apart) {
			riders.push((ctx.live.consume(), 0));
		}
		// A megabyte a round each, so a reader joins within a megabyte of when it is due.
		for (rider, read) in &mut riders {
			for _ in 0..64 {
				let Poll::Ready(frame) = rider.poll_read_frame(&waiter) else {
					break;
				};
				let frame = frame.expect("a late reader replays every frame");
				black_box(frame.expect("the live group is open"));
				*read += 1;
			}
		}
		while let Poll::Ready(Ok(Some(fill))) = ctx.requests.poll_requested_fill(&waiter) {
			let start = fill.start();
			let group = fill.accept(start.group, None).unwrap().expect("a fresh group");
			let demand = group.demand();
			served += 1;
			flights.push(Flight {
				group,
				demand,
				next: start.frame as usize,
				ridden: false,
			});
		}
		// Riders that left their flight end it.
		flights.retain_mut(|flight| {
			let wanted = flight.demand.wanted();
			let keep = wanted || !flight.ridden;
			flight.ridden |= wanted;
			keep
		});
		for flight in &mut flights {
			while let Some(payload) = payloads.get(flight.next)
				&& flight.group.poll_ready(&waiter, &frame_info(payload)).is_ready()
			{
				flight
					.group
					.write_frame(Frame::new(
						moq_net::Timestamp::unscaled(flight.group.start),
						payload.clone(),
					))
					.unwrap();
				flight.next += 1;
				written += 1;
			}
		}
		peak = peak.max(ctx.pool.used());
	}
	(served, written, peak)
}

/// The header admission weighs: only its size.
fn frame_info(payload: &Bytes) -> frame::Info {
	frame::Info {
		size: payload.len() as u64,
		timestamp: moq_net::Timestamp::unscaled(0),
	}
}

/// See `group_flights` in the module docs. Throughput counts frames the late readers read,
/// so the flight machinery (boarding, admission, and the handover checks a rider makes) shows
/// up as a slope across readers and how far apart they join.
fn bench_flights(c: &mut Criterion) {
	let payloads: Vec<Bytes> = (0..FLIGHT_FRAMES as u32)
		.map(|index| Bytes::from(index.to_le_bytes().repeat(4096)))
		.collect();
	let mut g = c.benchmark_group("group_flights");
	g.sample_size(10);
	for readers in [1, 4, 16] {
		// Joining together, 8 MiB apart, and 24 MiB apart: past the 16 MiB a copy paced at
		// `pace::AHEAD` admits, within the ~30 MiB a local writer's copy does.
		for apart_mib in [0, 8, 24] {
			let apart = apart_mib * 64;
			g.throughput(Throughput::Elements((readers * FLIGHT_FRAMES) as u64));
			g.bench_function(BenchmarkId::new(format!("apart_{apart_mib}MiB"), readers), |b| {
				b.iter_batched(
					|| shed_live_group(&payloads),
					|ctx| {
						let (served, written, peak) = replay_flights(&ctx, &payloads, readers, apart);
						// Joiners within reach share a flight; flights share the group's
						// content, so the pool holds about one live tail and one flight.
						assert!(served >= 1 && written < readers * FLIGHT_FRAMES);
						assert!(peak < 64 << 20, "{} MiB held", peak >> 20);
						ctx
					},
					BatchSize::PerIteration,
				);
			});
		}
	}
	g.finish();
}

/// `group_last_timed_id`: each moq-transport join on a timed track reports the live group's
/// last moq-timestamp Object ID as its Largest Object. Swept over the frames the group holds,
/// with every fourth frame tied to its predecessor, and the joins asked of it, so a join that
/// rederives every frame's ID shows as a slope over `frames`.
fn bench_last_timed_id(c: &mut Criterion) {
	let mut g = c.benchmark_group("group_last_timed_id");
	for frames in [16u64, 256, 4096] {
		let broadcast = broadcast::Producer::new(broadcast::Info::default());
		let track = broadcast.create_track("video", timed()).unwrap();
		let stamp = |index: u64| Timestamp::from_millis(1_000 + index - index / 4).unwrap();
		let mut group = track
			.append_group(Frame::new(stamp(0), Bytes::from_static(b"f")))
			.unwrap();
		for index in 1..frames {
			group
				.write_frame(Frame::new(stamp(index), Bytes::from_static(b"f")))
				.unwrap();
		}
		let consumer = group.consume();
		for joins in [1u64, 100] {
			g.throughput(Throughput::Elements(joins));
			g.bench_with_input(
				BenchmarkId::new(format!("frames={frames}"), joins),
				&joins,
				|b, &joins| {
					b.iter(|| {
						for _ in 0..joins {
							black_box(moq_net::fuzz::last_timed_id(&consumer));
						}
					});
				},
			);
		}
		drop(group);
	}
	g.finish();
}

criterion_group!(
	benches,
	bench_last_timed_id,
	bench_write,
	bench_read,
	bench_roundtrip,
	bench_track_recv,
	bench_stamp,
	bench_relay_frames,
	bench_inflate,
	bench_compressed_updates,
	bench_contended,
	bench_streaming,
	bench_shed,
	bench_paced,
	bench_flights
);
criterion_main!(benches);
