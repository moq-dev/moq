//! Bounded warning bursts for damaged transport units.

use kio::clock::Instant;

use super::instant::Bridge;

/// MoQ's clock-aware adapter around the sans-IO warning log.
#[derive(Default)]
pub(super) struct Log {
	inner: kodecs_mpegts::damage::Log,
	bridge: Bridge,
}

impl Log {
	pub fn record(&mut self, pid: u16, error: &super::Error) {
		let Ok(pid) = kodecs_mpegts::Pid::new(pid) else {
			return;
		};
		self.inner.record(pid, error, self.bridge.to_std(kio::clock::now()));
	}

	pub fn flush(&mut self, now: Instant) {
		self.inner.flush(self.bridge.to_std(now));
	}
}

#[cfg(test)]
mod tests {
	use super::super::stats;
	use super::*;

	#[tokio::test(start_paused = true)]
	#[ignore = "benchmark; runs in nightly"]
	#[expect(
		clippy::disallowed_methods,
		clippy::disallowed_types,
		reason = "the benchmark measures host CPU time"
	)]
	async fn benchmark_damage_pid_fanout() {
		let error = super::super::Error::Malformed("broken PES".into());
		println!("pids,damaged_units,ns_per_unit");
		for pids in [1_u16, 64, 8192] {
			for units in [1, 16, 128] {
				let mut log = Log::default();
				for pid in 0..pids {
					log.record(pid, &error);
				}
				for _ in 0..100 {
					log.record(pids - 1, &error);
				}
				// Media time stays paused, so this measures one touched PID's hot path,
				// independently of periodic summaries that visit every active burst.
				let start = std::time::Instant::now();
				for _ in 0..10_000 {
					for _ in 0..units {
						log.record(std::hint::black_box(pids - 1), &error);
					}
				}
				let nanos = start.elapsed().as_nanos() as f64 / (10_000 * units) as f64;
				println!("{pids},{units},{nanos:.1}");
			}
		}
	}

	#[tokio::test(start_paused = true)]
	async fn a_quiet_pid_starts_a_new_burst_between_summary_ticks() {
		let logs = super::super::logs::Logs::capture();
		let mut log = Log::default();
		let error = super::super::Error::Malformed("broken PES".into());
		log.record(97, &error);
		tokio::time::advance(stats::Log::INTERVAL / 2).await;
		log.record(97, &error);
		tokio::time::advance(stats::Log::INTERVAL / 2).await;
		log.flush(kio::clock::now());
		// This PID is quiet for a full interval before the next global summary tick.
		tokio::time::advance(stats::Log::INTERVAL / 2).await;
		log.record(97, &error);
		logs.assert(|lines| {
			let first = lines
				.iter()
				.filter(|line| line.contains("dropped a damaged TS unit"))
				.count();
			if first == 2 {
				Ok(())
			} else {
				Err(format!("expected an immediate new-burst warning, got {first}"))
			}
		});
	}

	#[tokio::test(start_paused = true)]
	async fn a_continuous_burst_logs_one_summary_per_interval() {
		let logs = super::super::logs::Logs::capture();
		let mut log = Log::default();
		let error = super::super::Error::Malformed("broken PES".into());
		log.record(97, &error);
		for _ in 0..4 {
			tokio::time::advance(stats::Log::INTERVAL / 2).await;
			log.record(97, &error);
		}
		drop(log);
		logs.assert(|lines| {
			let first = lines
				.iter()
				.filter(|line| line.contains("dropped a damaged TS unit"))
				.count();
			let summaries: Vec<_> = lines
				.iter()
				.filter(|line| line.contains("TS damaged-unit summary"))
				.collect();
			if first == 1 && summaries.len() == 3 && summaries[1].contains("count=2") {
				Ok(())
			} else {
				Err(format!(
					"expected one burst and three summaries, got {first}/{summaries:?}"
				))
			}
		});
	}
}
