//! A chain against the real `moq-audio-plugin-host` binary and the `test_plugins` example.
//!
//! A block's deadline counts the source's audio, not the wall clock, so each
//! test paces the host by its answers: a test that waits for them sees every
//! block filtered however slowly the host is scheduled, and one that does not
//! wait sees the deadline pass at once.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender};
use std::task::Poll;
use std::time::Duration;

use super::super::{Chain, Filter, Runner, Status};
use super::{Answer, Editor, Host, Phase, Plugin, PluginStage, QUEUE, Standard, State};
use crate::Layout;
use crate::encode::Input;
use moq_net::clock::Instant;

const RATE: u32 = 48_000;
const BLOCK: usize = 480;
const CHANNELS: usize = 2;
/// How long a host gets to load before a test gives up.
const LOAD: Duration = Duration::from_secs(10);
/// The VST3 test processor's class id.
const VST3_HALF: &str = "6D6F714148616C6650726F6300000001";
/// The gain the test plugins' editors set, `EDITED` in `examples/test_plugins/clap.rs`.
const EDITED: f32 = 0.25;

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
	// Named for this build: a Windows hard link keeps the library it was made
	// from after cargo rebuilds it, and would load a stale test plugin.
	let built = std::fs::metadata(&library).expect("the test plugin library");
	let stamp = built
		.modified()
		.ok()
		.and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
		.unwrap_or_default()
		.as_nanos();
	let path = library.with_file_name(format!("test_plugins-{stamp}-{}.{extension}", built.len()));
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

/// Wait until the first filter's status satisfies `done`, failing the test after [`LOAD`].
async fn status(chain: &mut Chain, done: impl Fn(&Status) -> bool) -> Status {
	statuses(chain, |current| done(&current[0])).await.swap_remove(0)
}

/// Wait until every filter's status satisfies `done`, failing the test after [`LOAD`].
async fn statuses(chain: &mut Chain, done: impl Fn(&[Status]) -> bool) -> Vec<Status> {
	let wait = async {
		let mut current = chain.status();
		while !done(&current) {
			current = chain.changed().await;
		}
		current
	};
	kio::clock::timeout(LOAD, wait)
		.await
		.unwrap_or_else(|_| panic!("the plugins never got there: {:?}", chain.status()))
}

/// The settings of the plugin at `index`, failing the test after [`LOAD`].
async fn state(chain: &Chain, index: usize) -> Result<State, crate::Error> {
	kio::clock::timeout(LOAD, chain.state(index))
		.await
		.expect("the plugin host answers")
}

/// The editor of the plugin at `index`, failing the test after [`LOAD`].
async fn open(chain: &Chain, index: usize) -> Result<Editor, crate::Error> {
	kio::clock::timeout(LOAD, chain.editor(index))
		.await
		.expect("the plugin host answers")
}

/// Poll `future` once, as a caller that gives up on it at once does.
fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
	future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
}

/// Fail unless [`Chain::changed`] would wait: nothing changed status since it last returned.
async fn unchanged(chain: &mut Chain) {
	tokio::select! {
		biased;
		status = chain.changed() => panic!("the status changed: {status:?}"),
		() = std::future::ready(()) => {}
	}
}

/// The settings that set a test plugin's gain.
fn gain(standard: Standard, gain: f32) -> State {
	let gain = gain.to_le_bytes();
	match standard {
		Standard::Clap => State::clap(&gain),
		Standard::Vst3 => State::vst3(&gain, b"moqc"),
	}
	.unwrap()
}

/// A block whose samples count up from `start`, so every block differs.
fn block(start: usize) -> Vec<f32> {
	(0..BLOCK * CHANNELS)
		.map(|index| ((start + index) % 1000) as f32 / 1000.0)
		.collect()
}

/// Feed the blocks numbered `blocks`, and return what came out.
///
/// With `answered`, the host answers each block before the next arrives, as a
/// host keeping up with its source does. Without, the blocks arrive faster
/// than any host answers. A chain that waited on a hung host would never get
/// through these.
fn feed(runner: &mut Runner, blocks: std::ops::Range<usize>, answered: bool) -> (Vec<f32>, Vec<f32>) {
	let pace = answered.then(|| Pace::new(runner));
	let mut input = Vec::new();
	let mut output = Vec::new();
	for index in blocks {
		let block = block(index * BLOCK * CHANNELS);
		output.extend_from_slice(runner.process(&block, Instant::now()).data);
		input.extend(block);
		if let Some(pace) = &pace {
			pace.answer(runner);
		}
	}
	(input, output)
}

/// The plugin stage running a chain's first filter.
fn stage(runner: &mut Runner) -> &mut PluginStage {
	let stage: &mut dyn std::any::Any = &mut *runner.stages[0];
	stage.downcast_mut::<PluginStage>().expect("a plugin stage")
}

/// Stands between the host's answers and the stage, so each answer reaches
/// the stage before the next block, which then takes it as it always does.
struct Pace {
	host: Receiver<Answer>,
	stage: SyncSender<Answer>,
}

impl Pace {
	fn new(runner: &mut Runner) -> Self {
		let (Phase::Loading { io, .. } | Phase::Running { io, .. }) = &mut stage(runner).phase else {
			panic!("the plugin has no host");
		};
		let (stage, responses) = std::sync::mpsc::sync_channel(QUEUE);
		let host = std::mem::replace(&mut io.responses, responses);
		Self { host, stage }
	}

	/// Wait for the host's answer to the block the stage just sent, if it sent one.
	fn answer(&self, runner: &mut Runner) {
		if stage(runner).pending.back().and_then(|chunk| chunk.seq).is_none() {
			return;
		}
		// A host that died ends its reader, which closes this channel.
		let answer = self.host.recv().expect("the host answers");
		self.stage.send(answer).unwrap();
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
	classify_gain(input, output, delay, first, 0.5)
}

/// [`classify_from`], for a plugin scaling by `gain`.
fn classify_gain(input: &[f32], output: &[f32], delay: usize, first: usize, gain: f32) -> Vec<bool> {
	let delay = delay * CHANNELS;
	assert!(output[..delay].iter().all(|sample| *sample == 0.0));
	let (head, rest) = output[delay..].split_at(first * CHANNELS);
	let (dry_head, dry_rest) = input.split_at(first * CHANNELS);
	std::iter::once((head, dry_head))
		.chain(rest.chunks(BLOCK * CHANNELS).zip(dry_rest.chunks(BLOCK * CHANNELS)))
		.map(|(out, dry)| {
			let halved = out.iter().zip(dry).all(|(out, dry)| *out == dry * gain);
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
	let (input, output) = feed(&mut runner, 0..100, true);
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
	halves(Standard::Vst3, VST3_HALF).await;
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
	let (input, output) = feed(&mut runner, 0..100, true);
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
	let chain = chain(plugin(Standard::Clap, Some("dev.moq.test.stall")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	// The limit counts the source's audio, so this needs no real-time wait.
	let blocks = super::LOAD.as_millis() as usize / 10 + 1;
	for index in 0..blocks {
		runner.process(&block(index), Instant::now());
	}
	let Status::Failed(message) = &chain.status()[0] else {
		panic!("still {:?}", chain.status());
	};
	assert!(message.contains("load"), "{message}");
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
	let (input, output) = feed(&mut runner, 0..20, false);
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
	let (mut input, mut output) = feed(&mut runner, 0..1, false);
	let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	#[cfg(unix)]
	assert_eq!(
		failed,
		Status::Failed("audio plugin: the plugin crashed (SIGABRT)".into())
	);
	#[cfg(not(unix))]
	assert!(
		matches!(&failed, Status::Failed(message) if message.contains("exited")),
		"{failed:?}"
	);
	let (more, out) = feed(&mut runner, 1..21, false);
	input.extend(more);
	output.extend(out);
	assert!(classify(&input, &output, 960).iter().all(|hit| !hit));
	assert_eq!(chain.status(), vec![failed]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_crash_beats_the_deadline_while_the_host_pipe_stays_open() {
	kio::clock::host_time();
	let mut crash = plugin(Standard::Clap, Some("dev.moq.test.crash"));
	// Simulate a slow core dump. Keep stdout open on fd 3 and drain further
	// requests until the chain stops the host. Only a report can reach the reader.
	crash.host = Host {
		program: "sh".into(),
		args: vec![
			"-c".into(),
			r#""$0"; exec cat 3>&1 >/dev/null"#.into(),
			crash.host.program.into(),
		],
	};
	let mut chain = chain(crash);
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);

	// Advance past the 20 ms deadline, giving the reader a turn before the
	// fifth consecutive miss would stop the stage, regardless of scheduling.
	feed(&mut runner, 0..6, false);
	let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	feed(&mut runner, 6..21, false);
	assert_eq!(
		failed,
		Status::Failed("audio plugin: the plugin crashed (SIGABRT)".into())
	);
	assert_eq!(chain.status(), vec![failed]);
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

/// Feed a fresh runner, and check that every block came out scaled by `gain`.
fn scales(runner: &mut Runner, gain: f32) {
	let (input, output) = feed(runner, 0..20, true);
	let filtered = classify_gain(&input, &output, 960, BLOCK, gain);
	assert!(filtered.iter().all(|hit| *hit), "{filtered:?}");
}

/// A plugin's settings come out of a running chain and load into a new one.
async fn keeps_its_settings(standard: Standard, id: &str) {
	let mut chain = chain(plugin(standard, Some(id)));
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	assert_eq!(state(&chain, 0).await.unwrap(), gain(standard, 0.5));

	let mut tuned = plugin(standard, Some(id));
	tuned.initial_state = Some(gain(standard, 0.25));
	let mut chain = self::chain(tuned);
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	assert_eq!(state(&chain, 0).await.unwrap(), gain(standard, 0.25));
	scales(&mut runner, 0.25);

	// The settings survive the application's own storage.
	let blob = state(&chain, 0).await.unwrap().as_bytes().to_vec();
	assert_eq!(State::from_bytes(blob).unwrap(), gain(standard, 0.25));
}

#[tokio::test]
async fn a_clap_plugin_keeps_its_settings() {
	kio::clock::host_time();
	keeps_its_settings(Standard::Clap, "dev.moq.test.half").await;
}

#[tokio::test]
async fn a_vst3_plugin_keeps_its_settings() {
	kio::clock::host_time();
	keeps_its_settings(Standard::Vst3, VST3_HALF).await;
}

/// Settings the plugin refuses, or of the other standard, fail the plugin, which passes audio through.
#[tokio::test]
async fn refused_settings_fail_the_plugin() {
	kio::clock::host_time();
	let refused = [
		(
			Standard::Clap,
			"dev.moq.test.half",
			gain(Standard::Clap, 2.0),
			"refused",
		),
		(
			Standard::Vst3,
			VST3_HALF,
			State::vst3(&0.25f32.to_le_bytes(), b"junk").unwrap(),
			"refused",
		),
		(Standard::Vst3, VST3_HALF, gain(Standard::Clap, 0.25), "cannot load"),
		(
			Standard::Clap,
			"dev.moq.test.half",
			gain(Standard::Vst3, 0.25),
			"cannot load",
		),
	];
	for (standard, id, blob, reason) in refused {
		let mut tuned = plugin(standard, Some(id));
		tuned.initial_state = Some(blob);
		let mut chain = chain(tuned);
		let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
		let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
		assert!(
			matches!(&failed, Status::Failed(message) if message.contains(reason)),
			"{failed:?}"
		);
		let error = state(&chain, 0).await.unwrap_err().to_string();
		assert!(error.contains(reason), "{error}");
		assert!(open(&chain, 0).await.is_err());
		let (input, output) = feed(&mut runner, 0..20, false);
		assert!(classify(&input, &output, 960).iter().all(|hit| !hit));
	}
}

#[tokio::test]
async fn settings_need_a_running_plugin() {
	kio::clock::host_time();
	let half = plugin(Standard::Clap, Some("dev.moq.test.half"));
	let mut chain = chain(half.clone());

	// Nothing runs a chain that no source has attached.
	let error = state(&chain, 0).await.unwrap_err().to_string();
	assert!(error.contains("not attached"), "{error}");
	assert!(open(&chain, 0).await.is_err());
	let error = state(&chain, 1).await.unwrap_err().to_string();
	assert!(error.contains("1 filters"), "{error}");

	// A filter that is no plugin has neither.
	chain
		.set(vec![Filter::Gate(crate::filter::Gate::default()), Filter::Plugin(half)])
		.unwrap();
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	let error = state(&chain, 0).await.unwrap_err().to_string();
	assert!(error.contains("not a plugin"), "{error}");
	assert!(open(&chain, 0).await.is_err());
	statuses(&mut chain, |status| status[1] == Status::Running).await;
	assert_eq!(state(&chain, 1).await.unwrap(), gain(Standard::Clap, 0.5));

	// A plugin that keeps no settings, and has no editor.
	let mut chain = self::chain(plugin(Standard::Clap, Some("dev.moq.test.delay")));
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let error = state(&chain, 0).await.unwrap_err().to_string();
	assert!(error.contains("keeps no settings"), "{error}");
	// Only the host knows, so the editor fails once it has asked, and holds
	// no window: asking again gets the same answer.
	for _ in 0..2 {
		let error = open(&chain, 0).await.unwrap_err().to_string();
		assert!(error.contains("no editor"), "{error}");
	}
	// A plugin without an editor runs on regardless.
	unchanged(&mut chain).await;
}

/// An editor asked for as its host dies fails, and no later one opens.
#[tokio::test]
async fn an_editor_asked_for_as_its_host_dies_fails() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.crash")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	// The plugin crashes on this block, while the editor's request is on its way.
	runner.process(&block(0), Instant::now());
	assert!(open(&chain, 0).await.is_err());
	status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	assert!(open(&chain, 0).await.is_err());
}

/// An editor its host has yet to open holds the plugin's one window until
/// it is given up on, and fails once the chain replaces the plugin first.
#[tokio::test]
async fn an_opening_editor_holds_the_window_until_it_goes() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.hang")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	// The plugin never finishes showing its editor, so the host never answers.
	let mut first = Box::pin(chain.editor(0));
	assert!(poll_once(first.as_mut()).is_pending());
	let error = open(&chain, 0).await.unwrap_err().to_string();
	assert!(error.contains("already open"), "{error}");

	// Given up on, the request gives the window back.
	drop(first);
	let mut second = Box::pin(chain.editor(0));
	assert!(poll_once(second.as_mut()).is_pending());

	chain.set(vec![Filter::Gate(crate::filter::Gate::default())]).unwrap();
	runner.process(&block(0), Instant::now());
	let error = kio::clock::timeout(LOAD, second)
		.await
		.expect("the request ends with its plugin")
		.unwrap_err()
		.to_string();
	assert!(error.contains("stopped"), "{error}");
}

/// An editor's edits reach the plugin's audio and its settings, which load into a new chain.
async fn edits(standard: Standard, id: &str) {
	let mut chain = chain(plugin(standard, Some(id)));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let edited = gain(standard, EDITED);
	{
		let editor = open(&chain, 0).await.unwrap();
		let error = open(&chain, 0).await.unwrap_err().to_string();
		assert!(error.contains("already open"), "{error}");
		// Asked once the editor opened, so the answer has its edit.
		assert_eq!(state(&chain, 0).await.unwrap(), edited);
		scales(&mut runner, EDITED);
		drop(editor);
	}

	// The window closed with its handle, so another may open.
	let editor = open(&chain, 0).await.unwrap();
	drop(editor);
	// As may one after a request given up on before its host answered.
	let mut given_up = Box::pin(chain.editor(0));
	let _ = poll_once(given_up.as_mut());
	drop(given_up);
	drop(open(&chain, 0).await.unwrap());
	assert_eq!(state(&chain, 0).await.unwrap(), edited);
	// Neither the editor nor reading its settings changed the plugin's status.
	unchanged(&mut chain).await;

	let mut tuned = plugin(standard, Some(id));
	tuned.initial_state = Some(edited);
	let mut chain = self::chain(tuned);
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	scales(&mut runner, EDITED);
}

/// The plugin's editor floats in a window of its own, which the test plugin
/// never actually opens, so this needs no display.
#[tokio::test]
async fn a_floating_clap_editor_tunes_the_plugin() {
	kio::clock::host_time();
	edits(Standard::Clap, "dev.moq.test.half").await;
}

/// The plugin's editor embeds in the host's own window.
#[tokio::test]
#[ignore = "opens a window, which needs a display; run by just rs plugin-editors"]
async fn an_embedded_clap_editor_tunes_the_plugin() {
	kio::clock::host_time();
	edits(Standard::Clap, "dev.moq.test.embed").await;
}

/// The plugin's view attaches to the host's own window.
#[tokio::test]
#[ignore = "opens a window, which needs a display; run by just rs plugin-editors"]
async fn a_vst3_editor_tunes_the_plugin() {
	kio::clock::host_time();
	edits(Standard::Vst3, VST3_HALF).await;
}

/// A plugin that closes its own editor has its final settings in place before the close lands.
#[tokio::test]
async fn a_closed_editor_leaves_its_final_settings() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.close")));
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	// The plugin closes its editor as it shows, which lands once the editor has opened.
	let editor = open(&chain, 0).await.unwrap();
	kio::clock::timeout(LOAD, editor.closed())
		.await
		.expect("the plugin closes its editor")
		.unwrap();
	assert_eq!(state(&chain, 0).await.unwrap(), gain(Standard::Clap, EDITED));
	// A closed editor's handle no longer holds the plugin's one window.
	let _again = open(&chain, 0).await.unwrap();
}

/// An editor that crashes takes down its own plugin's host, and nothing else.
#[tokio::test]
async fn a_crashing_editor_costs_only_its_plugin() {
	kio::clock::host_time();
	let mut chain = Chain::default();
	chain
		.set(vec![
			Filter::Plugin(plugin(Standard::Clap, Some("dev.moq.test.crash"))),
			Filter::Plugin(plugin(Standard::Clap, Some("dev.moq.test.half"))),
		])
		.unwrap();
	let _runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	statuses(&mut chain, |status| {
		status.iter().all(|status| *status == Status::Running)
	})
	.await;

	// The editor crashes as it shows, before its host answers.
	let error = open(&chain, 0).await.unwrap_err().to_string();
	assert!(error.contains("crashed") || error.contains("exited"), "{error}");
	let status = chain.status();
	assert!(matches!(&status[0], Status::Failed(_)), "{status:?}");
	assert_eq!(status[1], Status::Running);
	assert!(state(&chain, 0).await.is_err());
	assert_eq!(state(&chain, 1).await.unwrap(), gain(Standard::Clap, 0.5));
}

/// A chain that replaces a plugin closes its editor, as does the source going away.
#[tokio::test]
async fn replacing_a_plugin_closes_its_editor() {
	kio::clock::host_time();
	let half = plugin(Standard::Clap, Some("dev.moq.test.half"));
	let mut chain = chain(half.clone());
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let editor = open(&chain, 0).await.unwrap();
	chain.set(vec![Filter::Gate(crate::filter::Gate::default())]).unwrap();
	// The source picks up the new filters with its next block.
	runner.process(&block(0), Instant::now());
	kio::clock::timeout(LOAD, editor.closed())
		.await
		.expect("the editor closes with its plugin")
		.unwrap();

	chain.set(vec![Filter::Plugin(half)]).unwrap();
	runner.process(&block(0), Instant::now());
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let editor = open(&chain, 0).await.unwrap();
	drop(runner);
	kio::clock::timeout(LOAD, editor.closed())
		.await
		.expect("the editor closes with its source")
		.unwrap();
}

/// A state far larger than one part comes back whole, while the plugin keeps
/// answering every block.
#[tokio::test]
async fn a_large_state_comes_back_whole_beside_the_audio() {
	kio::clock::host_time();
	// A gain, then padding the test plugin keeps: 48 parts and change.
	let mut bytes = EDITED.to_le_bytes().to_vec();
	bytes.extend((0..3 << 20).map(|index: usize| (index % 251) as u8));
	let large = State::clap(&bytes).unwrap();
	let mut tuned = plugin(Standard::Clap, Some("dev.moq.test.half"));
	tuned.initial_state = Some(large.clone());
	let mut chain = chain(tuned);
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);

	let reader = chain.clone();
	let read = tokio::spawn(async move { reader.state(0).await });
	// The read asks the host before the blocks go out.
	tokio::task::yield_now().await;
	scales(&mut runner, EDITED);
	let read = kio::clock::timeout(LOAD, read)
		.await
		.expect("the plugin host answers")
		.unwrap();
	assert!(read.unwrap() == large, "the state came back different");
}

/// A source that pauses while more than [`QUEUE`] of its blocks are answered
/// and not yet taken holds up no read or editor behind them.
#[tokio::test]
async fn a_paused_source_holds_up_no_other_answer() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.half")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	// The stage never takes these answers, as a source that stops calling
	// with blocks still answered does.
	let _held = Pace::new(&mut runner);
	// Short enough that all of them fit in the plugin's delay, so none goes
	// out, filtered or not, and none counts as a miss.
	let short = vec![0.5; 48 * CHANNELS];
	for _ in 0..=QUEUE {
		runner.process(&short, Instant::now());
	}
	assert_eq!(state(&chain, 0).await.unwrap(), gain(Standard::Clap, 0.5));
	drop(open(&chain, 0).await.unwrap());
	assert_eq!(chain.status(), vec![Status::Running]);
}

/// A read its host has not answered fails once the chain replaces the plugin.
#[tokio::test]
async fn a_waiting_read_fails_when_its_plugin_goes() {
	kio::clock::host_time();
	let mut chain = chain(plugin(Standard::Clap, Some("dev.moq.test.hang")));
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	// The plugin never finishes this block, so the read waits on it for good.
	runner.process(&block(0), Instant::now());
	let reader = chain.clone();
	let read = tokio::spawn(async move { reader.state(0).await });
	tokio::task::yield_now().await;

	chain.set(vec![Filter::Gate(crate::filter::Gate::default())]).unwrap();
	runner.process(&block(1), Instant::now());
	let read = kio::clock::timeout(LOAD, read)
		.await
		.expect("the read ends with its plugin")
		.unwrap();
	let error = read.unwrap_err().to_string();
	assert!(error.contains("stopped"), "{error}");
}

/// Setting the chain again with any initial state leaves a running plugin's
/// host, editor, and tuning alone, so writing back an older read loses nothing.
#[tokio::test]
async fn a_running_plugin_keeps_its_tuning_when_set_again() {
	kio::clock::host_time();
	let half = plugin(Standard::Clap, Some("dev.moq.test.half"));
	let mut chain = chain(half.clone());
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let host = stage(&mut runner).link.clone();
	let editor = open(&chain, 0).await.unwrap();
	let fresh = state(&chain, 0).await.unwrap();
	assert_eq!(fresh, gain(Standard::Clap, EDITED));

	for written in [fresh.clone(), gain(Standard::Clap, 0.5)] {
		let mut tuned = half.clone();
		tuned.initial_state = Some(written);
		chain.set(vec![Filter::Plugin(tuned)]).unwrap();
		assert!(!runner.refresh(), "the plugin lost audio");
		assert!(Arc::ptr_eq(&stage(&mut runner).link, &host), "the plugin restarted");
		assert_eq!(state(&chain, 0).await.unwrap(), fresh);
	}
	// Sets the source has yet to pick up keep what the first of them found.
	for written in [gain(Standard::Clap, 0.5), fresh.clone()] {
		let mut tuned = half.clone();
		tuned.initial_state = Some(written);
		chain.set(vec![Filter::Plugin(tuned)]).unwrap();
	}
	assert!(!runner.refresh(), "the plugin lost audio");
	assert!(Arc::ptr_eq(&stage(&mut runner).link, &host), "the plugin restarted");
	// Taken out and put back before the source picks either up, through no
	// filters or another one, it is still the plugin that was running.
	for between in [vec![], vec![Filter::Gate(crate::filter::Gate::default())]] {
		chain.set(between).unwrap();
		let mut tuned = half.clone();
		tuned.initial_state = Some(gain(Standard::Clap, 0.5));
		chain.set(vec![Filter::Plugin(tuned)]).unwrap();
		assert!(!runner.refresh(), "the plugin lost audio");
		assert!(Arc::ptr_eq(&stage(&mut runner).link, &host), "the plugin restarted");
	}
	assert_eq!(state(&chain, 0).await.unwrap(), fresh);
	assert_eq!(chain.status(), vec![Status::Running]);
	tokio::select! {
		biased;
		closed = editor.closed() => panic!("the editor closed: {closed:?}"),
		() = std::future::ready(()) => {}
	}
	scales(&mut runner, EDITED);
}

/// Before the source picks up a set, a running plugin it keeps answers for
/// its settings and opens its editor, so an unrelated change never hides it,
/// but nothing reaches a host the set replaces.
#[tokio::test]
async fn a_kept_plugin_answers_before_the_source_picks_up_a_set() {
	kio::clock::host_time();
	let half = plugin(Standard::Clap, Some("dev.moq.test.half"));
	let mut chain = chain(half.clone());
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let host = stage(&mut runner).link.clone();

	// Another filter added after it, and a different initial state for it.
	let mut tuned = half.clone();
	tuned.initial_state = Some(gain(Standard::Clap, 0.25));
	chain
		.set(vec![
			Filter::Plugin(tuned),
			Filter::Gate(crate::filter::Gate::default()),
		])
		.unwrap();
	assert_eq!(state(&chain, 0).await.unwrap(), gain(Standard::Clap, 0.5));
	drop(open(&chain, 0).await.unwrap());
	// The source agrees: it is the same host.
	assert!(!runner.refresh(), "the plugin lost audio");
	assert!(Arc::ptr_eq(&stage(&mut runner).link, &host), "the plugin restarted");

	// Another plugin in its place, or the same one moved, replaces it.
	let delay = plugin(Standard::Clap, Some("dev.moq.test.delay"));
	for (filters, index) in [
		(vec![Filter::Plugin(delay)], 0),
		(
			vec![
				Filter::Gate(crate::filter::Gate::default()),
				Filter::Plugin(half.clone()),
			],
			1,
		),
	] {
		chain.set(filters).unwrap();
		let error = state(&chain, index).await.unwrap_err().to_string();
		assert!(error.contains("still loading"), "{error}");
		let error = open(&chain, index).await.unwrap_err().to_string();
		assert!(error.contains("still loading"), "{error}");
	}
}

/// A plugin still loading when the chain is set has applied nothing yet, so
/// new settings start it again, even once it has finished loading by the time
/// the source picks them up, while the same ones leave it loading.
#[tokio::test]
async fn a_loading_plugin_starts_again_with_new_settings() {
	kio::clock::host_time();
	let mut stall = plugin(Standard::Clap, Some("dev.moq.test.stall"));
	stall.initial_state = Some(gain(Standard::Clap, 0.5));
	let chain = chain(stall.clone());
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	let host = stage(&mut runner).link.clone();
	assert_eq!(chain.status(), vec![Status::Loading]);

	chain.set(vec![Filter::Plugin(stall.clone())]).unwrap();
	assert!(!runner.refresh(), "the plugin lost audio");
	assert!(
		Arc::ptr_eq(&stage(&mut runner).link, &host),
		"the same settings started it again"
	);

	stall.initial_state = Some(gain(Standard::Clap, EDITED));
	chain.set(vec![Filter::Plugin(stall)]).unwrap();
	// As if the plugin finished loading before the source's next block.
	*host.life.lock().unwrap() = super::Life::Running { latency: 0 };
	runner.refresh();
	assert!(
		!Arc::ptr_eq(&stage(&mut runner).link, &host),
		"new settings kept the loading host"
	);
	assert_eq!(chain.status(), vec![Status::Loading]);
}

/// A failed plugin starts again when set with corrected settings, which reach
/// its audio, while the same settings leave it failed.
#[tokio::test]
async fn a_failed_plugin_retries_with_corrected_settings() {
	kio::clock::host_time();
	let mut half = plugin(Standard::Clap, Some("dev.moq.test.half"));
	half.initial_state = Some(gain(Standard::Clap, 2.0));
	let mut chain = chain(half.clone());
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	let failed = status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	let host = stage(&mut runner).link.clone();

	chain.set(vec![Filter::Plugin(half.clone())]).unwrap();
	runner.refresh();
	assert!(
		Arc::ptr_eq(&stage(&mut runner).link, &host),
		"the same settings started it again"
	);
	assert_eq!(chain.status(), vec![failed]);

	half.initial_state = Some(gain(Standard::Clap, EDITED));
	chain.set(vec![Filter::Plugin(half)]).unwrap();
	runner.refresh();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	scales(&mut runner, EDITED);
}

/// A running plugin set with a new initial state stands for those settings
/// from then on, though it kept its tuning: once it fails, they fail the same
/// way, while the ones it started with are a change, which retries it.
#[tokio::test]
async fn a_failed_plugin_retries_from_the_settings_it_last_took() {
	kio::clock::host_time();
	let first = plugin(Standard::Clap, Some("dev.moq.test.half"));
	let mut chain = chain(first.clone());
	let mut runner = chain.attach(&Input::new(RATE, Layout::Stereo)).unwrap();
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
	let host = stage(&mut runner).link.clone();
	let mut second = first.clone();
	second.initial_state = Some(gain(Standard::Clap, EDITED));
	chain.set(vec![Filter::Plugin(second.clone())]).unwrap();
	runner.refresh();
	assert!(Arc::ptr_eq(&stage(&mut runner).link, &host), "the plugin restarted");

	host.fail(crate::Error::Plugin("gone".into()));
	status(&mut chain, |status| matches!(status, Status::Failed(_))).await;
	chain.set(vec![Filter::Plugin(second)]).unwrap();
	runner.refresh();
	assert!(
		Arc::ptr_eq(&stage(&mut runner).link, &host),
		"the same settings retried it"
	);
	chain.set(vec![Filter::Plugin(first)]).unwrap();
	runner.refresh();
	assert!(!Arc::ptr_eq(&stage(&mut runner).link, &host), "a change left it failed");
	assert_eq!(
		status(&mut chain, |status| *status != Status::Loading).await,
		Status::Running
	);
}
