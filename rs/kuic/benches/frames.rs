//! Frame codecs on their own, with no connection around them: ACK_RECEIVE_TIMESTAMPS and STREAM
//! frames, encoded into and decoded from a packet payload.

use std::hint::black_box;

use bytes::Bytes;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kuic::fuzz::{ack_receive_timestamps, decode_frames, stream_frames};

#[allow(
	dead_code,
	reason = "a harness shared by several benches, each using only part of it"
)]
mod common;

use common::ThreadCpu;

/// Bytes of timestamps an ACK may carry, about what a full packet leaves after its other frames.
const TIMESTAMP_SPACE: usize = 1024;

/// Packets acknowledged, each with a timestamp, up to what fits in [`TIMESTAMP_SPACE`].
fn bench_receive_timestamps(c: &mut Criterion<ThreadCpu>) {
	let mut group = c.benchmark_group("frames_receive_timestamps");
	for packets in [8, 64, 512] {
		group.throughput(Throughput::Elements(packets));
		let mut buf = Vec::new();
		group.bench_function(BenchmarkId::new("encode", packets), |b| {
			b.iter(|| {
				buf.clear();
				ack_receive_timestamps(&mut buf, packets, TIMESTAMP_SPACE);
				black_box(&buf);
			})
		});
		let mut encoded = Vec::new();
		ack_receive_timestamps(&mut encoded, packets, TIMESTAMP_SPACE);
		let encoded = Bytes::from(encoded);
		group.bench_function(BenchmarkId::new("decode", packets), |b| {
			b.iter(|| black_box(decode_frames(encoded.clone())))
		});
	}
	group.finish();
}

/// A 1200-byte payload of STREAM frames, from one full frame to many small ones.
fn bench_stream(c: &mut Criterion<ThreadCpu>) {
	const PAYLOAD: usize = 1200;
	let mut group = c.benchmark_group("frames_stream");
	for frames in [1, 8, 64] {
		// Each frame spends a type byte, a two-byte offset at most, and a two-byte length.
		let len = PAYLOAD / frames - 6;
		let mut encoded = Vec::new();
		stream_frames(&mut encoded, frames, len);
		assert!(encoded.len() <= PAYLOAD);
		group.throughput(Throughput::Bytes(encoded.len() as u64));
		let mut buf = Vec::with_capacity(PAYLOAD);
		group.bench_function(BenchmarkId::new("encode", frames), |b| {
			b.iter(|| {
				buf.clear();
				stream_frames(&mut buf, frames, len);
				black_box(&buf);
			})
		});
		let encoded = Bytes::from(encoded);
		group.bench_function(BenchmarkId::new("decode", frames), |b| {
			b.iter(|| black_box(decode_frames(encoded.clone())))
		});
	}
	group.finish();
}

criterion_group! {
	name = group;
	config = common::config();
	targets = bench_receive_timestamps, bench_stream
}
criterion_main!(group);
