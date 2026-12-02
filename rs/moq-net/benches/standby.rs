//! A reader arriving on a track and leaving it, on a front with standbys on.
//!
//! `churn` opens one track on a front already reading `tracks` tracks, each watching one of
//! `alternates` alternate routes, then lets it go. A standby sync that looks at every track on
//! a track's own event shows a slope over the tracks; the alternates set how many routes each
//! sync ranks.
//!
//! Run with `cargo bench -p moq-net --features fuzz --bench standby`.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use moq_net::fuzz::Standbys;
use std::time::Duration;

/// Tracks the front already reads.
const TRACKS: [usize; 3] = [10, 100, 1000];

/// Alternate routes of the front's identity.
const ALTERNATES: [usize; 3] = [1, 4, 16];

fn churn(c: &mut Criterion) {
	let mut group = c.benchmark_group("standby/churn");
	group.sample_size(20);
	group.warm_up_time(Duration::from_millis(500));
	group.measurement_time(Duration::from_secs(2));
	group.throughput(Throughput::Elements(1));
	for tracks in TRACKS {
		for alternates in ALTERNATES {
			let mut front = Standbys::new(tracks, alternates);
			group.bench_function(BenchmarkId::new(format!("{alternates}alternates"), tracks), |b| {
				b.iter(|| front.churn())
			});
		}
	}
	group.finish();
}

criterion_group!(benches, churn);
criterion_main!(benches);
