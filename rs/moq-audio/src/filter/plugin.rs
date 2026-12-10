//! Third-party CLAP and VST3 plugins, hosted out of process.
//!
//! Each [`Plugin`] in a chain runs in its own host process, started from
//! [`Host`], so a plugin that crashes or hangs takes down only its filter. The
//! audio path never waits on that process: each block goes to the host as it
//! arrives and the chain emits audio a fixed delay later, taking the host's
//! answer if it has come back and the unfiltered block if it has not. A plugin
//! that keeps missing, or takes over 20 s of the source's audio to load, is
//! stopped and shows as [`Status::Failed`]. A plugin's
//! own processing delay (a lookahead, say) adds to the chain's, and the
//! unfiltered blocks follow it too, so a late answer swaps in audio from the
//! same instant.
//!
//! Loading a plugin runs its code with this process's privileges: only load
//! files the user chose, never a path a peer sent.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{Filter, Reporter, Stage, Status};
use crate::Error;

mod protocol;
use protocol::{Request, Response, Standard};

#[cfg(feature = "plugin-host")]
mod host;
#[cfg(feature = "plugin-host")]
pub use host::serve;

/// The delay a plugin adds at least: what its host has to answer each block in.
const LATENCY: Duration = Duration::from_millis(20);

/// Time a block's answer gets on top of the block's own length, when a source
/// delivers blocks too long for [`LATENCY`].
const BUDGET: Duration = Duration::from_millis(10);

/// Blocks in flight to a host before more pass through unfiltered.
const QUEUE: usize = 8;

/// The longest a plugin may take to load, counted in the source's audio, before it fails.
const LOAD: Duration = Duration::from_secs(20);

/// The most delay a plugin may report for its own processing.
const MAX_LATENCY: Duration = Duration::from_secs(1);

/// How much one missed block counts against a plugin, against one answered
/// block that counts back. A plugin fails once the misses reach [`FAILURE`],
/// so five misses in a row fail it, as does missing more than one block in
/// eleven for long.
const MISS: u32 = 10;
const FAILURE: u32 = 50;

/// A block's request number and the host's samples for it.
type Answer = (u64, Vec<f32>);

/// A CLAP or VST3 plugin to load into a chain.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Plugin {
	/// The plugin file or bundle, ending in `.clap` or `.vst3`.
	pub path: PathBuf,
	/// Which plugin in that file: a CLAP plugin id, or a VST3 class id as 32
	/// hex digits. `None` takes the first effect in the file.
	pub id: Option<String>,
	/// The program that hosts it.
	pub host: Host,
}

impl Plugin {
	/// The first plugin in `path`, hosted by the default [`Host`].
	pub fn new(path: impl Into<PathBuf>) -> Self {
		Self {
			path: path.into(),
			id: None,
			host: Host::default(),
		}
	}

	fn standard(&self) -> Result<Standard, Error> {
		match self.path.extension().and_then(|extension| extension.to_str()) {
			Some(extension) if extension.eq_ignore_ascii_case("clap") => Ok(Standard::Clap),
			Some(extension) if extension.eq_ignore_ascii_case("vst3") => Ok(Standard::Vst3),
			_ => Err(Error::Unsupported(format!(
				"{} is neither a .clap nor a .vst3 plugin",
				self.path.display()
			))),
		}
	}

	pub(super) fn build(&self, sample_rate: u32, channels: usize, reporter: Reporter) -> PluginStage {
		let delay = frames(LATENCY, sample_rate);
		let mut pending = VecDeque::new();
		pending.push_back(Chunk {
			seq: None,
			dry: vec![0.0; delay * channels],
			wet: None,
			used: Some(false),
			offset: 0,
		});
		let link = Arc::new(Link {
			reporter: Mutex::new(reporter),
			process: Mutex::new(Process::Gone),
			status: Mutex::new(Status::Loading),
			latency: AtomicU32::new(0),
			retired: AtomicBool::new(false),
		});
		let phase = match self.start(sample_rate, channels, &link) {
			Ok(io) => Phase::Loading { io, waited: 0 },
			Err(error) => {
				link.fail(error);
				Phase::Stopped { shift: None }
			}
		};
		PluginStage {
			settings: self.clone(),
			sample_rate,
			channels,
			delay,
			budget: frames(BUDGET, sample_rate),
			pending,
			seq: 0,
			phase,
			link,
		}
	}

	/// Spawn the host and the two threads that talk to it.
	fn start(&self, sample_rate: u32, channels: usize, link: &Arc<Link>) -> Result<Io, Error> {
		let standard = self.standard()?;
		let mut child = Command::new(&self.host.program)
			.args(&self.host.args)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			// The host reports failures over the protocol; a plugin's own logging is noise here.
			.stderr(Stdio::null())
			.spawn()
			.map_err(|error| Error::Plugin(format!("starting {}: {error}", self.host.program.display())))?;
		let stdin = child.stdin.take().expect("piped");
		let stdout = child.stdout.take().expect("piped");
		*link.process.lock().expect("not poisoned") = Process::Live(child);

		let open = Request::Open {
			standard,
			path: self.path.clone(),
			id: self.id.clone(),
			sample_rate,
			channels: channels as u32,
			max_frames: protocol::MAX_FRAMES,
		};
		let (requests, queued) = std::sync::mpsc::sync_channel(QUEUE);
		let (answered, responses) = std::sync::mpsc::sync_channel(QUEUE);
		let reader = link.clone();
		let spawned = std::thread::Builder::new()
			.name("moq-audio-plugin-reader".into())
			.spawn(move || reader.read(stdout, answered));
		if let Err(error) = spawned {
			// No reader will reap the host, so do it here and leave the failure to report at once.
			if let Process::Live(mut child) = std::mem::replace(&mut *link.process.lock().expect("not poisoned"), Process::Gone) {
				let _ = child.kill();
				let _ = child.wait();
			}
			return Err(Error::Plugin(format!("starting the plugin reader: {error}")));
		}
		// From here the reader reaps the host and reports how it ended.
		let writer = link.clone();
		std::thread::Builder::new()
			.name("moq-audio-plugin-writer".into())
			.spawn(move || writer.write(stdin, open, queued))
			.map_err(|error| Error::Plugin(format!("starting the plugin writer: {error}")))?;
		Ok(Io { requests, responses })
	}
}

/// The program a [`Plugin`] runs in.
///
/// The default is the `moq-audio-plugin-host` binary beside the running
/// executable. Cargo does not build a dependency's binaries, so an application
/// installs it at the same version as its `moq-audio`, since the pipe protocol
/// is not versioned (`cargo install moq-audio --version =<that version>
/// --features plugin-host --bin moq-audio-plugin-host`), and ships it beside
/// its own. An application that
/// ships a single executable can point this at itself instead, with arguments
/// that make its `main` call `serve` (with the `plugin-host` feature) first thing.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Host {
	/// The executable.
	pub program: PathBuf,
	/// Its arguments.
	pub args: Vec<OsString>,
}

impl Host {
	/// Run `program` with no arguments.
	pub fn new(program: impl Into<PathBuf>) -> Self {
		Self {
			program: program.into(),
			args: Vec::new(),
		}
	}
}

impl Default for Host {
	fn default() -> Self {
		let name = format!("moq-audio-plugin-host{}", std::env::consts::EXE_SUFFIX);
		// Without a known executable path, the bare name fails to start with a clear error.
		let program = std::env::current_exe()
			.ok()
			.and_then(|exe| exe.parent().map(|dir| dir.join(&name)))
			.unwrap_or_else(|| PathBuf::from(name));
		Self::new(program)
	}
}

fn frames(time: Duration, sample_rate: u32) -> usize {
	(time.as_secs_f64() * f64::from(sample_rate)).ceil() as usize
}

/// What the stage and its host threads share.
struct Link {
	reporter: Mutex<Reporter>,
	process: Mutex<Process>,
	/// The plugin's latest status, which the chain reads back on a rebuild.
	status: Mutex<Status>,
	/// The plugin's own delay in frames, set before it reports running.
	latency: AtomicU32,
	/// The stage is gone, so nothing more is reported.
	retired: AtomicBool,
}

/// The host process, from the stage's side.
enum Process {
	/// Never started, or taken by the reader to reap.
	Gone,
	Live(Child),
	/// Killed by the stage, which reports `cause` once the reader reaps it,
	/// unless the host had already ended on its own: a crashing host can miss
	/// blocks before it is gone, as while the system writes its core dump.
	Killed { child: Child, cause: Error },
}

impl Link {
	fn report(&self, status: Status) {
		// Held throughout, so racing reports publish in the order they set
		// `status` and a stale `Running` never lands after `Failed`. Lock order:
		// `reporter`, then `status` or the chain's state, never `status` then
		// the state, since a chain refresh takes the state and then `status`.
		let reporter = self.reporter.lock().expect("not poisoned");
		{
			let mut current = self.status.lock().expect("not poisoned");
			// A failure is final for this host, as is the stage going away: the host
			// exiting after that is expected, not news.
			if matches!(*current, Status::Failed(_)) || self.retired.load(Ordering::Acquire) {
				return;
			}
			*current = status.clone();
		}
		reporter.set(status);
	}

	/// Stop the host for good, and report `cause` once it is gone.
	fn fail(&self, cause: Error) {
		// Held while reporting, so a reader taking the host reports after this or not at all.
		let mut process = self.process.lock().expect("not poisoned");
		match std::mem::replace(&mut *process, Process::Gone) {
			Process::Live(mut child) => {
				// Already exited is fine: the reader reaps it and reports that instead.
				let _ = child.kill();
				*process = Process::Killed { child, cause };
			}
			// The first cause stands.
			killed @ Process::Killed { .. } => *process = killed,
			// No host to wait for, or its reader already reported how it ended.
			Process::Gone => self.report(Status::Failed(cause.to_string())),
		}
	}

	fn kill(&self) {
		if let Process::Live(child) | Process::Killed { child, .. } = &mut *self.process.lock().expect("not poisoned") {
			// Already exited is fine: the reader reaps it.
			let _ = child.kill();
		}
	}

	/// Feed the host its open request and then blocks, until either side goes away.
	fn write(&self, stdin: ChildStdin, open: Request, queued: Receiver<Request>) {
		let mut stdin = BufWriter::new(stdin);
		let mut send = |request: &Request| request.write(&mut stdin).and_then(|()| stdin.flush());
		// A write fails only once the host is gone, which the reader reports with
		// the host's own reason or its exit, so a broken pipe here is not news.
		if send(&open).is_err() {
			return;
		}
		// Ends when the stage drops its sender, which closes stdin and lets the host exit.
		for request in queued {
			if send(&request).is_err() {
				return;
			}
		}
	}

	/// Collect the host's answers until it exits, then reap it.
	fn read(&self, stdout: ChildStdout, answered: SyncSender<Answer>) {
		let mut stdout = BufReader::new(stdout);
		let failure = loop {
			match Response::read(&mut stdout) {
				Ok(Some(Response::Opened { latency, .. })) => {
					// Published by the status lock `report` takes.
					self.latency.store(latency, Ordering::Relaxed);
					self.report(Status::Running);
				}
				Ok(Some(Response::Processed { seq, samples })) => {
					// A stopped stage takes no more answers. Reading on still
					// learns how the host ended, which its kill makes soon.
					let _ = answered.send((seq, samples));
				}
				Ok(Some(Response::Failed { message })) => break Error::Plugin(message),
				Ok(None) => break Error::Plugin("the plugin host exited".into()),
				Err(error) => break Error::Plugin(format!("reading from the plugin host: {error}")),
			}
		};
		let (mut child, cause) = {
			let mut process = self.process.lock().expect("not poisoned");
			match std::mem::replace(&mut *process, Process::Gone) {
				Process::Live(child) => {
					// The host ended on its own, which is the news. Reported under
					// the lock, so a failure the stage finds now does not land first.
					self.report(Status::Failed(failure.to_string()));
					(child, None)
				}
				Process::Killed { child, cause } => (child, Some(cause)),
				Process::Gone => unreachable!("only the reader takes a started host"),
			}
		};
		let _ = child.kill();
		// Reaps the process so it does not linger as a zombie.
		let status = child.wait();
		if let Some(cause) = cause {
			let error = if killed(&status) { cause } else { failure };
			self.report(Status::Failed(error.to_string()));
		}
	}
}

/// Whether the stage's kill ended the host, rather than the host itself.
fn killed(status: &std::io::Result<std::process::ExitStatus>) -> bool {
	let Ok(status) = status else { return true };
	#[cfg(unix)]
	{
		use std::os::unix::process::ExitStatusExt;
		const SIGKILL: i32 = 9;
		status.signal() == Some(SIGKILL)
	}
	// `Child::kill` terminates the process with exit code 1.
	#[cfg(not(unix))]
	{
		status.code() == Some(1)
	}
}

/// One block sent to the host, waiting to go out.
struct Chunk {
	/// The block's request number, or `None` for one never sent.
	seq: Option<u64>,
	dry: Vec<f32>,
	wet: Option<Vec<f32>>,
	/// Whether the block goes out filtered, decided when it starts going out.
	used: Option<bool>,
	/// Samples of it already gone out.
	offset: usize,
}

/// A plugin in a running chain.
pub(super) struct PluginStage {
	settings: Plugin,
	sample_rate: u32,
	channels: usize,
	/// Frames between a block arriving and going out.
	delay: usize,
	/// Frames a block's answer gets beyond its own length.
	budget: usize,
	pending: VecDeque<Chunk>,
	seq: u64,
	phase: Phase,
	link: Arc<Link>,
}

/// The pipes to a live host's threads.
struct Io {
	requests: SyncSender<Request>,
	responses: Receiver<Answer>,
}

/// Where a plugin stage is in its life.
enum Phase {
	/// The host is loading the plugin: blocks pass through unshifted.
	Loading {
		io: Io,
		/// Source frames processed meanwhile, against [`LOAD`].
		waited: usize,
	},
	/// The plugin is filtering.
	Running {
		io: Io,
		shift: Shift,
		/// The leaky miss count, see [`MISS`].
		misses: u32,
	},
	/// The host failed or is gone: blocks pass through, still shifted if the plugin ran.
	Stopped { shift: Option<Shift> },
}

/// A running plugin's own processing delay, which the unfiltered blocks follow
/// too, so a late answer swaps in audio from the same instant.
struct Shift {
	/// Frames the plugin delays its output by.
	frames: usize,
	/// The source's last `frames` frames, which the next unfiltered block starts with.
	history: Vec<f32>,
	/// Frames still to emit less than arrive while the delay grows by `frames`.
	owed: usize,
	/// Frames still to skip at the front of the shifted blocks: what the
	/// unshifted blocks already emitted, or the plugin's startup output.
	skip: usize,
}

impl PluginStage {
	/// Follow the status the host's threads report.
	fn follow(&mut self, frames: usize) {
		let status = self.link.status.lock().expect("not poisoned").clone();
		match status {
			// The host's reader already reported why.
			Status::Failed(_) => self.stop(),
			Status::Running if matches!(self.phase, Phase::Loading { .. }) => self.start_shift(),
			Status::Loading => {
				if let Phase::Loading { waited, .. } = &mut self.phase {
					*waited += frames;
					if *waited > self::frames(LOAD, self.sample_rate) {
						self.fail(format!("the plugin took longer than {} s to load", LOAD.as_secs()));
					}
				}
			}
			Status::Idle | Status::Running => {}
		}
	}

	/// Stop talking to the host, keeping the plugin's delay if it ran.
	fn stop(&mut self) {
		let shift = match std::mem::replace(&mut self.phase, Phase::Stopped { shift: None }) {
			Phase::Loading { .. } => None,
			Phase::Running { shift, .. } => Some(shift),
			Phase::Stopped { shift } => shift,
		};
		self.phase = Phase::Stopped { shift };
		self.link.kill();
	}

	/// Report why the plugin failed and stop its host.
	fn fail(&mut self, error: String) {
		self.link.fail(Error::Plugin(error));
		self.stop();
	}

	fn shift_mut(&mut self) -> Option<&mut Shift> {
		match &mut self.phase {
			Phase::Running { shift, .. } | Phase::Stopped { shift: Some(shift) } => Some(shift),
			Phase::Loading { .. } | Phase::Stopped { shift: None } => None,
		}
	}

	/// Take every answer that has come back.
	fn collect(&mut self) {
		let Phase::Running { io, .. } = &self.phase else { return };
		// A closed pipe means the host is gone, which its reader reports.
		let wrong = io
			.responses
			.try_iter()
			.try_for_each(|answer| answer_block(&mut self.pending, answer));
		if let Err(error) = wrong {
			self.fail(error);
		}
	}

	/// Follow the plugin's own delay from the next block on: hold back that much
	/// more, and skip the shifted blocks' first frames, which repeat what already
	/// went out unshifted (or are the plugin's startup output).
	fn start_shift(&mut self) {
		let frames = self.link.latency.load(Ordering::Relaxed) as usize;
		if frames > self::frames(MAX_LATENCY, self.sample_rate) {
			self.fail(format!(
				"the plugin delays its output by {frames} frames, more than {} s",
				MAX_LATENCY.as_secs()
			));
			return;
		}
		let Phase::Loading { io, .. } = std::mem::replace(&mut self.phase, Phase::Stopped { shift: None }) else {
			unreachable!("only a loading plugin starts running");
		};
		self.phase = Phase::Running {
			io,
			shift: Shift {
				frames,
				history: vec![0.0; frames * self.channels],
				owed: frames,
				skip: frames,
			},
			misses: 0,
		};
	}

	/// Score one block that went out, filtered or not.
	fn score(&mut self, filtered: bool) {
		let Phase::Running { misses, .. } = &mut self.phase else {
			return;
		};
		if filtered {
			*misses = misses.saturating_sub(1);
			return;
		}
		*misses += MISS;
		if *misses >= FAILURE {
			let error = format!(
				"the plugin kept missing its {} ms deadline",
				(self.delay * 1000).div_ceil(self.sample_rate as usize)
			);
			self.fail(error);
		}
	}
}

/// Put the host's answer into the block it answers, unless that block already went out.
fn answer_block(pending: &mut VecDeque<Chunk>, (seq, samples): Answer) -> Result<(), String> {
	let Some(chunk) = pending.iter_mut().find(|chunk| chunk.seq == Some(seq)) else {
		// Too late: that block already went out unfiltered.
		return Ok(());
	};
	if samples.len() != chunk.dry.len() {
		return Err(format!(
			"the plugin answered {} samples for a block of {}",
			samples.len(),
			chunk.dry.len()
		));
	}
	if samples.iter().any(|sample| !sample.is_finite()) {
		// One NaN would poison every filter and encoder after this one.
		return Err("the plugin produced samples that are not finite numbers".to_string());
	}
	chunk.wet = Some(samples);
	Ok(())
}

impl Stage for PluginStage {
	fn process(&mut self, block: &mut Vec<f32>) {
		let frames = block.len() / self.channels;
		self.follow(frames);

		// A source whose blocks outgrow the delay could never be answered in
		// time, so the delay grows to fit, emitting less this once.
		let mut emit = if frames + self.budget > self.delay {
			let grow = frames + self.budget - self.delay;
			self.delay += grow;
			frames - grow.min(frames)
		} else {
			frames
		};

		let input = std::mem::take(block);
		let mut seq = None;
		if let Phase::Running { io, .. } = &self.phase {
			let request = Request::Process {
				seq: self.seq,
				samples: input.clone(),
			};
			// Refused when the host is behind, or gone (which its reader reports):
			// either way this block goes out unfiltered and counts as a miss.
			if io.requests.try_send(request).is_ok() {
				seq = Some(self.seq);
			} else {
				self.score(false);
			}
			self.seq += 1;
		}
		let channels = self.channels;
		let (dry, offset) = match self.shift_mut() {
			None => (input, 0),
			Some(Shift {
				history, owed, skip, ..
			}) => {
				let less = (*owed).min(emit);
				*owed -= less;
				emit -= less;
				let offset = (*skip).min(frames);
				*skip -= offset;
				// The unfiltered block lags the source by the plugin's delay, as its answer does.
				history.extend_from_slice(&input);
				let rest = history.split_off(input.len());
				(std::mem::replace(history, rest), offset * channels)
			}
		};
		self.pending.push_back(Chunk {
			seq,
			dry,
			wet: None,
			used: None,
			offset,
		});
		self.collect();

		let mut want = emit * self.channels;
		block.reserve(want);
		while want > 0 {
			let Some(chunk) = self.pending.front_mut() else { break };
			if chunk.used.is_none() {
				// Decided once per block, so a late answer never splices into the middle of one.
				let used = chunk.wet.is_some();
				chunk.used = Some(used);
				if chunk.seq.is_some() {
					self.score(used);
				}
			}
			let Some(chunk) = self.pending.front_mut() else { break };
			let source = match (chunk.used, &chunk.wet) {
				(Some(true), Some(wet)) => wet,
				_ => &chunk.dry,
			};
			let take = want.min(source.len() - chunk.offset);
			block.extend_from_slice(&source[chunk.offset..chunk.offset + take]);
			chunk.offset += take;
			want -= take;
			if chunk.offset == source.len() {
				self.pending.pop_front();
			}
		}
	}

	fn latency(&self) -> usize {
		match &self.phase {
			Phase::Running { shift, .. } | Phase::Stopped { shift: Some(shift) } => self.delay + shift.frames,
			Phase::Loading { .. } | Phase::Stopped { shift: None } => self.delay,
		}
	}

	fn update(&mut self, filter: &Filter, reporter: &Reporter) -> bool {
		let Filter::Plugin(plugin) = filter else { return false };
		if *plugin != self.settings {
			return false;
		}
		// The same plugin keeps its host; it reports into the new list from now on.
		*self.link.reporter.lock().expect("not poisoned") = reporter.clone();
		true
	}

	fn status(&self) -> Status {
		self.link.status.lock().expect("not poisoned").clone()
	}
}

impl Drop for PluginStage {
	fn drop(&mut self) {
		self.link.retired.store(true, Ordering::Release);
		// Closes the host's stdin, which lets a healthy host exit.
		self.phase = Phase::Stopped { shift: None };
		// A hung plugin never reads to the end of its input, so do not wait for it.
		self.link.kill();
	}
}

#[cfg(all(test, feature = "plugin-host"))]
mod tests;
