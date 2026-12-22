//! `kio::clock::sim::Replay` keeps schedules that follow std hash order and tokio's
//! `select!` order, and catches the same code when its randomness comes from an unseeded
//! thread instead.
#![cfg(all(feature = "unsafe", target_os = "linux", target_env = "gnu"))]

use std::{
	cell::RefCell,
	collections::HashSet,
	future::Future,
	hash::{BuildHasher, RandomState},
	path::PathBuf,
	rc::Rc,
	task::{Context, Poll, Waker},
};

use kio::clock::sim::{self, Replay};

kio::clock::sim::replayable!();

/// Values each taking the `values`-th slot of a hash set's iteration order.
const VALUES: u32 = 32;

/// Spawn a task per value in `order`, each yielding `value % 3` times before it records
/// itself, so the order decides the schedule and the output.
async fn schedule(order: Vec<u32>) -> Vec<u32> {
	let done = Rc::new(RefCell::new(Vec::new()));
	let tasks: Vec<_> = order
		.into_iter()
		.map(|value| {
			let done = done.clone();
			sim::spawn(async move {
				for _ in 0..value % 3 {
					sim::yield_now().await;
				}
				done.borrow_mut().push(value);
			})
		})
		.collect();
	for task in tasks {
		task.await.unwrap();
	}
	done.take()
}

/// Iteration order of `0..VALUES` in a set keyed by `state`.
fn hash_order(state: impl BuildHasher) -> Vec<u32> {
	let mut set = HashSet::with_hasher(state);
	set.extend(0..VALUES);
	set.into_iter().collect()
}

/// The branches an unbiased `select!` over two ready futures picks, `VALUES` times.
fn select_order() -> Vec<u32> {
	(0..VALUES)
		.map(|_| {
			let select = std::pin::pin!(async {
				tokio::select! {
					_ = std::future::ready(()) => 0,
					_ = std::future::ready(()) => 1,
				}
			});
			match select.poll(&mut Context::from_waker(Waker::noop())) {
				Poll::Ready(branch) => branch,
				Poll::Pending => unreachable!("both branches are ready"),
			}
		})
		.collect()
}

/// Run `f` on a fresh thread, which `getrandom` leaves to the kernel.
///
/// A deterministic test runner's preload answers the kernel's part from one fixed stream per
/// process, so replica a draws once more first and `f` still sees different randomness in each.
fn unseeded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
	let replica = std::env::var_os("KIO_SIM_REPLICA").expect("a replica directory");
	std::thread::spawn(move || {
		if PathBuf::from(replica).ends_with("a") {
			rand::random::<u64>();
		}
		f()
	})
	.join()
	.unwrap()
}

#[test]
fn hash_order_replays() {
	let replay = Replay::new(|()| async { schedule(hash_order(RandomState::new())).await });
	for seed in 0..2 {
		let order = replay.run(seed, &());
		assert_eq!(order.len(), VALUES as usize);
	}
}

#[test]
fn select_order_replays() {
	let replay = Replay::new(|()| async { schedule(select_order()).await });
	for seed in 0..2 {
		replay.run(seed, &());
	}
}

/// The message `run` panics with, and the directory it kept the case's files in.
fn failure(run: impl FnOnce()) -> (String, PathBuf) {
	let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).expect_err("the run panics");
	let failure = failure.downcast_ref::<String>().expect("a formatted panic").clone();
	let kept = failure
		.split_once("kept in ")
		.and_then(|(_, rest)| rest.split_once("; replay"))
		.map(|(dir, _)| PathBuf::from(dir))
		.expect("the panic names the kept files");
	(failure, kept)
}

/// Fail unless `run` panics that two replicas diverged.
fn assert_diverges(run: impl FnOnce()) {
	let (failure, kept) = failure(run);
	std::fs::remove_dir_all(kept).unwrap();
	assert!(failure.contains("diverged at trace line"), "{failure}");
}

/// The negative control: hash keys drawn through [`unseeded`] differ between the replicas,
/// so they iterate in different orders and the trace comparison catches it.
#[test]
fn hash_order_from_an_unseeded_thread_diverges() {
	let replay = Replay::new(|()| async {
		let state = unseeded(RandomState::new);
		schedule(hash_order(state)).await
	});
	assert_diverges(|| {
		replay.run(0, &());
	});
}

/// The negative control: tokio seeds an [`unseeded`] thread's generator differently in each
/// replica.
#[test]
fn select_order_on_an_unseeded_thread_diverges() {
	let replay = Replay::new(|()| async { schedule(unseeded(select_order)).await });
	assert_diverges(|| {
		replay.run(0, &());
	});
}

/// The input reaches the case, and the case's output comes back.
#[test]
fn the_input_reaches_the_case() {
	let replay = Replay::new(|values: Vec<u32>| async move { schedule(values).await });
	let mut output = replay.run(7, &vec![5, 3, 4]);
	output.sort();
	assert_eq!(output, vec![3, 4, 5]);
}

/// A timer the case function makes before its future first polls is a simulated one.
#[test]
fn the_case_function_runs_in_simulated_time() {
	let replay = Replay::new(|()| {
		let sleep = kio::clock::sleep(std::time::Duration::from_secs(60));
		async move {
			sleep.await;
			kio::clock::now()
				.saturating_duration_since(kio::clock::Instant::ZERO)
				.as_secs()
		}
	});
	assert_eq!(replay.run(0, &()), 60);
}

/// A failing case's printed command is a fresh-process run that fails the same way.
#[test]
fn a_failing_case_replays_from_its_printed_command() {
	let replay = Replay::new(|()| async {
		let order = schedule(hash_order(RandomState::new())).await;
		if !order.is_empty() {
			panic!("order {order:?}");
		}
	});
	let (failure, kept) = failure(|| replay.run(3, &()));
	let order = failure
		.lines()
		.find(|line| line.contains("order ["))
		.expect("the log tail quotes the case's panic");
	let command = failure
		.lines()
		.skip_while(|line| !line.ends_with("replay it with"))
		.nth(1)
		.expect("a replay command");

	let replayed = std::process::Command::new("sh")
		.args(["-c", command])
		.output()
		.expect("run the replay command");
	std::fs::remove_dir_all(kept).unwrap();
	assert!(!replayed.status.success(), "the replay failed too");
	let log = String::from_utf8_lossy(&replayed.stderr);
	assert!(
		log.lines().any(|line| line.contains(order.trim())),
		"the replay panicked with the same order:\n{log}"
	);
}

/// A replica failing for a reason of its own, such as a full disk, diverges at the first
/// trace difference, and the report carries its status and the end of its log, which
/// alone name the cause.
#[test]
fn a_divergence_reports_the_failed_replica() {
	let replay = Replay::new(|()| async {
		sim::spawn(async {}).await.unwrap();
		let replica = std::env::var_os("KIO_SIM_REPLICA").expect("a replica directory");
		if PathBuf::from(replica).ends_with("a") {
			panic!("replica a's own failure");
		}
		sim::spawn(async {}).await.unwrap();
	});
	let (failure, kept) = failure(|| replay.run(0, &()));
	std::fs::remove_dir_all(kept).unwrap();
	assert!(failure.contains("diverged at trace line"), "{failure}");
	let report = failure
		.split_once("\nreplica a failed (exit status: 101); its log ends:\n")
		.map(|(_, report)| report)
		.unwrap_or_else(|| panic!("the report names replica a's status: {failure}"));
	assert!(report.contains("panicked: replica a's own failure"), "{failure}");
	assert!(!failure.contains("replica b failed"), "{failure}");
}

/// rand's thread generator seeds itself through the `getrandom` crate.
#[test]
fn rand_draws_replay() {
	let replay = Replay::new(|()| async { rand::random::<u64>() });
	replay.run(0, &());
}

/// Each passing case's `sim_sometimes!` hits count toward the `Assertions` observing the
/// sweep, and a site no case hit fails it.
#[test]
fn case_hits_count_toward_assertions() {
	let replay = Replay::new(|seed: u64| async move {
		kio::sim_sometimes!(seed.is_multiple_of(2), "even");
		kio::sim_sometimes!(!seed.is_multiple_of(2), "odd");
	});
	let mut sites = sim::Assertions::new(["even", "odd", "never"]);
	sites.observe(|| {
		for seed in 0..3 {
			replay.run(seed, &seed);
		}
	});
	assert_eq!((sites.hits("even"), sites.hits("odd")), (2, 1));
	let failure = std::panic::catch_unwind(|| sites.verify()).expect_err("never is unhit");
	let failure = failure.downcast_ref::<String>().expect("a formatted panic");
	assert!(failure.contains(r#"["never"]"#), "{failure}");
}

/// Replicas whose hits differ diverge, though their schedules and outputs agree.
#[test]
fn hits_from_an_unseeded_thread_diverge() {
	let replay = Replay::new(|()| async {
		let site = format!("site-{}", unseeded(rand::random::<u64>));
		kio::sim_sometimes!(Box::leak(site.into_boxed_str()));
	});
	let (failure, kept) = failure(|| {
		replay.run(0, &());
	});
	std::fs::remove_dir_all(kept).unwrap();
	assert!(
		failure.contains("diverged in the case's sim_sometimes! hits"),
		"{failure}"
	);
}

/// Even a task that catches the panic fails its case, naming the site and the replay seed.
#[test]
fn a_broken_always_fails_its_case() {
	let replay = Replay::new(|seed: u64| async move {
		sim::spawn(async move {
			let _ = std::panic::catch_unwind(|| kio::sim_always!(seed != 3, "not-three"));
		})
		.await
		.unwrap();
	});
	replay.run(2, &2);
	let (failure, kept) = failure(|| {
		replay.run(3, &3);
	});
	std::fs::remove_dir_all(kept).unwrap();
	assert!(
		failure.contains(r#"kio::sim_always!("not-three") failed: seed != 3"#),
		"{failure}"
	);
	assert!(failure.contains("KIO_SIM_SEED=3"), "{failure}");
}
