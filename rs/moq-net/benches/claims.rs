//! What a lite-07 peer's announce messages cost the node it talks to, swept over the state
//! its session already holds, which should not move them up to the announce cap.
//!
//! `claims`: one ANNOUNCE_END and ANNOUNCE_START, over the claims the session holds and the
//! bytes of each claim's path.
//! Each iteration ends the peer's oldest claim and starts a fresh one, served into an
//! origin with one announce cursor, as a relay always has. A peer may stack its claims at
//! one path with fresh identities (`shared`) or spread them (`distinct`); either way the
//! cost of a message should not grow with the claims held, up to `Limits::announces`.
//!
//! `request`: one ANNOUNCE_REQUEST removing the oldest prefix and adding a fresh one, over
//! the prefixes the peer holds, up to the most that fit the one message the set must.
//!
//! Run with `cargo bench -p moq-net --features fuzz --bench claims`.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use moq_net::fuzz::{ClaimBench, ClaimShape, RequestBench};

/// Claims the session holds.
const CLAIMS: [usize; 3] = [100, 1_000, 10_000];

/// Bytes of each claim's path: short, and the most a path may hold.
const BYTES: [usize; 2] = [16, 4_096];

/// Claims held while sweeping the path bytes.
const HELD: usize = 1_000;

fn bench(c: &mut Criterion) {
	let mut group = c.benchmark_group("claims");
	// One END and one START.
	group.throughput(Throughput::Elements(2));
	for (name, shape) in [("shared", ClaimShape::Shared), ("distinct", ClaimShape::Distinct)] {
		for claims in CLAIMS {
			group.bench_function(BenchmarkId::new(name, claims), |b| {
				let mut bench = ClaimBench::new(claims, shape, BYTES[0]);
				b.iter(|| bench.churn());
			});
		}
		for bytes in BYTES {
			group.bench_function(BenchmarkId::new(format!("{name}_bytes"), bytes), |b| {
				let mut bench = ClaimBench::new(HELD, shape, bytes);
				b.iter(|| bench.churn());
			});
		}
	}
	group.finish();
}

/// Prefixes the peer holds: up to about the most that fit one message.
const PREFIXES: [usize; 3] = [100, 1_000, 10_000];

fn request(c: &mut Criterion) {
	let mut group = c.benchmark_group("request");
	group.throughput(Throughput::Elements(1));
	for prefixes in PREFIXES {
		group.bench_function(BenchmarkId::new("edit", prefixes), |b| {
			let mut bench = RequestBench::new(prefixes);
			b.iter(|| bench.churn());
		});
	}
	group.finish();
}

criterion_group!(benches, bench, request);
criterion_main!(benches);
