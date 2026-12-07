//! The scenarios the scorecard runs, averaged over seeds, as markdown tables

use std::fmt::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::sim::Path;
use crate::stack::{Lost, Variant};
use crate::workload::{self, BulkRun, Frames, MediaRun, Recovery, SimulcastRun, StepRun, Steps};

pub const BEGIN: &str = "<!-- cc-sim results begin -->";
pub const END: &str = "<!-- cc-sim results end -->";

/// Every scenario runs once per seed; tables show the mean
pub const SEEDS: [u64; 3] = [1, 2, 3];

/// 4 Mbit/s
const RATE: u64 = 500_000;
const RTTS: [u64; 4] = [20, 40, 100, 200];
const BUFFERS: [u32; 4] = [1, 4, 16, 64];
const BULK: Duration = Duration::from_secs(30);
/// The round trip every scenario but the RTT sweep runs at
const RTT: Duration = Duration::from_millis(40);

fn path(rate: u64, rtt: Duration, bdps: u32, ecn: bool) -> Path {
	Path {
		latency: rtt / 2,
		rate,
		buffer: bdps * Path::bdp(rate, rtt),
		ecn,
	}
}

/// Runs `f` over `jobs` on every core, keeping their order
fn parallel<T: Sync, R: Send>(jobs: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
	let threads = std::thread::available_parallelism()
		.map_or(1, |n| n.get())
		.min(jobs.len().max(1));
	let next = AtomicUsize::new(0);
	let results = Mutex::new((0..jobs.len()).map(|_| None).collect::<Vec<_>>());
	std::thread::scope(|scope| {
		for _ in 0..threads {
			scope.spawn(|| {
				loop {
					let index = next.fetch_add(1, Ordering::Relaxed);
					let Some(job) = jobs.get(index) else { break };
					let result = f(job);
					results.lock().unwrap()[index] = Some(result);
				}
			});
		}
	});
	results.into_inner().unwrap().into_iter().map(Option::unwrap).collect()
}

/// Runs `f` for each variant and seed, returning each variant's runs, or why a connection was
/// lost in how many of them
fn sweep<R: Send>(
	variants: &[Variant],
	f: impl Fn(Variant, u64) -> Result<R, Lost> + Sync,
) -> Vec<Result<Vec<R>, String>> {
	let jobs: Vec<(Variant, u64)> = variants.iter().flat_map(|&v| SEEDS.map(|s| (v, s))).collect();
	let mut results = parallel(&jobs, |&(v, s)| f(v, s)).into_iter();
	variants
		.iter()
		.map(|_| {
			let runs: Vec<Result<R, Lost>> = results.by_ref().take(SEEDS.len()).collect();
			let lost: Vec<&Lost> = runs.iter().filter_map(|r| r.as_ref().err()).collect();
			match lost.first() {
				Some(Lost(reason)) => Err(format!("lost {}/{}: {reason}", lost.len(), SEEDS.len())),
				None => Ok(runs.into_iter().map(|r| r.ok().unwrap()).collect()),
			}
		})
		.collect()
}

/// A table row for a variant whose connection was lost, spanning `columns` cells
fn lost_row(label: &str, lost: &str, columns: usize) -> String {
	format!("| {label} | {lost} |{}", " - |".repeat(columns - 1))
}

fn mean(values: impl Iterator<Item = f64>) -> f64 {
	let (sum, n) = values.fold((0.0, 0), |(sum, n), v| (sum + v, n + 1));
	sum / n.max(1) as f64
}

/// A convergence time averaged over the seeds that converged, naming those that never did
fn converge(times: &[Option<Duration>]) -> String {
	let done: Vec<f64> = times.iter().flatten().map(Duration::as_secs_f64).collect();
	let stuck = times.len() - done.len();
	match (done.is_empty(), stuck) {
		(true, _) => "stuck".into(),
		(false, 0) => format!("{:.2} s", mean(done.into_iter())),
		(false, stuck) => format!("{:.2} s ({stuck}/{} stuck)", mean(done.into_iter()), times.len()),
	}
}

/// A simulcast recovery time averaged over the seeds that recovered, naming those that were
/// already back early or never were
fn recovery(runs: &[Recovery]) -> String {
	let times: Vec<f64> = runs
		.iter()
		.filter_map(|r| match r {
			Recovery::After(t) => Some(t.as_secs_f64()),
			_ => None,
		})
		.collect();
	let others: Vec<String> = [(Recovery::Early, "early"), (Recovery::Never, "stuck")]
		.into_iter()
		.filter_map(|(want, label)| match runs.iter().filter(|&&r| r == want).count() {
			0 => None,
			n if n == runs.len() => Some(label.into()),
			n => Some(format!("{n}/{} {label}", runs.len())),
		})
		.collect();
	match (times.is_empty(), others.is_empty()) {
		(true, _) => others.join(", "),
		(false, true) => format!("{:.2} s", mean(times.into_iter())),
		(false, false) => format!("{:.2} s ({})", mean(times.into_iter()), others.join(", ")),
	}
}

fn optional(values: &[Option<f64>], format: impl Fn(f64) -> String) -> String {
	match values.iter().copied().collect::<Option<Vec<f64>>>() {
		Some(values) => format(mean(values.into_iter())),
		None => "N/A".into(),
	}
}

fn bulk_cell(runs: &[BulkRun]) -> String {
	let delay = |i: usize| mean(runs.iter().map(|r| r.delay[i]));
	format!(
		"{:.0}% · {:.0}/{:.0}/{:.0} ms · {:.0}",
		100.0 * mean(runs.iter().map(|r| r.utilization)),
		delay(0),
		delay(1),
		delay(2),
		mean(runs.iter().map(|r| r.drops as f64)),
	)
}

fn frames_cells(frames: &[&Frames]) -> String {
	let delay = |i: usize| mean(frames.iter().map(|f| f.delay[i]));
	format!("{:.0} | {:.0} | {:.0} | {}", delay(0), delay(1), delay(2), late(frames),)
}

/// Frames late or dropped, of all sent
fn late(frames: &[&Frames]) -> String {
	format!(
		"{:.1} ({:.1} dropped) / {}",
		mean(frames.iter().map(|f| f.late as f64)),
		mean(frames.iter().map(|f| f.dropped as f64)),
		frames[0].count
	)
}

/// Runs every variant's simulcast scenario, the one that exercises the most randomness and
/// state, twice on one seed and fails loud unless both runs match exactly
pub fn replay() {
	let mut variants = Variant::ALL.to_vec();
	variants.push(Variant::KuicBbr3 { probe: true });
	let jobs: Vec<(Variant, usize)> = variants.iter().flat_map(|&v| [(v, 0), (v, 1)]).collect();
	let runs = parallel(&jobs, |&(v, _)| simulcast(v, SEEDS[0], false));
	for (pair, variant) in runs.chunks(2).zip(&variants) {
		assert_eq!(pair[0], pair[1], "{} did not replay its seed", variant.label());
	}
	eprintln!("replay: {} variants matched", variants.len());
}

/// Long enough at 500 kbit/s for every BBR's max-bw filter, up to two ProbeBW cycles of 3 s,
/// to forget 4 Mbit/s, and then to sit application-limited on a low rung
const SIMULCAST: Steps = Steps {
	down: Duration::from_secs(10),
	up: Duration::from_secs(30),
	end: Duration::from_secs(50),
};

fn simulcast(variant: Variant, seed: u64, competing: bool) -> Result<SimulcastRun, Lost> {
	// 4x BDP at 4 Mbit/s: 80 KB, which queues 1.3 s at 500 kbit/s.
	let path = path(RATE, RTT, 4, false);
	workload::simulcast(variant, seed, path, 62_500, SIMULCAST, competing)
}

pub fn scorecard() -> String {
	let mut out = String::new();
	let variants = Variant::ALL;
	let w = &mut out;

	writeln!(w, "Seeds {}, each table the mean over them. Times are virtual. Delays are the bottleneck's queueing delay unless a table says frame delay.\n", SEEDS.map(|s| s.to_string()).join(", ")).unwrap();

	writeln!(w, "### Bulk bufferbloat matrix\n").unwrap();
	writeln!(
		w,
		"A {}-second bulk upload over a 4 Mbit/s drop-tail bottleneck, measured after {} s of warmup. Each cell: utilization (the bytes the flow carried through the bottleneck after warmup, over its capacity) · queueing delay p50/p95/p99 · tail drops over the whole run.\n",
		BULK.as_secs(),
		workload::WARMUP.as_secs()
	)
	.unwrap();
	for rtt in RTTS {
		let rtt = Duration::from_millis(rtt);
		writeln!(w, "#### {} ms RTT\n", rtt.as_millis()).unwrap();
		let header: Vec<String> = BUFFERS.iter().map(|b| format!("{b}x BDP")).collect();
		writeln!(w, "| Stack | {} |", header.join(" | ")).unwrap();
		writeln!(w, "|---|{}", "---|".repeat(BUFFERS.len())).unwrap();
		let cells: Vec<Vec<String>> = BUFFERS
			.iter()
			.map(|&b| {
				sweep(&variants, |v, s| {
					workload::bulk(v, s, path(RATE, rtt, b, false), BULK, false)
				})
				.iter()
				.map(|runs| match runs {
					Ok(runs) => bulk_cell(runs),
					Err(lost) => lost.clone(),
				})
				.collect()
			})
			.collect();
		for (i, variant) in variants.iter().enumerate() {
			let row: Vec<&str> = cells.iter().map(|column| column[i].as_str()).collect();
			writeln!(w, "| {} | {} |", variant.label(), row.join(" | ")).unwrap();
		}
		writeln!(w).unwrap();
	}

	writeln!(w, "### Capacity step\n").unwrap();
	writeln!(
		w,
		"A bulk upload at 40 ms RTT over a 4x BDP (80 KB) queue stepping 4 -> 1 -> 4 Mbit/s every 10 s. Down: from the drop until the queueing delay, averaged over 500 ms, is back within one RTT. Up: from the rise until the flow carries 85% of 4 Mbit/s through the bottleneck over 500 ms.\n"
	)
	.unwrap();
	writeln!(w, "| Stack | Down | Up | Delay p95 (ms) |\n|---|---|---|---|").unwrap();
	let steps = sweep(&variants, |v, s| {
		workload::step(v, s, path(RATE, RTT, 4, false), 125_000, Duration::from_secs(10))
	});
	for (variant, runs) in variants.iter().zip(&steps) {
		let runs = match runs {
			Ok(runs) => runs,
			Err(lost) => {
				writeln!(w, "{}", lost_row(variant.label(), lost, 3)).unwrap();
				continue;
			}
		};
		let down: Vec<_> = runs.iter().map(|r: &StepRun| r.down).collect();
		let up: Vec<_> = runs.iter().map(|r| r.up).collect();
		writeln!(
			w,
			"| {} | {} | {} | {:.0} |",
			variant.label(),
			converge(&down),
			converge(&up),
			mean(runs.iter().map(|r| r.delay_p95))
		)
		.unwrap();
	}
	writeln!(w).unwrap();

	writeln!(w, "### Coexistence with a CUBIC upload\n").unwrap();
	writeln!(
		w,
		"Each stack's bulk upload beside a kuic CUBIC upload at 40 ms RTT over a 4 Mbit/s 4x BDP queue for {} s. Share: the stack's part of the bytes both carried through the bottleneck after warmup (0.5 is fair).\n",
		BULK.as_secs()
	)
	.unwrap();
	writeln!(
		w,
		"| Stack | Share | Utilization · delay p50/p95/p99 · drops |\n|---|---|---|"
	)
	.unwrap();
	let shared = sweep(&variants, |v, s| {
		workload::bulk(v, s, path(RATE, RTT, 4, false), BULK, true)
	});
	for (variant, runs) in variants.iter().zip(&shared) {
		let runs = match runs {
			Ok(runs) => runs,
			Err(lost) => {
				writeln!(w, "{}", lost_row(variant.label(), lost, 2)).unwrap();
				continue;
			}
		};
		let share = mean(runs.iter().map(|r| r.share.unwrap()));
		writeln!(w, "| {} | {share:.2} | {} |", variant.label(), bulk_cell(runs)).unwrap();
	}
	writeln!(w).unwrap();

	writeln!(w, "### ECN\n").unwrap();
	writeln!(
		w,
		"A bulk upload at 40 ms RTT over a 4 Mbit/s 16x BDP queue that marks CE once half full, forwarded into each stack's receive-side ECN codepoint. Every stack here reads it.\n"
	)
	.unwrap();
	writeln!(
		w,
		"| Stack | Utilization · delay p50/p95/p99 · drops | CE marks |\n|---|---|---|"
	)
	.unwrap();
	let marked = sweep(&variants, |v, s| {
		workload::bulk(v, s, path(RATE, RTT, 16, true), BULK, false)
	});
	for (variant, runs) in variants.iter().zip(&marked) {
		let runs = match runs {
			Ok(runs) => runs,
			Err(lost) => {
				writeln!(w, "{}", lost_row(variant.label(), lost, 2)).unwrap();
				continue;
			}
		};
		let marks = mean(runs.iter().map(|r| r.marks as f64));
		writeln!(w, "| {} | {} | {marks:.0} |", variant.label(), bulk_cell(runs)).unwrap();
	}
	writeln!(w).unwrap();

	writeln!(w, "### App-limited live media (ProbeRTT skip)\n").unwrap();
	writeln!(
		w,
		"A 2 Mbit/s 30 fps stream with a 50 KB keyframe every 2 s, one stream per group, for 60 s at 40 ms RTT over a 16x BDP queue. Frame delay runs from the write until the server read the frame's last byte, over the frames that arrived; late frames missed the {} ms deadline or never arrived, dropped when their group was reset {} s after its last frame. Standing queue: the median over each second after warmup of the least queueing delay any packet met. The control shares the queue with a CUBIC upload, so kuic BBR3 must still enter ProbeRTT.\n",
		workload::DEADLINE.as_millis(),
		workload::EXPIRY.as_secs()
	)
	.unwrap();
	let duration = Duration::from_secs(60);
	for (title, rate, competing) in [
		("2.5 Mbit/s", 312_500, false),
		("4 Mbit/s", RATE, false),
		("4 Mbit/s beside a CUBIC upload (control)", RATE, true),
	] {
		writeln!(w, "#### {title}\n").unwrap();
		writeln!(w, "| Stack | Frame p50 (ms) | p99 | max | Late | ProbeRTT entries | Standing queue (ms) |\n|---|---|---|---|---|---|---|").unwrap();
		let runs = sweep(&variants, |v, s| {
			workload::media(v, s, path(rate, RTT, 16, false), duration, competing)
		});
		for (variant, runs) in variants.iter().zip(&runs) {
			let runs = match runs {
				Ok(runs) => runs,
				Err(lost) => {
					writeln!(w, "{}", lost_row(variant.label(), lost, 6)).unwrap();
					continue;
				}
			};
			let frames: Vec<&Frames> = runs.iter().map(|r: &MediaRun| &r.frames).collect();
			let entries: Vec<Option<f64>> = runs.iter().map(|r| r.probe_rtt.map(|n| n as f64)).collect();
			writeln!(
				w,
				"| {} | {} | {} | {:.0} |",
				variant.label(),
				frames_cells(&frames),
				optional(&entries, |n| format!("{n:.1}")),
				mean(runs.iter().map(|r| r.standing))
			)
			.unwrap();
		}
		writeln!(w).unwrap();
	}

	writeln!(w, "### Simulcast rendition recovery (probing)\n").unwrap();
	writeln!(
		w,
		"A 30 fps sender holds the top rung through the first {} s, then picks a rung of 250 kbit/s, 1, 2.5, or 4 Mbit/s every 500 ms: the highest the stack's bandwidth estimate covers, stepping down only below 85% of the current rung. Stacks without an estimate follow the congestion window over the RTT, marked `cwnd/RTT`. The 4 Mbit/s path at 40 ms RTT, over a 4x BDP (80 KB) queue, drops to 500 kbit/s after {} s and returns after {} s; the run ends at {} s. Down: until the sender picks a rung the path carries. Up: until it picks the top rung again, or `early` when it was already back on the top rung at the last pick before the path returned. Overhead: native probe bytes per media byte.\n",
		workload::WARMUP.as_secs(),
		SIMULCAST.down.as_secs(),
		SIMULCAST.up.as_secs(),
		SIMULCAST.end.as_secs(),
	)
	.unwrap();
	let mut probing = variants.to_vec();
	probing.insert(1, Variant::KuicBbr3 { probe: true });
	for (title, competing) in [("Alone", false), ("Beside a CUBIC upload", true)] {
		writeln!(w, "#### {title}\n").unwrap();
		writeln!(w, "| Stack | Rung from | Down | Up | Overhead | Frame p99 (ms) | Late | Competitor share |\n|---|---|---|---|---|---|---|---|").unwrap();
		let runs = sweep(&probing, |v, s| simulcast(v, s, competing));
		for (variant, runs) in probing.iter().zip(&runs) {
			let runs = match runs {
				Ok(runs) => runs,
				Err(lost) => {
					writeln!(w, "{}", lost_row(variant.label(), lost, 7)).unwrap();
					continue;
				}
			};
			let down: Vec<_> = runs.iter().map(|r: &SimulcastRun| r.down).collect();
			let up: Vec<Recovery> = runs.iter().map(|r| r.up).collect();
			let overhead: Vec<Option<f64>> = runs.iter().map(|r| r.overhead).collect();
			let share: Vec<Option<f64>> = runs.iter().map(|r| r.competitor_share).collect();
			writeln!(
				w,
				"| {} | {} | {} | {} | {} | {:.0} | {} | {} |",
				variant.label(),
				if runs[0].estimated { "estimate" } else { "cwnd/RTT" },
				converge(&down),
				recovery(&up),
				optional(&overhead, |o| format!("{:.1}%", 100.0 * o)),
				mean(runs.iter().map(|r| r.frames.delay[1])),
				late(&runs.iter().map(|r| &r.frames).collect::<Vec<_>>()),
				optional(&share, |s| format!("{s:.2}")),
			)
			.unwrap();
		}
		writeln!(w).unwrap();
	}
	out
}
