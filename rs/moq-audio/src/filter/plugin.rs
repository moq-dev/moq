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
//! A plugin is tuned in its own editor window, which [`Chain::editor`] opens
//! in its host process, so a crashing editor also costs only its filter.
//! [`Chain::state`] reads what it was tuned to as a [`State`] to keep, and
//! [`Plugin::initial_state`] loads it again.
//!
//! Loading a plugin runs its code with this process's privileges: only load
//! files the user chose, never a path a peer sent.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[cfg(doc)]
use super::Chain;
use super::{Filter, Reporter, Stage, Status};
use crate::Error;

mod editor;
mod protocol;
mod save;
mod state;
pub use editor::Editor;
use protocol::{Request, Response, Standard};
pub use state::State;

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
	/// Settings to start the plugin with, as [`Chain::state`] read them, or
	/// `None` for its defaults.
	///
	/// Only a new host loads them. A plugin already running at this place in
	/// the chain keeps its host, and the settings it has been tuned to since,
	/// when the chain is set again with a different state here, so writing
	/// back an older read loses no edit. One still loading, or failed, starts
	/// again with the new state.
	pub initial_state: Option<State>,
}

impl Plugin {
	/// The first plugin in `path`, hosted by the default [`Host`], with its default settings.
	pub fn new(path: impl Into<PathBuf>) -> Self {
		Self {
			path: path.into(),
			id: None,
			host: Host::default(),
			initial_state: None,
		}
	}

	/// The same plugin at the same place in a chain, which keeps its host.
	pub(super) fn same(&self, other: &Self) -> bool {
		self.path == other.path && self.id == other.id && self.host == other.host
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
			child: Mutex::new(None),
			life: Mutex::new(Life::Loading),
			retired: AtomicBool::new(false),
			outbox: Outbox::default(),
			editor: kio::Producer::default(),
			saves: kio::Producer::default(),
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
		if let Some(state) = &self.initial_state
			&& state.standard() != standard
		{
			return Err(Error::Unsupported(format!(
				"a {:?} plugin's state cannot load into {}",
				state.standard(),
				self.path.display()
			)));
		}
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
		*link.child.lock().expect("not poisoned") = Some(child);

		let open = Request::Open {
			standard,
			path: self.path.clone(),
			id: self.id.clone(),
			sample_rate,
			channels: channels as u32,
			max_frames: protocol::MAX_FRAMES,
			state: self.initial_state.clone(),
		};
		// Unbounded, so the reader never waits on a source that stopped taking
		// answers, which would hold up every read and editor behind them. The
		// host answers each block once, so this holds at most the blocks in
		// flight, which the stage's misses bound.
		let (answered, responses) = std::sync::mpsc::channel();
		let writer = link.clone();
		std::thread::Builder::new()
			.name("moq-audio-plugin-writer".into())
			.spawn(move || writer.write(stdin, open))
			.map_err(|error| Error::Plugin(format!("starting the plugin writer: {error}")))?;
		let reader = link.clone();
		std::thread::Builder::new()
			.name("moq-audio-plugin-reader".into())
			.spawn(move || reader.read(stdout, answered))
			.map_err(|error| Error::Plugin(format!("starting the plugin reader: {error}")))?;
		Ok(Io { responses })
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

/// What the stage, its host threads, and its [`Handle`]s share.
struct Link {
	reporter: Mutex<Reporter>,
	/// The host process, until it has been reaped.
	child: Mutex<Option<Child>>,
	/// The plugin's latest life, which the chain reads back on a rebuild.
	life: Mutex<Life>,
	/// The stage is gone, so nothing more is reported.
	retired: AtomicBool,
	/// What goes to the host next.
	outbox: Outbox,
	/// The plugin's editor window.
	editor: kio::Producer<editor::Slot>,
	/// Reads of the plugin's settings, waiting on the host.
	saves: kio::Producer<save::Saves>,
}

/// Where a hosted plugin is, as its host last reported.
enum Life {
	Loading,
	Running {
		/// Frames the plugin delays its output by.
		latency: u32,
	},
	Failed(String),
}

impl Life {
	fn status(&self) -> Status {
		match self {
			Self::Loading => Status::Loading,
			Self::Running { .. } => Status::Running,
			Self::Failed(error) => Status::Failed(error.clone()),
		}
	}
}

impl Link {
	fn report(&self, life: Life) {
		// Wakes go out once every lock here is released, and only after the
		// status is published, so a caller woken by its editor closing or its
		// read failing sees the failure.
		let _hold = kio::hold();
		// Held throughout, so racing reports publish in the order they set
		// `life` and a stale `Running` never lands after `Failed`. Lock order:
		// `reporter`, then `life` or the chain's state, never `life` then
		// the state, since a chain refresh takes the state and then `life`.
		let reporter = self.reporter.lock().expect("not poisoned");
		let status = life.status();
		{
			let mut current = self.life.lock().expect("not poisoned");
			// A failure is final for this host, as is the stage going away: the host
			// exiting after that is expected, not news.
			if matches!(*current, Life::Failed(_)) || self.retired.load(Ordering::Acquire) {
				return;
			}
			*current = life;
		}
		let failed = match &status {
			Status::Failed(error) => Some(error.clone()),
			_ => None,
		};
		reporter.set(status);
		if let Some(error) = failed {
			self.stop(Some(error));
		}
	}

	/// Stop the host for good and report why.
	fn fail(&self, error: Error) {
		self.report(Life::Failed(error.to_string()));
		self.kill();
	}

	fn kill(&self) {
		// Closes the host's input once the writer is done.
		self.outbox.close();
		if let Some(child) = self.child.lock().expect("not poisoned").as_mut() {
			// Already exited is fine: the reader reaps it.
			let _ = child.kill();
		}
	}

	/// The host is gone, or `error` failed it: close its editor and fail the reads waiting on it.
	fn stop(&self, error: Option<String>) {
		// A woken caller may drop its read or editor at once, which takes these locks again.
		let _hold = kio::hold();
		if let Ok(mut saves) = self.saves.write() {
			let reason = error.clone().unwrap_or_else(|| "the plugin host stopped".into());
			saves.stop(Error::Plugin(reason));
		}
		if let Ok(mut slot) = self.editor.write() {
			slot.stop(error);
		}
	}

	/// Feed the host its open request and then the outbox, until either side goes away.
	fn write(&self, stdin: ChildStdin, open: Request) {
		let mut stdin = BufWriter::new(stdin);
		let mut send = |request: &Request| request.write(&mut stdin).and_then(|()| stdin.flush());
		// A write fails only once the host is gone, which the reader reports with
		// the host's own reason or its exit, so a broken pipe here is not news.
		if send(&open).is_err() {
			return;
		}
		// Ends once the outbox closes, which closes stdin and lets the host exit.
		while let Some(request) = self.outbox.next() {
			if send(&request).is_err() {
				return;
			}
		}
	}

	/// Collect the host's answers until it exits, then reap it.
	fn read(&self, stdout: ChildStdout, answered: Sender<Answer>) {
		let mut stdout = BufReader::new(stdout);
		// The parts of the settings the host is sending, by save id.
		let mut saving: Option<(u64, Vec<u8>)> = None;
		let failure = loop {
			match Response::read(&mut stdout) {
				Ok(Some(Response::Opened { latency, .. })) => self.report(Life::Running { latency }),
				Ok(Some(Response::Processed { seq, samples })) => {
					// Only a dropped stage stops taking them.
					if answered.send((seq, samples)).is_err() {
						break None;
					}
				}
				Ok(Some(Response::State { id, part })) => {
					let bytes = match &mut saving {
						Some((current, bytes)) if *current == id => bytes,
						_ => &mut saving.insert((id, Vec::new())).1,
					};
					if bytes.len() + part.len() > state::MAX_STATE {
						break Some(Error::Plugin(format!(
							"the plugin host sent settings over {} bytes",
							state::MAX_STATE
						)));
					}
					bytes.extend_from_slice(&part);
				}
				Ok(Some(Response::StateEnd { id, error })) => {
					let bytes = match saving.take() {
						Some((current, bytes)) if current == id => bytes,
						_ => Vec::new(),
					};
					let answer = match (error, bytes.is_empty()) {
						(Some(error), _) => Err(Error::Plugin(error)),
						(None, true) => Err(Error::Unsupported("the plugin keeps no settings".into())),
						(None, false) => match State::from_bytes(bytes) {
							Ok(state) => Ok(state),
							Err(error) => {
								break Some(Error::Plugin(format!("the plugin host sent bad settings: {error}")));
							}
						},
					};
					let _hold = kio::hold();
					if let Ok(mut saves) = self.saves.write() {
						saves.answer(id, answer);
					}
				}
				Ok(Some(Response::EditorOpened { id, error })) => {
					let _hold = kio::hold();
					if let Ok(mut slot) = self.editor.write() {
						slot.opened(id, error);
					}
				}
				Ok(Some(Response::EditorClosed { id })) => {
					let _hold = kio::hold();
					if let Ok(mut slot) = self.editor.write() {
						slot.closed(id);
					}
				}
				Ok(Some(Response::Failed { message })) => break Some(Error::Plugin(message)),
				Ok(None) => break Some(Error::Plugin("the plugin host exited".into())),
				Err(error) => break Some(Error::Plugin(format!("reading from the plugin host: {error}"))),
			}
		};
		if let Some(error) = failure {
			self.fail(error);
		}
		// However it ended, no window or read is left.
		self.stop(None);
		let child = self.child.lock().expect("not poisoned").take();
		if let Some(mut child) = child {
			let _ = child.kill();
			// Reaps the process so it does not linger as a zombie.
			let _ = child.wait();
		}
	}
}

/// Requests waiting for the writer thread, in order.
#[derive(Default)]
struct Outbox {
	queue: Mutex<Queue>,
	ready: Condvar,
}

#[derive(Default)]
struct Queue {
	requests: VecDeque<Request>,
	/// Blocks among them, which [`QUEUE`] bounds.
	blocks: usize,
	/// Nothing more goes out, which closes the host's input.
	closed: bool,
}

impl Outbox {
	/// Queue a block, unless [`QUEUE`] already wait or the host is gone.
	fn block(&self, request: Request) -> bool {
		let mut queue = self.queue.lock().expect("not poisoned");
		if queue.closed || queue.blocks >= QUEUE {
			return false;
		}
		queue.blocks += 1;
		queue.requests.push_back(request);
		self.ready.notify_one();
		true
	}

	/// Queue any other request, unless the host is gone.
	fn control(&self, request: Request) -> bool {
		let mut queue = self.queue.lock().expect("not poisoned");
		if queue.closed {
			return false;
		}
		queue.requests.push_back(request);
		self.ready.notify_one();
		true
	}

	/// Wait for the next request, or `None` once closed.
	fn next(&self) -> Option<Request> {
		let mut queue = self.queue.lock().expect("not poisoned");
		loop {
			if queue.closed {
				return None;
			}
			if let Some(request) = queue.requests.pop_front() {
				if matches!(request, Request::Process { .. }) {
					queue.blocks -= 1;
				}
				return Some(request);
			}
			queue = self.ready.wait(queue).expect("not poisoned");
		}
	}

	fn close(&self) {
		let mut queue = self.queue.lock().expect("not poisoned");
		queue.closed = true;
		queue.requests.clear();
		self.ready.notify_all();
	}
}

/// A running plugin in a chain, for [`Chain::state`] and [`Chain::editor`].
#[derive(Clone)]
pub(crate) struct Handle(Arc<Link>);

impl Handle {
	/// The plugin's settings, once it has every edit made so far.
	pub(crate) async fn state(&self) -> Result<State, Error> {
		match &*self.0.life.lock().expect("not poisoned") {
			Life::Loading => return Err(Error::Plugin("the plugin is still loading".into())),
			Life::Running { .. } => {}
			Life::Failed(error) => return Err(Error::Plugin(error.clone())),
		}
		save::Save::start(self.0.clone())?.answer().await
	}

	/// The plugin's editor window, once its host has opened it.
	pub(crate) async fn editor(&self) -> Result<Editor, Error> {
		match &*self.0.life.lock().expect("not poisoned") {
			Life::Loading => return Err(Error::Plugin("the plugin is still loading".into())),
			Life::Running { .. } => {}
			Life::Failed(error) => return Err(Error::Plugin(error.clone())),
		}
		// Dropped with this future, it has the host close the window it may open.
		let editor = Editor::request(self.0.clone())?;
		editor.opened().await?;
		Ok(editor)
	}
}

impl Handle {
	/// Whether both are the same plugin host.
	pub(crate) fn is(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}

impl std::fmt::Debug for Handle {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Handle").finish_non_exhaustive()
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
	/// The settings this stage last accepted. A running host keeps the state
	/// it started with over a new initial state here.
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

/// The answers from a live host's reader thread.
struct Io {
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
	/// Follow the life the host's threads report.
	fn follow(&mut self, frames: usize) {
		let life = match &*self.link.life.lock().expect("not poisoned") {
			Life::Loading => None,
			Life::Running { latency, .. } => Some(Ok(*latency)),
			Life::Failed(_) => Some(Err(())),
		};
		match life {
			// The host's reader already reported why.
			Some(Err(())) => self.stop(),
			Some(Ok(latency)) if matches!(self.phase, Phase::Loading { .. }) => self.start_shift(latency),
			Some(Ok(_)) => {}
			None => {
				if let Phase::Loading { waited, .. } = &mut self.phase {
					*waited += frames;
					if *waited > self::frames(LOAD, self.sample_rate) {
						self.fail(format!("the plugin took longer than {} s to load", LOAD.as_secs()));
					}
				}
			}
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
		let mut wrong = None;
		for (seq, samples) in io.responses.try_iter() {
			let Some(chunk) = self.pending.iter_mut().find(|chunk| chunk.seq == Some(seq)) else {
				// Too late: that block already went out unfiltered.
				continue;
			};
			if samples.len() != chunk.dry.len() {
				wrong = Some(format!(
					"the plugin answered {} samples for a block of {}",
					samples.len(),
					chunk.dry.len()
				));
				break;
			}
			if samples.iter().any(|sample| !sample.is_finite()) {
				// One NaN would poison every filter and encoder after this one.
				wrong = Some("the plugin produced samples that are not finite numbers".to_string());
				break;
			}
			chunk.wet = Some(samples);
		}
		if let Some(error) = wrong {
			self.fail(error);
		}
	}

	/// Follow the plugin's own delay from the next block on: hold back that much
	/// more, and skip the shifted blocks' first frames, which repeat what already
	/// went out unshifted (or are the plugin's startup output).
	fn start_shift(&mut self, latency: u32) {
		let frames = latency as usize;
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
		if let Phase::Running { .. } = &self.phase {
			let request = Request::Process {
				seq: self.seq,
				samples: input.clone(),
			};
			// Refused when the host is behind, or gone (which its reader reports):
			// either way this block goes out unfiltered and counts as a miss.
			if self.link.outbox.block(request) {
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

	fn update(&mut self, filter: &Filter, reporter: &Reporter, kept: bool) -> bool {
		let Filter::Plugin(plugin) = filter else { return false };
		// A plugin that was running when the chain was set keeps its host and
		// the settings it has been tuned to, whatever initial state the new
		// filter carries: an opaque state cannot tell a preset to restore from
		// an older read written back. One that was still loading, or failed,
		// has nothing to keep, so it starts again on any change, even if it has
		// finished loading since.
		let keep = match &*self.link.life.lock().expect("not poisoned") {
			Life::Running { .. } if kept => plugin.same(&self.settings),
			_ => *plugin == self.settings,
		};
		if !keep {
			return false;
		}
		// The settings it now stands for, though its host never loads them, so
		// a plugin that fails later retries when set to anything else.
		self.settings = plugin.clone();
		// The same plugin keeps its host; it reports into the new list from now on.
		*self.link.reporter.lock().expect("not poisoned") = reporter.clone();
		true
	}

	fn status(&self) -> Status {
		self.link.life.lock().expect("not poisoned").status()
	}

	fn plugin(&self) -> Option<Handle> {
		Some(Handle(self.link.clone()))
	}
}

impl Drop for PluginStage {
	fn drop(&mut self) {
		self.link.retired.store(true, Ordering::Release);
		self.phase = Phase::Stopped { shift: None };
		// Closes the host's stdin, which lets a healthy host exit, but a hung
		// plugin never reads to the end of its input, so do not wait for it.
		self.link.kill();
		// The chain replaced the plugin, which closes its editor as expected.
		self.link.stop(None);
	}
}

#[cfg(all(test, feature = "plugin-host"))]
mod tests;
