use super::*;

/// A duration shorter than the interval must cap the sleep, not stretch the
/// run to the full interval (10ms of sampling used to take a whole second).
#[test]
fn short_duration_caps_the_sleep() {
	let second = Duration::from_secs(1);
	let ms = Duration::from_millis(10);

	// No duration: always the full interval.
	assert_eq!(next_delay(second, None, second * 100), Some(second));
	// Time remains: sleep the smaller of interval and what's left.
	assert_eq!(next_delay(second, Some(ms), Duration::ZERO), Some(ms));
	assert_eq!(next_delay(ms, Some(second), Duration::ZERO), Some(ms));
	// Elapsed at or past the duration: done.
	assert_eq!(next_delay(second, Some(ms), ms), None);
	assert_eq!(next_delay(second, Some(ms), second), None);
}

/// The process-wide context-switch totals must stay monotonic when a
/// thread exits between samples. A naive per-sample sum would drop the
/// dead thread's counters, go backwards, and read as a process restart
/// downstream.
#[test]
fn ctx_totals_survive_thread_exit() {
	let mut ctx = CtxTotals::default();

	// Sample 1: two live threads.
	ctx.observe(1, 10, 1);
	ctx.observe(2, 5, 2);
	ctx.retain(|tid| [1, 2].contains(&tid));
	assert_eq!((ctx.voluntary, ctx.involuntary), (15, 3));

	// Sample 2: thread 2 exited; thread 1 advanced. Thread 2's counts stay.
	ctx.observe(1, 12, 1);
	ctx.retain(|tid| tid == 1);
	assert_eq!((ctx.voluntary, ctx.involuntary), (17, 3));

	// Sample 3: tid 2 is reused by a fresh thread; its counters start over
	// and must add in full rather than diff against the dead thread's.
	ctx.observe(1, 12, 1);
	ctx.observe(2, 3, 1);
	assert_eq!((ctx.voluntary, ctx.involuntary), (20, 4));
}

/// A target whose `/proc/<pid>/fd` belongs to another user keeps its CPU
/// and memory samples and loses only the UDP fields, for good; any other
/// fd error still reads as the target exiting.
#[tokio::test(start_paused = true)]
async fn denied_fd_table_drops_only_udp() {
	let all = HashMap::new();
	let mut target = Target::new(Process::myself().unwrap());
	let denied = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
	assert!(udp_sample(&mut target, &all, denied).unwrap().is_none());
	assert!(target.udp_denied);
	let tps = procfs::ticks_per_second() as f64;
	let record = sample(&mut target, tps, procfs::page_size(), false, (0.0, 1), Some(&all)).unwrap();
	assert!(record.udp.is_none());

	let mut target = Target::new(Process::myself().unwrap());
	let gone = Err(std::io::Error::from(std::io::ErrorKind::NotFound));
	assert!(udp_sample(&mut target, &all, gone).is_err());
	assert!(!target.udp_denied);
	assert!(udp_sample(&mut target, &all, Ok(HashSet::new())).unwrap().is_some());
}
