//! Exact replay: each case of a sweep runs in fresh processes of the test binary, with
//! std's hash keys and tokio's per-thread generator drawn from the case's seed.
//!
//! A plain [`run`](super::run) fixes the simulator's own scheduler, clock, and
//! [`rng`](crate::clock::rng), but three other inputs still vary from run to run:
//!
//! - std keys each thread's `HashMap` and `HashSet` from `getrandom` when the thread first
//!   creates a `RandomState`, and iteration order then decides what a task sends or wakes.
//! - tokio's per-thread generator, which orders `select!`'s branches, is seeded from a
//!   `RandomState` and a process-wide counter, so two runs in one process never draw alike.
//! - Other process-wide counters (ids, and orders that follow them) advance across cases.
//!
//! [`replayable!`](crate::clock::sim::replayable) defines the test binary's `getrandom`, so
//! the thread running a case draws from its seed while every other thread asks the kernel.
//! [`Replay`] runs each case on such a thread in its own fresh process, so every counter
//! starts where it did last time, and runs it twice at once, comparing the schedules.

use std::{
	cell::Cell,
	fmt,
	fs::File,
	hash::BuildHasher,
	marker::PhantomData,
	panic::Location,
	path::{Path, PathBuf},
	process::{Command, ExitStatus},
	sync::Arc,
};

use serde::{Serialize, de::DeserializeOwned};

use super::{Trace, assertions::Hits, schedule::Config};

/// Names the case file a process runs. Set, the process runs that one case and exits.
const CASE: &str = "KIO_SIM_CASE";
/// Names the directory a replica writes its trace, output, and hits to.
const REPLICA: &str = "KIO_SIM_REPLICA";
/// The case's seed, as a plain run reads it.
const SEED: &str = "KIO_SIM_SEED";

/// The lines of a failed case's log its panic quotes.
const LOG_TAIL: usize = 20;

/// The file a replica writes its case's [`sim_sometimes!`](crate::sim_sometimes) hits to.
const HITS: &str = "hits.json";

/// The two replicas every case runs as.
const REPLICAS: [&str; 2] = ["a", "b"];

/// Define the test binary's `getrandom`, so a [`Replay`] case draws std's hash keys and
/// tokio's generator from its seed.
///
/// Invoke it once at the root of a test binary that makes a [`Replay`], never in a library
/// or a production binary: the thread running a case draws from the case's seed, and every
/// other thread asks the kernel as glibc would. Linux with glibc only: elsewhere it defines
/// nothing, and [`Replay::new`] fails.
///
/// ```ignore
/// kio::clock::sim::replayable!();
/// ```
pub use kio_macros::replayable;

thread_local! {
	/// The generator state of a thread running a case; unset on every other thread.
	static DRAWS: Cell<Option<u64>> = const { Cell::new(None) };
}

/// The `getrandom` that [`replayable!`] defines a test binary's as: fill `buf` from the
/// seed of the [`Replay`] case the thread runs, or from the kernel on any other thread.
///
/// # Safety
///
/// `buf` must hold `len` writable bytes, as glibc's `getrandom` requires.
pub unsafe fn getrandom(buf: *mut u8, len: usize, flags: std::ffi::c_uint) -> isize {
	// Const-initialized with no destructor, so this neither allocates nor fails late in a
	// thread's life.
	let Some(mut state) = DRAWS.get() else {
		return forward(buf, len, flags);
	};
	let len = len.min(isize::MAX as usize);
	// Written through the pointer, never as a `&mut [u8]`: the caller may pass uninitialized
	// storage, as the `getrandom` crate's `fill_uninit` does.
	for at in (0..len).step_by(8) {
		let draw = splitmix(&mut state).to_le_bytes();
		let count = (len - at).min(draw.len());
		// SAFETY: the caller guarantees `buf` holds `len` writable bytes, and
		// `at + count <= len`; `draw` is a local that cannot overlap it.
		unsafe { std::ptr::copy_nonoverlapping(draw.as_ptr(), buf.add(at), count) };
	}
	DRAWS.set(Some(state));
	len as isize
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn forward(buf: *mut u8, len: usize, flags: std::ffi::c_uint) -> isize {
	// SAFETY: the raw syscall takes the caller's arguments unchanged, under the same contract
	// `getrandom` gives them.
	unsafe { libc::syscall(libc::SYS_getrandom, buf, len, flags) as isize }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn forward(_buf: *mut u8, _len: usize, _flags: std::ffi::c_uint) -> isize {
	unreachable!("kio::clock::sim::replayable! defines getrandom only on Linux with glibc")
}

/// SplitMix64: one word per call, and every seed a full-period stream.
fn splitmix(state: &mut u64) -> u64 {
	*state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
	let mut z = *state;
	z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
	z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
	z ^ (z >> 31)
}

/// Draw the calling thread's `getrandom` from `seed`, apart from the simulator's own
/// generators, which take the seed as it is.
fn seed_thread(seed: u64) {
	DRAWS.set(Some(seed ^ 0x6765_7472_616E_646F));
}

/// A case thread's first `RandomState`, hashing a fixed value: equal on two threads
/// seeded alike only when std's keys come from the case seed.
fn first_hash() -> u64 {
	std::hash::RandomState::new().hash_one(0u64)
}

/// Runs a test's cases each in fresh processes of the test binary, so a failing case
/// replays exactly: poll for poll, std hash order and tokio's `select!` order included.
///
/// [`new`](Self::new) names the case function and [`run`](Self::run) runs one case,
/// identified by its seed and its serialized input. `run` starts two processes of the
/// current test binary that each run only this test, up to its `Replay::new`, which runs
/// the case on a thread whose `getrandom` draws from the seed and exits. The two must
/// agree on their schedule trace (see [`trace`](super::trace)) and the case's output, or
/// `run` panics naming the first difference. A case that fails panics `run` with a
/// command that replays it; that command is itself such a fresh-process run.
///
/// A shrinking property test calls `run` once per candidate, so every shrink step runs
/// fresh too. Each test makes at most one `Replay`.
///
/// Requires Linux with glibc, a test binary that invokes
/// [`replayable!`](crate::clock::sim::replayable), and the libtest harness.
/// `KIO_SIM_SCHEDULE` and `KIO_SIM_PROBE` carry over to each case, and a passing case's
/// [`sim_sometimes!`](crate::sim_sometimes) hits count toward the
/// [`Assertions`](super::Assertions) observing `run`.
///
/// ```ignore
/// kio::clock::sim::replayable!();
///
/// #[test]
/// fn sweep() {
///     let replay = kio::clock::sim::Replay::new(|faults: Vec<Fault>| run_case(faults));
///     for seed in 0..16 {
///         replay.run(seed, &faults_for(seed));
///     }
/// }
/// ```
pub struct Replay<I, O> {
	/// The test's name as libtest filters it.
	test: String,
	/// Where the test made it, which a case process checks it reached.
	at: &'static Location<'static>,
	case: PhantomData<fn(I) -> O>,
}

impl<I, O> Replay<I, O>
where
	I: Serialize,
	O: DeserializeOwned,
{
	/// The replay of this test's cases, each the simulated run of `case(input)`.
	///
	/// In a process started to run one case, runs it and exits instead of returning.
	///
	/// # Panics
	///
	/// Off Linux with glibc, outside a libtest test thread, and in a case process when the
	/// test binary does not invoke [`replayable!`](crate::clock::sim::replayable) or the
	/// case fails.
	#[track_caller]
	pub fn new<C, F>(case: C) -> Self
	where
		C: FnOnce(I) -> F + Send + 'static,
		F: IntoFuture<Output = O>,
		I: DeserializeOwned,
		O: Serialize + 'static,
	{
		if !cfg!(all(target_os = "linux", target_env = "gnu")) {
			panic!(
				"kio::clock::sim::Replay seeds std's hash keys through glibc's getrandom, so it runs only on Linux with \
				 glibc"
			);
		}
		let thread = std::thread::current();
		let test = match thread.name() {
			Some(name) if name != "main" => name.to_string(),
			_ => panic!("kio::clock::sim::Replay::new runs on a libtest test thread, which is named after its test"),
		};
		let at = Location::caller();
		if let Some(path) = std::env::var_os(CASE) {
			// A case process exits rather than returning, or unwinding into the test, whose
			// `should_panic` would pass a failed case. The message comes last, after any
			// backtrace, so a failure's quoted log tail shows it.
			let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_case(Path::new(&path), at, case)));
			match ran {
				Ok(()) => std::process::exit(0),
				Err(panic) => {
					eprintln!(
						"kio::clock::sim::Replay: the case made at {at} panicked: {}",
						message(&*panic)
					);
					std::process::exit(101)
				}
			}
		}
		Self {
			test,
			at,
			case: PhantomData,
		}
	}

	/// Run the case `input` from `seed` in two fresh processes, returning its output.
	///
	/// # Panics
	///
	/// When the case fails, printing a command that replays it, or when the two runs
	/// differ, naming the first difference and each failed replica's status and log
	/// ending; either keeps the case's files. Also when a
	/// process cannot start or its files cannot be written or read.
	pub fn run(&self, seed: u64, input: &I) -> O {
		let config = Config::from_env();
		let dir = tempfile::Builder::new()
			.prefix("kio-sim-")
			.tempdir()
			.expect("create a kio::clock::sim::Replay directory");
		let root = dir.path();
		let case = root.join("case.json");
		let at = self.at.to_string();
		let json = serde_json::to_vec(&(at, input)).expect("serialize a kio::clock::sim::Replay case");
		write(&case, &json);

		let exe = std::env::current_exe().expect("the test binary's path");
		let cwd = std::env::current_dir().expect("the test's working directory");
		let args = [
			self.test.as_str(),
			"--exact",
			"--include-ignored",
			"--nocapture",
			"--test-threads=1",
		];
		// Its own replica directory, so a hand replay takes the replicas' path without
		// overwriting their files.
		let command = format!(
			"cd {} && {CASE}={} {REPLICA}={} {SEED}={seed}{config} {} {}",
			quote(&cwd),
			quote(&case),
			quote(&root.join("replay")),
			quote(&exe),
			args.join(" ")
		);

		let replicas: Vec<(PathBuf, std::process::Child)> = REPLICAS
			.iter()
			.map(|name| {
				let out = root.join(name);
				std::fs::create_dir(&out).unwrap_or_else(|err| panic!("create {}: {err}", out.display()));
				let log = File::create(out.join("log")).expect("create a replica log");
				let mut child = Command::new(&exe);
				child
					.args(args)
					.env(CASE, &case)
					.env(SEED, seed.to_string())
					.env(REPLICA, &out)
					.envs(config.vars())
					.stdin(std::process::Stdio::null())
					.stdout(log.try_clone().expect("clone a replica log"))
					.stderr(log);
				let child = child
					.spawn()
					.unwrap_or_else(|err| panic!("start {}: {err}", exe.display()));
				(out, child)
			})
			.collect();
		let replicas: Vec<(PathBuf, ExitStatus)> = replicas
			.into_iter()
			.map(|(out, mut child)| {
				let status = child.wait().expect("wait for a replica");
				(out, status)
			})
			.collect();

		// Kept unless the case passes, so every failure below leaves its files.
		let kept = dir.keep();
		let [(a, status), (b, other)] = &replicas[..] else {
			unreachable!("two replicas")
		};
		if let Some(difference) = diverge(a, b, [status.success(), other.success()]) {
			panic!(
				"kio::clock::sim::Replay: two fresh-process runs of one case diverged {difference}; its files are kept \
				 in {}; replay one with\n{command}{}",
				kept.display(),
				failures(&replicas)
			);
		}
		if !status.success() {
			panic!(
				"kio::clock::sim::Replay: the case failed ({status}) the same way in both fresh-process runs; its \
				 files are kept in {}; replay it with\n{command}\nreplica a's log ends:\n{}",
				kept.display(),
				log_ending(a)
			);
		}
		let output = a.join("output.json");
		assert!(
			output.exists(),
			"kio::clock::sim::Replay: the case process exited without running the case: is `{}` this test's exact \
			 name, and does the test make its Replay before anything that could exit? Its files are kept in {}; \
			 replay it with\n{command}",
			self.test,
			kept.display()
		);
		let output = read_result(&output, &kept, &command);
		let hits: Hits = read_result(&a.join(HITS), &kept, &command);
		super::assertions::merge(hits.iter().map(|(site, count)| (site.as_str(), *count)));
		std::fs::remove_dir_all(&kept).unwrap_or_else(|err| panic!("remove {}: {err}", kept.display()));
		output
	}
}

impl<I, O> fmt::Debug for Replay<I, O> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Replay").field("test", &self.test).finish()
	}
}

/// Run the case in `path` on a fresh thread seeded from `KIO_SIM_SEED`, and write its trace,
/// output, and hits to `KIO_SIM_REPLICA` when that is set.
fn run_case<I, O, C, F>(path: &Path, at: &'static Location<'static>, case: C)
where
	C: FnOnce(I) -> F + Send + 'static,
	F: IntoFuture<Output = O>,
	I: DeserializeOwned,
	O: Serialize + 'static,
{
	let seed: u64 = match std::env::var(SEED) {
		Ok(seed) => seed
			.parse()
			.unwrap_or_else(|_| panic!("{SEED} must be a u64, not {seed:?}")),
		Err(err) => panic!("{CASE} needs {SEED}: {err}"),
	};
	let config = Config::from_env();
	let replica = std::env::var_os(REPLICA).map(PathBuf::from);
	if let Some(dir) = &replica {
		std::fs::create_dir_all(dir).unwrap_or_else(|err| panic!("create {}: {err}", dir.display()));
	}
	let json = read(path);

	// A thread seeded alike, whose first hash the case thread's must match.
	let expected = std::thread::spawn(move || {
		seed_thread(seed);
		first_hash()
	})
	.join()
	.expect("a probe thread");

	let thread = std::thread::current();
	let name = thread.name().unwrap_or("case").to_string();
	let ran = std::thread::Builder::new()
		.name(name)
		.spawn(move || {
			seed_thread(seed);
			assert_eq!(
				first_hash(),
				expected,
				"std's hash keys did not follow the case seed: invoke kio::clock::sim::replayable!() once at the root \
				 of this test binary"
			);
			// Deserialized here, so any map it builds draws from the seed too.
			let (made, input): (String, I) =
				serde_json::from_slice(&json).expect("deserialize a kio::clock::sim::Replay case");
			assert_eq!(
				made,
				at.to_string(),
				"the case is for the kio::clock::sim::Replay made at {made}, but the test reached one made at {at} \
				 first: make one Replay per test"
			);
			let trace = replica.as_ref().map(|dir| Arc::new(Trace::create(&dir.join("trace"))));
			// Called inside the run, so a timer the case makes up front is a simulated one.
			let (output, hits) = super::assertions::collect(|| {
				super::enter(seed, None, config, trace, async move { case(input).await })
			});
			if let Some(dir) = &replica {
				let output = serde_json::to_vec(&output).expect("serialize a kio::clock::sim::Replay output");
				write(&dir.join("output.json"), &output);
				let hits = serde_json::to_vec(&hits).expect("serialize a kio::clock::sim::Replay case's hits");
				write(&dir.join(HITS), &hits);
			}
		})
		.expect("spawn a case thread")
		.join();
	if let Err(panic) = ran {
		std::panic::resume_unwind(panic);
	}
}

/// A failed case's log from the case process's closing report, which holds the whole panic
/// message, or its last lines when it has none.
fn ending(log: &str) -> String {
	if let Some(at) = log.rfind("kio::clock::sim::Replay: the case made at") {
		return log[at..].to_string();
	}
	let lines: Vec<&str> = log.lines().collect();
	lines[lines.len().saturating_sub(LOG_TAIL)..].join("\n")
}

/// The end of the log in replica directory `dir`, as [`ending`] picks it.
fn log_ending(dir: &Path) -> String {
	match std::fs::read(dir.join("log")) {
		Ok(log) => ending(&String::from_utf8_lossy(&log)),
		Err(err) => format!("(unreadable: {err})"),
	}
}

/// Each failed replica's status and log ending, which a divergence report appends: a
/// replica that fails for a reason of its own, such as a full disk, diverges first, and
/// only its log names the cause.
fn failures(replicas: &[(PathBuf, ExitStatus)]) -> String {
	REPLICAS
		.iter()
		.zip(replicas)
		.filter(|(_, (_, status))| !status.success())
		.map(|(name, (dir, status))| format!("\nreplica {name} failed ({status}); its log ends:\n{}", log_ending(dir)))
		.collect()
}

/// A panic's message, when it has one.
fn message(panic: &(dyn std::any::Any + Send)) -> &str {
	match (panic.downcast_ref::<&str>(), panic.downcast_ref::<String>()) {
		(Some(message), _) => message,
		(_, Some(message)) => message,
		_ => "a panic without a message",
	}
}

/// `arg` as one shell word.
fn quote(arg: &Path) -> String {
	let arg = arg.to_string_lossy();
	let plain = !arg.is_empty()
		&& arg
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || b"_-./:=,+@%".contains(&byte));
	match plain {
		true => arg.into_owned(),
		false => format!("'{}'", arg.replace('\'', r"'\''")),
	}
}

/// The first difference between replicas `a` and `b`, in their traces, outcome, or output.
fn diverge(a: &Path, b: &Path, outcomes: [bool; 2]) -> Option<String> {
	let trace = |dir: &Path| std::fs::read_to_string(dir.join("trace")).unwrap_or_default();
	let (left, right) = (trace(a), trace(b));
	let mut spawned = std::collections::HashMap::new();
	let lines = (left.lines().map(Some).chain(std::iter::repeat(None)))
		.zip(right.lines().map(Some).chain(std::iter::repeat(None)))
		.enumerate();
	for (at, (left, right)) in lines {
		if left.is_none() && right.is_none() {
			break;
		}
		if left == right {
			if let Some(spawn) = left.and_then(|line| line.strip_prefix("spawn "))
				&& let Some((id, location)) = spawn.split_once(' ')
			{
				spawned.insert(id.to_string(), location.to_string());
			}
			continue;
		}
		let describe = |line: Option<&str>| match line {
			None => "the trace ended".to_string(),
			Some(line) => {
				let task = line
					.split_once(' ')
					.and_then(|(kind, id)| matches!(kind, "poll" | "wake").then_some(id))
					.and_then(|id| spawned.get(id));
				match task {
					Some(location) => format!("`{line}` (the task spawned at {location})"),
					None => format!("`{line}`"),
				}
			}
		};
		return Some(format!(
			"at trace line {}: {} against {}",
			at + 1,
			describe(left),
			describe(right)
		));
	}
	if outcomes[0] != outcomes[1] {
		return Some(format!(
			"in their outcome: replica a {}, replica b {}",
			outcome(outcomes[0]),
			outcome(outcomes[1])
		));
	}
	let file = |dir: &Path, name: &str| std::fs::read(dir.join(name)).ok();
	if file(a, "output.json") != file(b, "output.json") {
		return Some("in the case's output".to_string());
	}
	if file(a, HITS) != file(b, HITS) {
		return Some("in the case's sim_sometimes! hits".to_string());
	}
	None
}

fn outcome(success: bool) -> &'static str {
	match success {
		true => "passed",
		false => "failed",
	}
}

fn read_result<T: DeserializeOwned>(path: &Path, kept: &Path, command: &str) -> T {
	std::fs::read(path)
		.and_then(|bytes| serde_json::from_slice(&bytes).map_err(Into::into))
		.unwrap_or_else(|err| {
			panic!(
				"kio::clock::sim::Replay: read {}: {err}; its files are kept in {}; replay it with\n{command}",
				path.display(),
				kept.display()
			)
		})
}

fn read(path: &Path) -> Vec<u8> {
	std::fs::read(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn write(path: &Path, contents: &[u8]) {
	std::fs::write(path, contents).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
}

// The fixtures build exit statuses from raw wait statuses, as only Unix spells them.
#[cfg(all(test, unix))]
mod tests {
	use std::os::unix::process::ExitStatusExt;

	use super::*;

	/// A replica directory holding `trace` and, when given, `log`.
	fn replica(root: &Path, name: &str, trace: &str, log: Option<&str>) -> PathBuf {
		let dir = root.join(name);
		std::fs::create_dir(&dir).unwrap();
		write(&dir.join("trace"), trace.as_bytes());
		if let Some(log) = log {
			write(&dir.join("log"), log.as_bytes());
		}
		dir
	}

	/// Replica a fails writing its trace: the panic's cleanup wakes a task where b goes on to
	/// its next probe. The report names that first trace difference, then a's status and the
	/// end of its log, which alone says why.
	#[test]
	#[cfg_attr(miri, ignore = "creates directories, which Miri isolates")]
	fn a_divergence_carries_the_failed_replica_log() {
		let root = tempfile::tempdir().unwrap();
		let shared = "spawn 1 src/probe.rs:10:5\npoll 1\nprobe 1\nspawn 2 src/cleanup.rs:20:9\npoll 2\n";
		let noise: String = (0..LOG_TAIL * 2).map(|line| format!("noise {line}\n")).collect();
		let log = format!(
			"{noise}kio::clock::sim::Replay: the case made at src/test.rs:1:1 panicked: write a kio::clock::sim \
			 replay trace: No space left on device (os error 28)\n"
		);
		let a = replica(root.path(), "a", &format!("{shared}wake 2\nwake 2\n"), Some(&log));
		let b = replica(root.path(), "b", &format!("{shared}poll 1\nprobe 1\n"), Some("noise\n"));
		let replicas = [(a, ExitStatus::from_raw(101 << 8)), (b, ExitStatus::from_raw(0))];

		let [(a, _), (b, _)] = &replicas;
		assert_eq!(
			diverge(a, b, [false, true]).as_deref(),
			Some(
				"at trace line 6: `wake 2` (the task spawned at src/cleanup.rs:20:9) against `poll 1` (the task \
				 spawned at src/probe.rs:10:5)"
			)
		);
		let failures = failures(&replicas);
		assert!(
			failures
				.starts_with("\nreplica a failed (exit status: 101); its log ends:\nkio::clock::sim::Replay: the case"),
			"{failures}"
		);
		assert!(failures.contains("No space left on device"), "{failures}");
		assert!(!failures.contains("noise"), "{failures}");
		assert!(!failures.contains("replica b"), "{failures}");
	}

	/// A replica killed before its closing report still shows its status and last lines,
	/// and one whose log is gone says so.
	#[test]
	#[cfg_attr(miri, ignore = "creates directories, which Miri isolates")]
	fn a_failure_without_a_report_shows_a_bounded_tail() {
		let root = tempfile::tempdir().unwrap();
		let log: String = (0..LOG_TAIL * 2).map(|line| format!("line {line}\n")).collect();
		let a = replica(root.path(), "a", "", Some(&log));
		let b = replica(root.path(), "b", "", None);
		let failures = failures(&[(a, ExitStatus::from_raw(9)), (b, ExitStatus::from_raw(101 << 8))]);
		let first = format!("line {LOG_TAIL}\n");
		let tail: String = (LOG_TAIL..LOG_TAIL * 2).map(|line| format!("line {line}\n")).collect();
		assert!(
			failures.starts_with(&format!(
				"\nreplica a failed (signal: 9 (SIGKILL)); its log ends:\n{first}"
			)),
			"{failures}"
		);
		assert!(failures.contains(tail.trim_end()), "{failures}");
		assert!(!failures.contains(&format!("line {}\n", LOG_TAIL - 1)), "{failures}");
		assert!(
			failures.contains("\nreplica b failed (exit status: 101); its log ends:\n(unreadable: "),
			"{failures}"
		);
	}
}
