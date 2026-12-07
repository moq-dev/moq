//! Packet protection on real crypto: sealing and opening a 1-RTT packet, payload AEAD and header
//! protection together, with each TLS 1.3 suite of rind's rustls provider. The other benches run
//! on `fuzz::Plaintext`, which protects nothing, so this is the cost they leave out.

use std::hint::black_box;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kuic::fuzz::Protection;

#[allow(
	dead_code,
	reason = "a harness shared by several benches, each using only part of it"
)]
mod common;

use common::ThreadCpu;

/// Payload sizes: an ACK-only packet and a full one.
const SIZES: [usize; 2] = [64, 1200];

fn bench_seal(c: &mut Criterion<ThreadCpu>) {
	let mut group = c.benchmark_group("crypto_seal");
	for protection in Protection::all() {
		for size in SIZES {
			group.throughput(Throughput::Bytes(size as u64));
			let mut packet = protection.packet(size);
			let mut number = 0;
			group.bench_function(BenchmarkId::new(protection.name(), size), |b| {
				b.iter(|| {
					// Sealing in place over the last iteration's ciphertext costs the same.
					number += 1;
					protection.seal(number, &mut packet);
					black_box(&packet);
				})
			});
		}
	}
	group.finish();
}

fn bench_open(c: &mut Criterion<ThreadCpu>) {
	let mut group = c.benchmark_group("crypto_open");
	for protection in Protection::all() {
		for size in SIZES {
			group.throughput(Throughput::Bytes(size as u64));
			let mut sealed = protection.packet(size);
			protection.seal(1, &mut sealed);
			group.bench_function(BenchmarkId::new(protection.name(), size), |b| {
				b.iter_batched(
					|| sealed.clone(),
					|mut packet| black_box(protection.open(1, &mut packet).expect("the packet opens")),
					BatchSize::SmallInput,
				)
			});
		}
	}
	group.finish();
}

criterion_group! {
	name = group;
	config = common::config();
	targets = bench_seal, bench_open
}
criterion_main!(group);
