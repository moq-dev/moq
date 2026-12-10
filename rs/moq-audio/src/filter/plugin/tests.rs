//! A chain against the real `moq-audio-plugin-host` binary and the `test_plugins` example.
//!
//! A block's deadline counts the source's audio, not the wall clock, so each
//! test paces the host by its answers: a test that waits for them sees every
//! block filtered however slowly the host is scheduled, and one that does not
//! wait sees the deadline pass at once.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Mutex;
use std::time::Duration;

use super::super::{Chain, Filter, Reporter, Runner, Status};
use super::{Host, Link, Phase, Plugin, PluginStage, Process, Standard, answer_block};
use crate::Error;
use crate::Layout;
use crate::encode::Input;
use moq_net::clock::Instant;

const RATE: u32 = 48_000;
const BLOCK: usize = 480;
const CHANNELS: usize = 2;
/// How long a host gets to load before a test gives up.
const LOAD: Duration = Duration::from_secs(10);

/// The host binary, which cargo builds beside the test binaries' `deps` directory.
fn host() -> Host {
	let exe = std::env::current_exe().expect("the test binary's path");
	let dir = exe.parent().and_then(Path::parent).expect("a target directory");
	let program = dir.join(format!("moq-audio-plugin-host{}", std::env::consts::EXE_SUFFIX));
	assert!(
		program.exists(),
		"{} is missing: build it with `cargo build -p moq-audio --features plugin-host --bins`",
		program.display()
	);
	Host::new(program)
}

/// The test plugin library under the extension `standard` loads it by.
fn library(standard: Standard) -> PathBuf {
	let library = super::host::test_plugins();
	let extension = match standard {
		Standard::Clap => "clap",
		Standard::Vst3 => "vst3",
	};
	let path = library.with_file_name(format!("test_plugins.{extension}"));
	if !path.exists() {
		// Concurrent tests may race to make the same link; any of them winning is fine.
		#[cfg(unix)]
		let linked = std::os::unix::fs::symlink(&library, &path);
		#[cfg(not(unix))]
		let linked = std::fs::hard_link(&library, &path);
		if let Err(error) = linked
			&& !path.exists()
		{
			panic!("linking {}: {error}", path.display());
		}
	}
	path
}

fn plugin(standard: Standard, id: Option<&str>) -> Plugin {
	let mut plugin = Plugin::new(library(standard));
	plugin.id = id.map(str::to_owned);
	plugin.host = host();
	plugin
}

fn chain(plugin: Plugin) -> Chain {
	let chain = Chain::default();
	chain.set(vec![Filter::Plugin(plugin)]).unwrap();
	chain
}

/// Wait until the plugin's status satisfies `done`, failing the test after [`LOAD`].
async fn status(chain: &mut Chain, done: impl Fn(&Status) -> bool) -> Status {
	let wait = async {
		let mut current = chain.status();
		while !done(&current[0]) {
			current = chain.changed().await;
		}
		current.swap_remove(0)
	};
	kio::clock::timeout(LOAD, wait)
		.await
		.unwrap_or_else(|_| panic!("the plugin never got there: {:?}", chain.status()))
}

/// A block whose samples count up from `start`, so every block differs.
fn block(start: usize) -> Vec<f32> {
	(0..BLOCK * CHANNELS)
		.map(|index| ((start + index) % 1000) as f32 / 1000.0)
		.collect()
}

/// Feed `count` blocks, and return what came out.
///
/// With `answered`, the host answers each block before the next arrives, as a
/// host keeping up with its source does. Without, the blocks arrive faster
/// than any host answers. A chain that waited on a hung host would never get
/// through these.
fn feed(runner: &mut Runner, count: usize, answered: bool) -> (Vec<f32>, Vec<f32>) {
	let mut input = Vec::new();
	let mut output = Vec::new();
	for index in 0..count {
		let block = block(index * BLOCK * CHANNELS);
		output.extend_from_slice(runner.process(&block, Instant::now()).data);
		input.extend(block);
		if answered {
			settle(runner);
		}
	}
	(input, output)
}

/// Wait until the host has answered every block the plugin sent it.
fn settle(runner: &mut Runner) {
	let stage: &mut dyn std::any::Any = &mut *runner.stages[0];
	let stage = stage.downcast_mut::<PluginStage>().expect("a plugin stage");
	let Phase::Running { io, .. } = &stage.phase else {
		panic!("the plugin stopped: {:?}", stage.link.status.lock().unwrap());
	};
	while stage.pending.iter().any(|chunk| chunk.seq.is_some() && chunk.wet.is_none()) {
		let answer = io.responses.recv_timeout(LOAD).expect("the host answers");
		answer_block(&mut stage.pending, answer).unwrap();
	}
}

/// Split the output into the blocks that went in, delayed by `delay` frames,
/// and say which came out filtered (halved) and which unfiltered.
fn classify(input: &[f32], output: &[f32], delay: usize) -> Vec<bool> {
	classify_from(input, output, delay, BLOCK)
}

/// [`classify`], with the first block `first` frames long: a plugin's own
/// delay moves its blocks' edges against the source's.
fn classify_from(input: &[f32], output: &[f32], delay: usize, first: usize) -> Vec<bool> {
	let delay = delay * CHANNELS;
	assert!(output[..delay].iter().all(|sample| *sample == 0.0));
	let (head, rest) = output[delay..].split_at(first * CHANNELS);
	let (dry_head, dry_rest) = input.split_at(first * CHANNELS);
	std::iter::once((head, dry_head))
		.chain(rest.chunks(BLOCK * CHANNELS).zip(dry_rest.chunks(BLOCK * CHANNELS)))
		.map(|(out, dry)| {
			let halved = out.iter().zip(dry).all(|(out, dry)| *out == dry * 0.5);
			let unfiltered = out.iter().zip(dry).all(|(out, dry)| out == dry);
			assert!(halved || unfiltered, "a block was spliced from both");
			halved && !unfiltered
		})
		.collect()
}

async fn halves(standard: Standard, id: &str) {
	let mut chain = chain(plugin(standard, Some(id)));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let (input, output) = feed(&mut runner, 100, true);
	let filtered = classify(&input, &output, 960);
	assert!(filtered.iter().all(|hit| *hit), "{filtered:?}");
	assert_eq!(chain.status(), vec![Status::Running]);
}

#[tokio::test]
async fn a_clap_plugin_filters_the_source() {
	kio::clock::host_time();
	halves(Standard::Clap, "dev.moq.test.half").await;
}

#[tokio::test]
async fn a_vst3_plugin_filters_the_source() {
	kio::clock::host_time();
	halves(Standard::Vst3, "6D6F714148616C6650726F6300000001").await;
}

/// A plugin that delays its own output, and prints to stdout while it runs,
/// lines up with the source, filtered or not, and its delay moves the timestamps.
#[tokio::test]
async fn a_plugin_delay_is_followed() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.delay")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let (input, output) = feed(&mut runner, 100, true);
	// `DELAY` in `examples/test_plugins/clap.rs`. The first shifted block skips that much.
	let delay = 240;
	let filtered = classify_from(&input, &output, 960, BLOCK - delay);
	assert!(filtered.iter().all(|hit| *hit), "{filtered:?}");
	assert_eq!(chain.status(), vec![Status::Running]);

	let captured = Instant::now();
	let next = block(0);
	let processed = runner.process(&next, captured);
	let latency = Duration::from_secs_f64((960 + delay) as f64 / f64::from(RATE));
	assert_eq!(processed.captured, captured.saturating_sub(latency));
}

/// A plugin that never finishes loading fails once the source has run past the limit.
#[tokio::test]
async fn a_plugin_stuck_loading_is_reported() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.stall")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	// The limit counts the source's audio, so this needs no real-time wait.
	let blocks = super::LOAD.as_millis() as usize / 10 + 1;
	for index in 0..blocks {
		runner.process(&block(index), Instant::now());
	}
	// Reported once the host is reaped.
	let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	assert!(
		matches!(&failed, Status::Failed(message) if message.contains("load")),
		"{failed:?}"
	);
}

#[tokio::test]
async fn a_hung_plugin_is_bypassed_and_reported() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.hang")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let (input, output) = feed(&mut runner, 20, false);
	assert!(classify(&input, &output, 960).iter().all(|hit| !hit));
	let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	assert!(
		matches!(&failed, Status::Failed(message) if message.contains("deadline")),
		"{failed:?}"
	);
}

#[tokio::test]
async fn a_crashed_plugin_is_bypassed_and_reported() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.crash")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	// The plugin crashes on the first block. No block falls due before it is
	// reported, so the report is the crash's, however slowly the host dies.
	let (mut input, mut output) = feed(&mut runner, 1, false);
	let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	assert!(
		matches!(&failed, Status::Failed(message) if message.contains("exited")),
		"{failed:?}"
	);
	let (more, out) = feed(&mut runner, 20, false);
	input.extend(more);
	output.extend(out);
	assert!(classify(&input, &output, 960).iter().all(|hit| !hit));
	assert_eq!(chain.status(), vec![failed]);
}

/// A host that ended on its own is reported as exited, even when the stage
/// gave up on it first: a crashing host misses blocks while the system writes
/// its core dump, and the stage's kill only finds it dead.
#[cfg(unix)]
#[test]
fn a_host_dead_before_its_kill_is_reported_as_exited() {
	let chain = chain(plugin(Standard::Clap, None));
	let link = Link {
		reporter: Mutex::new(Reporter {
			shared: chain.shared.clone(),
			generation: 1,
			index: 0,
		}),
		process: Mutex::new(Process::Gone),
		status: Mutex::new(Status::Running),
		latency: AtomicU32::new(0),
		retired: AtomicBool::new(false),
	};
	let mut child = Command::new("sh")
		.args(["-c", "exit 3"])
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let mut stdout = child.stdout.take().unwrap();
	// The pipe closes as the host exits, after its exit status is set.
	stdout.read_to_end(&mut Vec::new()).unwrap();
	*link.process.lock().unwrap() = Process::Live(child);

	link.fail(Error::Plugin("the plugin kept missing its deadline".into()));
	// Nothing is reported until the reader reaps the host and sees how it ended.
	assert_eq!(*link.status.lock().unwrap(), Status::Running);
	link.read(stdout, std::sync::mpsc::sync_channel(1).0);
	let failed = chain.status().swap_remove(0);
	assert!(
		matches!(&failed, Status::Failed(message) if message.contains("exited")),
		"{failed:?}"
	);
}

#[tokio::test]
async fn a_plugin_that_cannot_load_is_reported() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.missing")));
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	assert!(
		matches!(&failed, Status::Failed(message) if message.contains("dev.moq.test.half")),
		"the failure lists what the file offers: {failed:?}"
	);

	// No host at all fails at once, without a process to wait for.
	let mut missing = plugin(Standard::Clap, None);
	missing.host = Host::new("/nonexistent/moq-audio-plugin-host");
	let chain = self::chain(missing);
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert!(matches!(&chain.status()[0], Status::Failed(message) if message.contains("starting")));

	// Neither standard's extension.
	let mut unknown = plugin(Standard::Clap, None);
	unknown.path = unknown.path.with_extension("so");
	let chain = self::chain(unknown);
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	let Status::Failed(message) = &chain.status()[0] else {
		panic!("an unknown extension loads nothing");
	};
	assert!(message.contains("neither a .clap nor a .vst3"), "{message}");
}

#[tokio::test]
async fn the_same_plugin_keeps_its_host_across_settings() {
	kio::clock::host_time();
	let half = plugin(Standard::Clap, Some("dev.moq.test.half"));
	let mut chain = chain(half.clone());
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	// Adding a filter after it keeps the running host, which reports into the new list.
	chain
		.set(vec![Filter::Plugin(half), Filter::Gate(crate::filter::Gate::default())])
		.unwrap();
	runner.process(&block(0), Instant::now());
	assert_eq!(chain.status(), vec![Status::Running, Status::Running]);
}
