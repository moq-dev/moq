//! What it costs to hand the encoder your own pixels: packed RGB, RGBA, and BGRA
//! converted to I420 on the CPU, per frame, at the sizes a rendered overlay or a
//! small app window publishes.
//!
//! Run with `cargo bench -p moq-video --bench convert`.
use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput};
use moq_video::{Color, I420, Size};

const SIZES: [(u32, u32); 3] = [(640, 360), (1280, 720), (1920, 1080)];

type Convert = fn(&[u8], u32, Size, Color) -> Result<I420, moq_video::Error>;

const LAYOUTS: [(&str, u32, Convert); 3] = [
	("rgb", 3, I420::from_rgb),
	("rgba", 4, I420::from_rgba),
	("bgra", 4, I420::from_bgra),
];

fn bench_convert(c: &mut Criterion) {
	let mut group = c.benchmark_group("to_i420");
	group.warm_up_time(Duration::from_millis(500));
	group.measurement_time(Duration::from_secs(2));
	group.throughput(Throughput::Elements(1));
	for (width, height) in SIZES {
		let size = Size::new(width, height);
		let color = Color::infer(size);
		for (name, bytes, convert) in LAYOUTS {
			let stride = width * bytes;
			let pixels: Vec<u8> = (0..stride as usize * height as usize).map(|i| (i * 31) as u8).collect();
			group.bench_function(BenchmarkId::new(name, size), |b| {
				b.iter(|| convert(black_box(&pixels), stride, size, color).unwrap());
			});
		}
	}
	group.finish();
}

fn main() {
	// Nextest lists all targets as potential test binaries.
	if std::env::args().any(|arg| arg == "--list") {
		return;
	}
	let mut criterion = Criterion::default().configure_from_args();
	bench_convert(&mut criterion);
	criterion.final_summary();
}
