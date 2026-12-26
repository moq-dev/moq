//! The Rust baselines for the binding benchmark (see `bench/bindings/README.md`).
//!
//! Every wrapper runs the same loop, so dividing a wrapper's numbers by these isolates
//! what it adds: `rust-ffi` calls the exported API without crossing the FFI, and `rust-net`
//! runs the same rounds on moq-net, below moq-ffi's handles and runtime.

use crate::consumer::MoqTrackConsumer;
use crate::media::{MoqFrame, MoqTimestamp};
use crate::origin::{MoqOriginConfig, MoqOriginProducer};
use crate::producer::{MoqBroadcastProducer, MoqTrackInfo, MoqTrackProducer};
use moq_net::frame::Frame;

use std::future::Future;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WARMUP: u64 = 3;

/// Far longer than any honest round, so only a wedged read trips it.
const ROUND_TIMEOUT: Duration = Duration::from_secs(30);

/// Each case's origin cache budget: far above one round's groups, so eviction only
/// reclaims groups every subscriber has read, and memory stays flat over a long run.
const CACHE_BYTES: u64 = 64 << 20;

/// One throughput case: `publishers` tracks, each read by `subscribers` consumers.
struct Case {
	size: usize,
	publishers: usize,
	subscribers: usize,
}

impl Case {
	/// Frame sizes at one publisher and subscriber, then fan-out at 1 KiB.
	fn all() -> Vec<Case> {
		let sizes = [100, 1024, 64 * 1024, 1024 * 1024].map(|size| Case {
			size,
			publishers: 1,
			subscribers: 1,
		});
		let fanout = [(1, 4), (4, 1), (4, 4)].map(|(publishers, subscribers)| Case {
			size: 1024,
			publishers,
			subscribers,
		});
		sizes.into_iter().chain(fanout).collect()
	}

	/// Frames per group, holding a group under moq-net's 32 MB group cache.
	fn frames(&self) -> usize {
		((8 << 20) / self.size).clamp(1, 64)
	}

	fn delivered(&self) -> u64 {
		(self.publishers * self.subscribers * self.frames() * self.size) as u64
	}

	/// A non-uniform payload, so a zero-filled or truncated copy fails the check.
	fn payload(&self) -> Vec<u8> {
		(0..self.size).map(|i| (i % 251) as u8).collect()
	}

	fn name(&self) -> String {
		format!("size={}/pub={}/sub={}", self.size, self.publishers, self.subscribers)
	}
}

fn budget() -> Duration {
	let seconds = std::env::var("MOQ_BENCH_SECONDS").map_or(1.0, |s| s.parse().expect("MOQ_BENCH_SECONDS"));
	Duration::from_secs_f64(seconds)
}

/// Process CPU time, user plus system, across every thread.
fn cpu() -> Duration {
	let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
	// SAFETY: getrusage fills the struct it is handed and returns non-zero only for a bad `who`.
	let usage = unsafe {
		assert_eq!(libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()), 0);
		usage.assume_init()
	};
	let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
	time(usage.ru_utime) + time(usage.ru_stime)
}

#[derive(Default)]
struct Report(Vec<serde_json::Value>);

impl Report {
	fn push(&mut self, name: String, unit: &str, value: f64) {
		self.0
			.push(serde_json::json!({ "name": name, "unit": unit, "value": value }));
	}

	/// Run `round` for the time budget after a warmup, recording throughput and CPU per MB.
	async fn throughput<F, Fut>(&mut self, case: &Case, mut round: F)
	where
		F: FnMut(u64) -> Fut,
		Fut: Future<Output = ()>,
	{
		// The test runs many budgets back to back, so a wedged read is caught per round, not by nextest.
		let mut run = |n| kio::clock::timeout(ROUND_TIMEOUT, round(n));
		for n in 0..WARMUP {
			run(n).await.expect("round wedged");
		}
		let (start, cpu_start, budget) = (Instant::now(), cpu(), budget());
		let mut n = WARMUP;
		while start.elapsed() < budget {
			run(n).await.expect("round wedged");
			n += 1;
		}
		let (wall, cpu) = (start.elapsed(), cpu() - cpu_start);
		let mb = ((n - WARMUP) * case.delivered()) as f64 / 1e6;
		self.push(format!("throughput/{}", case.name()), "MB/s", mb / wall.as_secs_f64());
		self.push(format!("cpu/{}", case.name()), "ms/MB", cpu.as_secs_f64() * 1e3 / mb);
	}

	/// Time `call` over the budget, recording nanoseconds per call.
	fn call(&mut self, name: &str, mut call: impl FnMut()) {
		let (start, budget) = (Instant::now(), budget());
		let mut calls = 0u64;
		while start.elapsed() < budget {
			for _ in 0..1000 {
				call();
			}
			calls += 1000;
		}
		self.push(
			format!("call/{name}"),
			"ns",
			start.elapsed().as_nanos() as f64 / calls as f64,
		);
	}

	/// Write the report to `$MOQ_BENCH_DIR/<runner>.json`, or print it without one.
	fn write(self, runner: &str) {
		let json = serde_json::to_string_pretty(&self.0).unwrap();
		match std::env::var_os("MOQ_BENCH_DIR") {
			Some(dir) => {
				std::fs::create_dir_all(&dir).unwrap();
				std::fs::write(std::path::Path::new(&dir).join(format!("{runner}.json")), json).unwrap();
			}
			None => println!("{runner}: {json}"),
		}
	}
}

fn check(case: &Case, round: u64, frame: usize, want: &[u8], payload: &[u8], timestamp_us: u64) {
	assert!(payload == want, "corrupt frame {frame} of round {round}");
	assert_eq!(timestamp_us, round * case.frames() as u64 + frame as u64);
}

async fn ffi_round(
	case: &Case,
	payload: &[u8],
	tracks: &[Arc<MoqTrackProducer>],
	consumers: &[Arc<MoqTrackConsumer>],
	n: u64,
) {
	let readers: Vec<_> = consumers
		.iter()
		.map(|consumer| {
			let (consumer, frames) = (consumer.clone(), case.frames());
			tokio::spawn(async move {
				let group = consumer.recv_group().await.unwrap().expect("track ended");
				let mut read = Vec::with_capacity(frames);
				for _ in 0..frames {
					let frame = group.read_frame().await.unwrap().expect("group ended");
					let timestamp = moq_net::Timestamp::try_from(frame.timestamp)
						.unwrap()
						.as_micros()
						.unwrap() as u64;
					read.push((frame.payload, timestamp));
				}
				read
			})
		})
		.collect();
	for track in tracks {
		let frame = |f: usize| MoqFrame {
			payload: payload.to_vec(),
			timestamp: MoqTimestamp {
				value: n * case.frames() as u64 + f as u64,
				scale: Some(1_000_000),
			},
		};
		let group = track.append_group(frame(0)).unwrap();
		for f in 1..case.frames() {
			group.write_frame(frame(f)).unwrap();
		}
		group.finish().unwrap();
	}
	for reader in readers {
		for (f, (read, timestamp_us)) in reader.await.unwrap().into_iter().enumerate() {
			check(case, n, f, payload, &read, timestamp_us);
		}
	}
}

/// Subscribers are not shared handles, so each reader task borrows one for the round and returns it.
async fn net_round(
	case: &Case,
	payload: &[u8],
	mut tracks: Vec<moq_net::track::Producer>,
	consumers: Vec<moq_net::track::Subscriber>,
	n: u64,
) -> Vec<moq_net::track::Subscriber> {
	let readers: Vec<_> = consumers
		.into_iter()
		.map(|mut consumer| {
			let frames = case.frames();
			tokio::spawn(async move {
				let mut group = consumer.recv_group().await.unwrap().expect("track ended");
				let mut read = Vec::with_capacity(frames);
				for _ in 0..frames {
					let frame = group.read_frame().await.unwrap().expect("group ended");
					read.push((frame.payload, frame.timestamp.as_micros().unwrap() as u64));
				}
				(consumer, read)
			})
		})
		.collect();
	for track in &mut tracks {
		// The group starts at its first frame's time, in the track's microseconds.
		let first = moq_net::Timestamp::from_micros(n * case.frames() as u64).unwrap();
		let mut group = track.append_group(Frame::new(first, payload.to_vec())).unwrap();
		for f in 1..case.frames() {
			let timestamp = moq_net::Timestamp::from_micros(n * case.frames() as u64 + f as u64).unwrap();
			// Copy, as a binding's write does, so the baseline does not get zero-copy for free.
			group.write_frame(Frame::new(timestamp, payload.to_vec())).unwrap();
		}
		group.finish().unwrap();
	}
	let mut consumers = Vec::with_capacity(readers.len());
	for reader in readers {
		let (consumer, read) = reader.await.unwrap();
		for (f, (read, timestamp_us)) in read.into_iter().enumerate() {
			check(case, n, f, payload, &read, timestamp_us);
		}
		consumers.push(consumer);
	}
	consumers
}

async fn rust_ffi() {
	let mut report = Report::default();
	for case in Case::all() {
		let origin = MoqOriginProducer::new(MoqOriginConfig {
			cache_capacity_bytes: Some(CACHE_BYTES),
			..Default::default()
		});
		let route = origin
			.route(
				"bench".into(),
				crate::origin::MoqRouteOptions {
					hidden: true,
					..Default::default()
				},
			)
			.unwrap();
		let broadcast = route.broadcast();
		let timed = MoqTrackInfo {
			priority: 0,
			max_age: Some(Duration::ZERO),
			refresh: Default::default(),
			timescale: Some(1_000_000),
			compression: None,
		};
		let tracks: Vec<_> = (0..case.publishers)
			.map(|p| broadcast.publish_track(p.to_string(), Some(timed.clone())).unwrap())
			.collect();
		let consumers: Vec<_> = tracks
			.iter()
			.flat_map(|track| (0..case.subscribers).map(|_| track.consume(None).unwrap()))
			.collect();
		let payload = case.payload();
		report
			.throughput(&case, |n| ffi_round(&case, &payload, &tracks, &consumers, n))
			.await;
	}

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let track = broadcast.publish_track("calls".into(), None).unwrap();
	let group = track
		.append_group(MoqFrame {
			payload: Vec::new(),
			timestamp: MoqTimestamp::unscaled(0),
		})
		.unwrap()
		.consume()
		.unwrap();
	report.call("start", || {
		black_box(black_box(&group).start());
	});
	let consumer = track.consume(None).unwrap();
	report.call("info", || {
		black_box(black_box(&consumer).info());
	});
	report.write("rust-ffi");
}

async fn rust_net() {
	let mut report = Report::default();
	for case in Case::all() {
		let mut config = moq_net::origin::Config::default();
		let cache = moq_net::cache::Config::default()
			.with_capacity(CACHE_BYTES)
			.with_expiry(config.pool.expiry());
		config.pool = moq_net::cache::Pool::new(cache);
		let (origin, driver) = moq_net::origin::Producer::new(config);
		let driver = tokio::spawn(moq_net::clock::run(driver));
		let route = origin.route("bench", moq_net::origin::RouteOptions::hidden()).unwrap();
		let broadcast = route.broadcast();
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MICRO);
		let tracks: Vec<_> = (0..case.publishers)
			.map(|p| broadcast.create_track(p.to_string(), Some(info.clone())).unwrap())
			.collect();
		let consumers = std::cell::RefCell::new(
			tracks
				.iter()
				.flat_map(|track| (0..case.subscribers).map(|_| track.subscribe(None)))
				.collect::<Vec<_>>(),
		);
		let payload = case.payload();
		// Producers are shared handles, so each round appends through its own clones.
		let (case, payload, tracks, consumers) = (&case, &payload, &tracks, &consumers);
		report
			.throughput(case, |n| async move {
				let returned = net_round(case, payload, tracks.clone(), consumers.take(), n).await;
				consumers.replace(returned);
			})
			.await;
		driver.abort();
	}
	report.write("rust-net");
}

#[tokio::test]
#[ignore = "benchmark: see bench/bindings/README.md"]
async fn benchmark_ffi() {
	crate::ffi::start_host_clock();
	rust_ffi().await;
	rust_net().await;
}

/// Wake only `active` children while independently growing the background population.
/// The acknowledged turn measures actual root dispatch, including its per-child wakes.
#[tokio::test]
#[ignore = "benchmark: nightly ignored tests"]
async fn benchmark_background() {
	crate::ffi::start_host_clock();
	let mut report = Report::default();
	for held in [1, 64, 1024, 8192] {
		for active in [1, 8, 64] {
			if active > held {
				continue;
			}
			let ack = kio::Queue::new();
			let mut pulses = Vec::new();
			let mut children = Vec::new();
			for _ in 0..held {
				let pulse = kio::Producer::new(0u64);
				let reader = pulse.consume();
				let ack = ack.clone();
				children.push(crate::ffi::Background::new(async move {
					let mut previous = 0;
					while let Ok(next) = kio::wait(|waiter| {
						reader.poll(waiter, |value| {
							if **value > previous {
								std::task::Poll::Ready(**value)
							} else {
								std::task::Poll::Pending
							}
						})
					})
					.await
					{
						previous = next;
						ack.try_push(()).unwrap();
					}
					Ok(())
				}));
				pulses.push(pulse);
			}
			let round = |n| {
				let (pulses, ack) = (&pulses, &ack);
				async move {
					for pulse in &pulses[..active] {
						*pulse
							.write()
							.unwrap_or_else(|_| unreachable!("benchmark owns the pulse")) = n;
					}
					for _ in 0..active {
						ack.pop().await.unwrap();
					}
				}
			};
			for n in 1..=WARMUP {
				round(n).await;
			}
			let (start, cpu_start, budget) = (Instant::now(), cpu(), budget());
			let mut rounds = 0;
			while start.elapsed() < budget {
				kio::clock::timeout(ROUND_TIMEOUT, round(WARMUP + rounds + 1))
					.await
					.expect("root wedged");
				rounds += 1;
			}
			let elapsed = start.elapsed();
			let cpu_used = cpu() - cpu_start;
			let name = format!("held={held}/active={active}");
			report.push(format!("turn/{name}"), "ns", elapsed.as_nanos() as f64 / rounds as f64);
			report.push(
				format!("cpu/{name}"),
				"ns",
				cpu_used.as_nanos() as f64 / (rounds * active as u64) as f64,
			);
			drop(pulses);
			for child in children {
				child.finished().await.unwrap();
			}
		}
	}
	report.write("rust-background");
}
