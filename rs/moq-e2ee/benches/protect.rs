//! AES-128-GCM throughput for grouped frames and datagrams through the public API.
//!
//! Run with `cargo bench -p moq-e2ee --bench protect`.

use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use moq_e2ee::credential::{Config, Key};
use moq_e2ee::datagram::Datagram;
use moq_e2ee::group::Frame;
use moq_e2ee::{Credential, Profile};
use moq_net::Timestamp;

fn credential() -> Credential {
	let key = Key {
		kid: 0,
		secret: [0x11; 32],
	};
	Credential::new(Config::new(Profile::E2ee01, "bench", key)).unwrap()
}

/// Each producer is its own publisher instance.
fn broadcast(credential: &Credential) -> moq_e2ee::broadcast::Producer {
	let generation = credential.produce("bench.hang", None).unwrap();
	moq_e2ee::broadcast::Producer::new(moq_net::broadcast::Info::new().produce(), generation)
}

/// Write one datagram per iteration, `step` microseconds after the last.
fn datagrams(c: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>, name: &str, step: u64) {
	let credential = credential();
	let opus = bytes::Bytes::from(vec![0u8; 160]);
	c.bench_function(name, |b| {
		let info = moq_net::datagram::Info::default().with_timescale(moq_net::Timescale::MICRO);
		let mut producer = broadcast(&credential).create_datagrams("audio", info).unwrap().unwrap();
		let mut us = 0u64;
		b.iter(|| {
			us += step;
			producer
				.write(Datagram::new(
					Timestamp::from_micros(us).unwrap(),
					black_box(opus.clone()),
				))
				.unwrap()
		});
	});
}

fn bench_protect(c: &mut Criterion) {
	let credential = credential();
	let grouped = bytes::Bytes::from(vec![0u8; 1024]);

	let mut group = c.benchmark_group("protect");
	group.throughput(Throughput::Bytes(grouped.len() as u64));
	// One frame per group, so every iteration derives the group's key.
	group.bench_function("grouped_1k", |b| {
		// Advancing timestamps plus a zero max age leave only the newest group fresh.
		let info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(Duration::ZERO);
		let producer = broadcast(&credential).create_track("video", info).unwrap().unwrap();
		let mut ms = 0u64;
		b.iter(|| {
			ms += 1;
			let group = producer
				.append_group(Frame::new(
					Timestamp::from_millis(ms).unwrap(),
					black_box(grouped.clone()),
				))
				.unwrap();
			group.finish().unwrap();
		});
	});
	group.throughput(Throughput::Bytes(160));
	// 20 ms Opus packets: a run of timestamps covers many, so most reuse the run's key.
	datagrams(&mut group, "datagram_opus160", 20_000);
	// Each datagram lands in a run of its own, past any key shift up to 24, so every one
	// derives a key: the cost a shift amortizes.
	datagrams(&mut group, "datagram_opus160_rekey", 1 << 24);
	group.finish();
}

criterion_group!(benches, bench_protect);
criterion_main!(benches);
