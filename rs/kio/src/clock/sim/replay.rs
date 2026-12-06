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
	io::{BufWriter, Write},
	marker::PhantomData,
	panic::Location,
	path::{Path, PathBuf},
	process::Command,
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
};

use serde::{Serialize, de::DeserializeOwned};

use super::schedule::Config;

/// Names the case file a process runs. Set, the process runs that one case and exits.
const CASE: &str = "KIO_SIM_CASE";
/// Names the directory a replica writes its trace and output to.
const REPLICA: &str = "KIO_SIM_REPLICA";
/// The case's seed, as a plain run reads it.
const SEED: &str = "KIO_SIM_SEED";

/// The lines of a failed case's log its panic quotes.
const LOG_TAIL: usize = 20;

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
	// SAFETY: the caller guarantees `buf` holds `len` writable bytes, and `len` only shrank.
	let out = unsafe { std::slice::from_raw_parts_mut(buf, len) };
	for chunk in out.chunks_mut(8) {
		let draw = splitmix(&mut state).to_le_bytes();
		chunk.copy_from_slice(&draw[..chunk.len()]);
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

/// A replica's schedule: each poll, wake, spawn, and time step, and the case's own notes.
pub(super) struct Trace(Mutex<BufWriter<File>>);

impl Trace {
	fn create(path: &Path) -> Self {
		let file = File::create(path).unwrap_or_else(|err| panic!("create {}: {err}", path.display()));
		Self(Mutex::new(BufWriter::new(file)))
	}

	pub(super) fn line(&self, line: fmt::Arguments<'_>) {
		let mut out = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		writeln!(out, "{line}").expect("write a kio::clock::sim replay trace");
	}

	pub(super) fn flush(&self) {
		let mut out = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		out.flush().expect("flush a kio::clock::sim replay trace");
	}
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
/// `KIO_SIM_SCHEDULE` and `KIO_SIM_PROBE` carry over to each case.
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
		if let Some(path) = std::env::var_os(CASE) {
			run_case(Path::new(&path), Location::caller(), case);
		}
		Self {
			test,
			case: PhantomData,
		}
	}

	/// Run the case `input` from `seed` in two fresh processes, returning its output.
	///
	/// # Panics
	///
	/// When the case fails, printing a command that replays it, or when the two runs
	/// differ, naming the first difference. Also when a process cannot start or its files
	/// cannot be written or read.
	pub fn run(&self, seed: u64, input: &I) -> O {
		static CASES: AtomicU64 = AtomicU64::new(0);
		let config = Config::from_env();
		let dir = std::env::temp_dir().join(format!(
			"kio-sim-{}-{}",
			std::process::id(),
			CASES.fetch_add(1, Ordering::Relaxed)
		));
		// A failed case from an earlier process with the same id may have left its files.
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("create {}: {err}", dir.display()));
		let case = dir.join("case.json");
		let json = serde_json::to_vec(input).expect("serialize a kio::clock::sim::Replay case");
		write(&case, &json);

		let exe = std::env::current_exe().expect("the test binary's path");
		let args = [
			self.test.as_str(),
			"--exact",
			"--include-ignored",
			"--nocapture",
			"--test-threads=1",
		];
		let command = format!(
			"{CASE}={} {SEED}={seed}{config} {} {}",
			case.display(),
			exe.display(),
			args.join(" ")
		);

		let replicas: Vec<(PathBuf, std::process::Child)> = REPLICAS
			.iter()
			.map(|name| {
				let out = dir.join(name);
				std::fs::create_dir_all(&out).unwrap_or_else(|err| panic!("create {}: {err}", out.display()));
				let log = File::create(out.join("log")).expect("create a replica log");
				let mut child = Command::new(&exe);
				child
					.args(args)
					.env(CASE, &case)
					.env(SEED, seed.to_string())
					.env(REPLICA, &out)
					.stdin(std::process::Stdio::null())
					.stdout(log.try_clone().expect("clone a replica log"))
					.stderr(log);
				config.apply(&mut child);
				let child = child
					.spawn()
					.unwrap_or_else(|err| panic!("start {}: {err}", exe.display()));
				(out, child)
			})
			.collect();
		let replicas: Vec<(PathBuf, std::process::ExitStatus)> = replicas
			.into_iter()
			.map(|(out, mut child)| {
				let status = child.wait().expect("wait for a replica");
				(out, status)
			})
			.collect();

		let [(a, status), (b, other)] = &replicas[..] else {
			unreachable!("two replicas")
		};
		if let Some(difference) = diverge(a, b, [status.success(), other.success()]) {
			panic!(
				"kio::clock::sim::Replay: two fresh-process runs of one case diverged {difference}; their logs and \
				 traces are in {}; replay one with\n{command}",
				dir.display()
			);
		}
		if !status.success() {
			let log = a.join("log");
			let text = std::fs::read_to_string(&log).unwrap_or_default();
			let lines: Vec<&str> = text.lines().collect();
			let tail = lines[lines.len().saturating_sub(LOG_TAIL)..].join("\n");
			panic!(
				"kio::clock::sim::Replay: the case failed ({status}) the same way in both fresh-process runs; replay it \
				 with\n{command}\nits log ({}) ends:\n{tail}",
				log.display()
			);
		}
		let output = a.join("output.json");
		assert!(
			output.exists(),
			"kio::clock::sim::Replay: the case process exited without running the case: is `{}` this test's exact \
			 name, and does the test make its Replay before anything that could exit?",
			self.test
		);
		let output = read(&output);
		let output = serde_json::from_slice(&output).unwrap_or_else(|err| {
			panic!(
				"kio::clock::sim::Replay: read the case's output from {}: {err}",
				a.display()
			)
		});
		// Kept on failure, so the printed command can read the case.
		let _ = std::fs::remove_dir_all(&dir);
		output
	}
}

impl<I, O> fmt::Debug for Replay<I, O> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Replay").field("test", &self.test).finish()
	}
}

/// Run the case in `path` on a fresh thread seeded from `KIO_SIM_SEED`, write its trace
/// and output to `KIO_SIM_REPLICA` when that is set, and exit.
fn run_case<I, O, C, F>(path: &Path, location: &'static Location<'static>, case: C) -> !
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
			let input: I = serde_json::from_slice(&json).expect("deserialize a kio::clock::sim::Replay case");
			let trace = replica.as_ref().map(|dir| Arc::new(Trace::create(&dir.join("trace"))));
			let future = case(input);
			let output = super::enter(seed, None, config, trace, future);
			if let Some(dir) = &replica {
				let output = serde_json::to_vec(&output).expect("serialize a kio::clock::sim::Replay output");
				write(&dir.join("output.json"), &output);
			}
		})
		.expect("spawn a case thread")
		.join();
	// Exits rather than unwinding into the test, whose `should_panic` would pass a failed
	// case. The panic hook already printed the panic.
	match ran {
		Ok(()) => std::process::exit(0),
		Err(_) => {
			eprintln!("kio::clock::sim::Replay: the case made at {location} panicked");
			std::process::exit(101)
		}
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
	let output = |dir: &Path| std::fs::read(dir.join("output.json")).ok();
	if output(a) != output(b) {
		return Some("in the case's output".to_string());
	}
	None
}

fn outcome(success: bool) -> &'static str {
	match success {
		true => "passed",
		false => "failed",
	}
}

fn read(path: &Path) -> Vec<u8> {
	std::fs::read(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn write(path: &Path, contents: &[u8]) {
	std::fs::write(path, contents).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
}
