//! The plugin host process: loads one plugin, processes blocks on an audio
//! thread, and runs its editor on the main thread.
//!
//! Three threads share the work. A reader takes the chain's requests off
//! stdin, an audio thread processes blocks and answers each one, and the main
//! thread, which owns the plugin itself, opens and closes its editor, runs
//! the platform's event loop while the editor is open, and saves the plugin's
//! settings when the chain asks. So a busy editor never delays a block, and a
//! block never waits on the editor.

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};

use super::protocol::{MAX_CHANNELS, MAX_FRAMES, Request, Response, STATE_PART, Standard};
use super::state::State;

mod clap;
#[cfg(unix)]
mod crash;
mod events;
mod vst3;

use events::Events;

/// The format a host was opened for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Setup {
	pub sample_rate: u32,
	/// The source's interleaved channel count, which every block carries.
	pub channels: u32,
	pub max_frames: u32,
}

/// One loaded plugin's main-thread side.
pub(crate) trait Plugin {
	type Audio: Audio;

	/// The plugin's settings, or `None` when it keeps none.
	fn save(&mut self) -> Result<Option<State>, String>;

	/// Open editor `id`, in a window from `events` if it needs one. What the
	/// plugin asks about its editor goes to the main thread with this id, so
	/// a late callback from an earlier editor cannot touch a later one.
	fn open_editor(&mut self, id: u64, events: &mut Events) -> Result<(), String>;

	/// Close the open editor.
	fn close_editor(&mut self);

	/// Whether the user closed the open editor's window.
	fn editor_closed(&self) -> bool;

	/// Run the callback the plugin asked the main thread for.
	fn callback(&mut self) {}

	/// Hand the processor every parameter's value, after the plugin changed
	/// many at once (a preset, say) without an edit for each.
	fn parameters(&mut self) {}

	/// Resize the open editor's window, as the plugin asked.
	fn resize(&mut self, _width: u32, _height: u32) {}

	/// Hand the plugin a descriptor or timer it asked the event loop to watch.
	#[cfg(target_os = "linux")]
	fn fired(&mut self, _fired: events::Fired) {}

	/// Tear the plugin down, once its audio side has stopped.
	fn close(self, stopped: <Self::Audio as Audio>::Stopped);
}

/// One loaded plugin's audio side, which the audio thread owns.
pub(crate) trait Audio: Send + 'static {
	/// What the main thread needs back to tear the plugin down.
	type Stopped: Send + 'static;

	/// Process `input`, interleaved in the source's channels, into `output` of the same length.
	fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), String>;

	/// Hand the processor a parameter edit from the editor with the next block.
	fn edit(&mut self, _id: u32, _value: f64) {}

	/// Apply what is pending without a block, as when the source is idle.
	fn flush(&mut self) -> Result<(), String>;

	fn stop(self) -> Self::Stopped;
}

/// A loaded, active plugin, before its threads start.
///
/// Tear it down with [`Plugin::close`]. Dropped whole, the audio side goes
/// first, since the plugin side may hold the library its code runs from.
pub(crate) struct Opened<P: Plugin> {
	pub audio: P::Audio,
	pub plugin: P,
	pub name: String,
	/// Frames the plugin delays its output by, as it reports once active.
	pub latency: u32,
}

/// What the main thread is asked to do, from any thread.
#[derive(Debug)]
pub(crate) enum Task {
	OpenEditor(u64),
	CloseEditor(u64),
	/// Answer save `id` with the plugin's settings.
	Save(u64),
	/// The plugin asked for a callback on the main thread.
	Callback,
	/// The plugin closed editor `id`'s window.
	EditorClosed(u64),
	/// The plugin changed many parameter values at once.
	Parameters,
	/// The plugin asked editor `id`'s window to take this size.
	Resize {
		id: u64,
		width: u32,
		height: u32,
	},
	/// The chain closed its end.
	Quit,
	/// The host must stop, for this reason.
	Fail(String),
}

/// What the audio thread is asked to do.
pub(crate) enum Work {
	Process {
		seq: u64,
		samples: Vec<f32>,
	},
	/// A parameter edit from the editor.
	Edit {
		id: u32,
		value: f64,
	},
	/// The plugin asked to apply its pending parameter changes.
	Flush,
	/// Apply everything pending, then answer how that went, so a save reads
	/// what the processor has.
	Barrier(SyncSender<Result<(), String>>),
	Stop,
}

/// Hands the main thread a task from any thread, waking its event loop.
#[derive(Clone)]
pub(crate) struct Notify {
	tasks: Sender<Task>,
	waker: events::Waker,
}

impl Notify {
	pub(crate) fn send(&self, task: Task) {
		// Gone only once the main thread is past caring.
		let _ = self.tasks.send(task);
		self.waker.wake();
	}
}

/// Where a plugin's callbacks go: the main thread, the audio thread, and the event loop.
pub(crate) struct Context {
	pub notify: Notify,
	pub work: Sender<Work>,
	#[cfg(target_os = "linux")]
	pub registry: events::Registry,
}

/// The protocol's output, which the main and audio threads both answer on.
struct Output(Mutex<Box<dyn Write + Send>>);

impl Output {
	fn send(&self, response: &Response) -> Result<(), String> {
		let mut output = self.0.lock().expect("not poisoned");
		response
			.write(&mut *output)
			.and_then(|()| output.flush())
			.map_err(|error| format!("writing to the chain: {error}"))
	}
}

/// Serve one plugin over stdin and stdout until the chain closes its end.
///
/// The `moq-audio-plugin-host` binary is just this. An application that ships
/// one executable can call it instead, from its `main` when it is started as a
/// [`Host`](super::Host), before doing anything else. Call it on the main
/// thread: a plugin's editor window needs it.
///
/// On Unix this installs process-wide fatal signal handlers for the rest of
/// the host process. A plugin can replace them. A crash on another thread
/// during a response larger than `PIPE_BUF` can interleave the two writes,
/// so the chain may report a read error instead of the signal.
pub fn serve() -> Result<(), crate::Error> {
	let output = protocol_output().map_err(|error| crate::Error::Plugin(format!("taking stdout: {error}")))?;
	#[cfg(unix)]
	let output =
		crash::install(output).map_err(|error| crate::Error::Plugin(format!("installing crash handlers: {error}")))?;
	#[cfg(not(unix))]
	let output: &'static std::fs::File = Box::leak(Box::new(output));
	let output = Arc::new(Output(Mutex::new(Box::new(BufWriter::new(output)))));
	let result = run(BufReader::new(io::stdin()), &output);
	if let Err(message) = &result {
		// Best effort: the chain may already be gone, which is why we are failing.
		let _ = output.send(&Response::Failed {
			message: message.clone(),
		});
	}
	result.map_err(crate::Error::Plugin)
}

/// Take this process's stdout for the protocol, and point the standard output
/// descriptor at stderr, so a plugin that prints cannot corrupt the protocol.
fn protocol_output() -> io::Result<std::fs::File> {
	#[cfg(unix)]
	let owned = {
		// SAFETY: the standard output descriptor stays open until `dup2` below replaces it.
		let stdout = unsafe { std::os::fd::BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
		stdout.try_clone_to_owned()?
	};
	#[cfg(windows)]
	let owned = {
		// SAFETY: descriptor 1 is the C runtime's standard output.
		let handle = unsafe { libc::get_osfhandle(1) };
		if handle == -1 {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: the handle stays open until `dup2` below replaces it.
		let stdout = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(handle as _) };
		stdout.try_clone_to_owned()?
	};
	// SAFETY: both are the process's standard descriptors, and the protocol now
	// writes through its own copy of the original.
	if unsafe { libc::dup2(2, 1) } < 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(owned.into())
}

fn run(mut input: impl BufRead + Send + 'static, output: &Arc<Output>) -> Result<(), String> {
	let Some(request) = Request::read(&mut input).map_err(|error| format!("reading the open request: {error}"))? else {
		return Ok(());
	};
	let Request::Open {
		standard,
		path,
		id,
		sample_rate,
		channels,
		max_frames,
		state,
	} = request
	else {
		return Err("the first request must open a plugin".into());
	};
	if channels == 0 || channels > MAX_CHANNELS || max_frames == 0 || max_frames > MAX_FRAMES || sample_rate == 0 {
		return Err(format!(
			"unsupported format: {sample_rate} Hz, {channels} channels, {max_frames} frames"
		));
	}
	if let Some(state) = &state
		&& state.standard() != standard
	{
		return Err(format!(
			"a {:?} state cannot load into a {standard:?} plugin",
			state.standard()
		));
	}
	let setup = Setup {
		sample_rate,
		channels,
		max_frames,
	};
	let events = Events::new()?;
	let (tasks, inbox) = mpsc::channel();
	let (work, queue) = mpsc::channel();
	let context = Context {
		notify: Notify {
			tasks,
			waker: events.waker(),
		},
		work,
		#[cfg(target_os = "linux")]
		registry: events.registry(),
	};
	let threads = Threads {
		input,
		output: output.clone(),
		events,
		inbox,
		queue,
		setup,
	};
	match standard {
		Standard::Clap => threads.run(
			clap::open(&path, id.as_deref(), &setup, state.as_ref(), &context)?,
			context,
		),
		Standard::Vst3 => threads.run(
			vst3::open(&path, id.as_deref(), &setup, state.as_ref(), &context)?,
			context,
		),
	}
}

/// What the host's threads start from, once the plugin has loaded.
struct Threads<I> {
	input: I,
	output: Arc<Output>,
	events: Events,
	inbox: Receiver<Task>,
	queue: Receiver<Work>,
	setup: Setup,
}

impl<I: BufRead + Send + 'static> Threads<I> {
	fn run<P: Plugin>(self, opened: Opened<P>, context: Context) -> Result<(), String> {
		let Opened {
			mut plugin,
			audio,
			name,
			latency,
		} = opened;
		let Self {
			input,
			output,
			mut events,
			inbox,
			queue,
			setup,
		} = self;

		let audio_output = output.clone();
		let audio_notify = context.notify.clone();
		let audio = std::thread::Builder::new()
			.name("moq-audio-plugin-audio".into())
			.spawn(move || process(audio, queue, &audio_output, &audio_notify))
			.map_err(|error| format!("starting the audio thread: {error}"))?;

		let mut main = Main {
			plugin: &mut plugin,
			events: &mut events,
			inbox: &inbox,
			work: &context.work,
			output: &output,
			name,
			editor: None,
		};
		let result = main.start(latency).and_then(|()| {
			let work = context.work.clone();
			let notify = context.notify.clone();
			std::thread::Builder::new()
				.name("moq-audio-plugin-reader".into())
				.spawn(move || read(input, setup, &work, &notify))
				.map_err(|error| format!("starting the request reader: {error}"))?;
			main.run()
		});
		pool(|| main.close_editor());

		// The audio thread hands back what tearing the plugin down needs.
		let _ = context.work.send(Work::Stop);
		let stopped = audio.join().map_err(|_| "the audio thread panicked".to_string())?;
		pool(|| plugin.close(stopped));
		result
	}
}

/// Run `f` in an autorelease pool of its own on macOS, so the Cocoa objects
/// it and a plugin's editor autorelease go once it returns, rather than piling
/// up for as long as the host runs AppKit by hand.
fn pool<R>(f: impl FnOnce() -> R) -> R {
	#[cfg(target_os = "macos")]
	{
		objc2::rc::autoreleasepool(|_| f())
	}
	#[cfg(not(target_os = "macos"))]
	{
		f()
	}
}

/// The audio thread: process blocks in order until stopped, answering each.
fn process<A: Audio>(mut audio: A, queue: Receiver<Work>, output: &Output, notify: &Notify) -> A::Stopped {
	let mut processed = Vec::new();
	for work in &queue {
		let result = match work {
			Work::Process { seq, samples } => {
				processed.clear();
				processed.resize(samples.len(), 0.0);
				audio.process(&samples, &mut processed).and_then(|()| {
					output.send(&Response::Processed {
						seq,
						samples: std::mem::take(&mut processed),
					})
				})
			}
			Work::Edit { id, value } => {
				audio.edit(id, value);
				Ok(())
			}
			Work::Flush => audio.flush(),
			Work::Barrier(done) => {
				let result = audio.flush();
				let _ = done.send(result.clone());
				result
			}
			Work::Stop => break,
		};
		if let Err(error) = result {
			notify.send(Task::Fail(error));
			break;
		}
	}
	audio.stop()
}

/// The reader thread: hand each request to the thread that serves it.
fn read(mut input: impl BufRead, setup: Setup, work: &Sender<Work>, notify: &Notify) {
	let channels = setup.channels as usize;
	let task = loop {
		match Request::read(&mut input) {
			Ok(Some(Request::Process { seq, samples })) => {
				if samples.len() % channels != 0 || samples.len() / channels > setup.max_frames as usize {
					break Task::Fail(format!("a block of {} samples does not fit the format", samples.len()));
				}
				// Gone only once the audio thread failed, which it reports.
				if work.send(Work::Process { seq, samples }).is_err() {
					return;
				}
			}
			Ok(Some(Request::OpenEditor { id })) => notify.send(Task::OpenEditor(id)),
			Ok(Some(Request::CloseEditor { id })) => notify.send(Task::CloseEditor(id)),
			Ok(Some(Request::Save { id })) => notify.send(Task::Save(id)),
			Ok(Some(Request::Open { .. })) => break Task::Fail("a plugin is opened only once".into()),
			Ok(None) => break Task::Quit,
			Err(error) => break Task::Fail(format!("reading a request: {error}")),
		}
	};
	notify.send(task);
}

/// The main thread's loop, which owns the plugin.
struct Main<'a, P: Plugin> {
	plugin: &'a mut P,
	events: &'a mut Events,
	inbox: &'a Receiver<Task>,
	work: &'a Sender<Work>,
	output: &'a Output,
	/// The window title.
	name: String,
	/// The open editor's id.
	editor: Option<u64>,
}

impl<P: Plugin> Main<'_, P> {
	/// Report the plugin open.
	fn start(&mut self, latency: u32) -> Result<(), String> {
		self.output.send(&Response::Opened {
			name: self.name.clone(),
			latency,
		})
	}

	fn run(&mut self) -> Result<(), String> {
		// Each turn in a pool of its own, so what it autoreleases goes with it.
		while !pool(|| self.turn())? {}
		Ok(())
	}

	/// Do the next task, or run the event loop until one comes. Returns whether the host is done.
	fn turn(&mut self) -> Result<bool, String> {
		let task = match self.inbox.try_recv() {
			Ok(task) => task,
			Err(TryRecvError::Disconnected) => unreachable!("the main thread holds a sender"),
			Err(TryRecvError::Empty) => {
				// Caught up: wait for more.
				if self.editor.is_some() && self.plugin.editor_closed() {
					self.editor_closed()?;
					return Ok(false);
				}
				// The event loop runs while it has a window or a plugin's descriptors or timers to serve.
				if self.editor.is_some() || self.serving() {
					self.pump();
					return Ok(false);
				}
				self.inbox.recv().expect("the main thread holds a sender")
			}
		};
		match task {
			Task::OpenEditor(id) => self.open_editor(id)?,
			Task::CloseEditor(id) => {
				if self.editor == Some(id) {
					self.close_editor();
				}
			}
			// A callback from an editor since closed, which a later one must not take for its own.
			Task::EditorClosed(id) => {
				if self.editor == Some(id) {
					self.editor_closed()?;
				}
			}
			Task::Parameters => self.plugin.parameters(),
			Task::Save(id) => self.answer_save(id)?,
			Task::Callback => self.plugin.callback(),
			Task::Resize { id, width, height } => {
				if self.editor == Some(id) {
					self.plugin.resize(width, height);
				}
			}
			Task::Quit => return Ok(true),
			Task::Fail(error) => return Err(error),
		}
		Ok(false)
	}

	/// Whether the plugin has descriptors or timers for the event loop to serve.
	fn serving(&self) -> bool {
		#[cfg(target_os = "linux")]
		{
			self.events.serving()
		}
		#[cfg(not(target_os = "linux"))]
		{
			false
		}
	}

	/// Run the platform's events until something wakes the loop.
	fn pump(&mut self) {
		#[cfg(target_os = "linux")]
		{
			let plugin = &mut *self.plugin;
			self.events.pump(&mut |fired| plugin.fired(fired));
		}
		#[cfg(not(target_os = "linux"))]
		self.events.pump();
	}

	fn open_editor(&mut self, id: u64) -> Result<(), String> {
		// The chain closes one editor before opening the next, so this is a stale window.
		self.close_editor();
		let error = match self.plugin.open_editor(id, self.events) {
			Ok(()) => {
				self.editor = Some(id);
				None
			}
			Err(error) => Some(error),
		};
		// Before any close the plugin asked for as it opened, which waits in the inbox.
		self.output.send(&Response::EditorOpened { id, error })
	}

	fn close_editor(&mut self) {
		if self.editor.take().is_some() {
			self.plugin.close_editor();
		}
	}

	/// The user or the plugin closed the editor.
	fn editor_closed(&mut self) -> Result<(), String> {
		let Some(id) = self.editor else { return Ok(()) };
		self.close_editor();
		self.output.send(&Response::EditorClosed { id })
	}

	/// Answer save `id` with the plugin's settings, in parts that let the
	/// audio thread's answers through between them, or with why it has none.
	fn answer_save(&mut self, id: u64) -> Result<(), String> {
		let error = match self.save() {
			Ok(Some(state)) => {
				for part in state.as_bytes().chunks(STATE_PART) {
					self.output.send(&Response::State {
						id,
						part: part.to_vec(),
					})?;
				}
				None
			}
			Ok(None) => None,
			Err(error) => Some(error),
		};
		self.output.send(&Response::StateEnd { id, error })
	}

	/// The plugin's settings, once its processor has every edit made so far.
	fn save(&mut self) -> Result<Option<State>, String> {
		let (done, barrier) = mpsc::sync_channel(1);
		self.work
			.send(Work::Barrier(done))
			.map_err(|_| "the audio thread stopped".to_string())?;
		barrier.recv().map_err(|_| "the audio thread stopped".to_string())??;
		self.plugin.save()
	}
}

/// Split interleaved source channels into a plugin's planar channels.
///
/// A mono source feeds every channel of a wider plugin, and a wider source is
/// averaged into a mono plugin; anything else must match exactly, which
/// [`check_channels`] enforces at open.
pub(crate) fn deinterleave(input: &[f32], channels: usize, planar: &mut [Vec<f32>]) {
	let frames = input.len() / channels;
	let mono = planar.len() == 1;
	for (index, plane) in planar.iter_mut().enumerate() {
		plane.clear();
		plane.extend(input.chunks_exact(channels).take(frames).map(|source| {
			if channels == 1 {
				source[0]
			} else if mono {
				source.iter().sum::<f32>() / channels as f32
			} else {
				source[index]
			}
		}));
	}
}

/// Interleave a plugin's planar output back into the source's channels, the
/// inverse of [`deinterleave`]: a wider plugin is averaged into a mono source,
/// and a mono plugin feeds every source channel.
pub(crate) fn interleave(planar: &[Vec<f32>], channels: usize, output: &mut [f32]) {
	let frames = output.len() / channels;
	for frame in 0..frames {
		for channel in 0..channels {
			output[frame * channels + channel] = if planar.len() == 1 {
				planar[0][frame]
			} else if channels == 1 {
				planar.iter().map(|plane| plane[frame]).sum::<f32>() / planar.len() as f32
			} else {
				planar[channel][frame]
			};
		}
	}
}

/// Refuse a plugin whose main bus cannot be mapped onto the source's channels.
pub(crate) fn check_channels(source: u32, plugin: u32) -> Result<(), String> {
	if source == plugin || source == 1 || plugin == 1 {
		Ok(())
	} else {
		Err(format!(
			"the plugin's main bus has {plugin} channels, which do not map onto a {source} channel source"
		))
	}
}

/// The `test_plugins` example library, which `cargo build --example test_plugins`
/// (or any `--all-targets` build) puts beside the test binaries' `deps` directory.
#[cfg(test)]
pub(crate) fn test_plugins() -> std::path::PathBuf {
	let exe = std::env::current_exe().expect("the test binary's path");
	// target/<profile>/deps/<test> -> target/<profile>/examples/
	let dir = exe
		.parent()
		.and_then(std::path::Path::parent)
		.expect("a target directory")
		.join("examples");
	let name = format!(
		"{}test_plugins{}",
		std::env::consts::DLL_PREFIX,
		std::env::consts::DLL_SUFFIX
	);
	let path = dir.join(name);
	assert!(
		path.exists(),
		"{} is missing: build it with `cargo build -p moq-audio --example test_plugins`",
		path.display()
	);
	path
}

/// Where a plugin's callbacks land when a unit test drives it without the
/// host's threads, which nothing reads.
#[cfg(test)]
pub(crate) struct Harness {
	pub context: Context,
	pub tasks: Receiver<Task>,
	pub work: Receiver<Work>,
	_events: Events,
}

#[cfg(test)]
impl Harness {
	pub(crate) fn new() -> Self {
		let events = Events::new().expect("an event loop");
		let (tasks, inbox) = mpsc::channel();
		let (work, queue) = mpsc::channel();
		Self {
			context: Context {
				notify: Notify {
					tasks,
					waker: events.waker(),
				},
				work,
				#[cfg(target_os = "linux")]
				registry: events.registry(),
			},
			tasks: inbox,
			work: queue,
			_events: events,
		}
	}
}

#[cfg(test)]
mod test;
