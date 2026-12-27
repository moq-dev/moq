//! System and per-application audio on Linux, through PipeWire.
//!
//! Both record through one capture stream of our own. System audio asks the
//! session manager to link it to the default output's monitor, so it follows
//! the user switching outputs, and it includes what this process plays: a
//! monitor carries everything its sink plays.
//!
//! An application has no node to target: each stream it opens is a playback
//! node of its own, linked to whichever sink the session manager picked. So
//! this links each of those nodes' output ports into the capture stream
//! itself, and PipeWire mixes everything linked to one port. Every running copy
//! of the application counts, so several copies are mixed together. A registry
//! listener links each stream the application opens later and forgets those it
//! closes. A pidfd on one of its processes wakes the loop when that one exits,
//! and the loop watches another, ending the capture once none remain. Our stream asks for a driver and to
//! process while nothing is linked, so it delivers silence rather than stalling
//! while the application plays nothing.
//!
//! A dedicated thread runs the PipeWire main loop and forwards each buffer
//! over the bounded channel the other loopback backends use. Dropping the
//! capture quits the loop and joins the thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use moq_net::clock::Instant;
use pipewire as pw;
use pw::spa;
use tokio::sync::oneshot;

use super::linux::{self, Application, Owner, Side};
use super::{App, Layout, Samples, channel};
use crate::Error;

/// The rate asked of PipeWire when the caller doesn't pin one, matching the
/// macOS and Windows defaults. PipeWire resamples from the graph's rate.
const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// How long `open` waits for the first buffer. A stream nothing drives, such
/// as system audio with no session manager to link it, never delivers one.
const FIRST_BUFFER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a listing waits for the daemon to answer.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Whose audio a capture records.
#[derive(Clone, Debug)]
pub(super) enum Target {
	/// The default output's monitor.
	System,
	/// One application, by the identity [`apps`] reports.
	App(String),
}

/// One buffer from the capture stream.
struct Packet {
	samples: Vec<f32>,
	captured: Instant,
}

/// An open PipeWire capture, read buffer-by-buffer via [`read`](Self::read).
pub(crate) struct Capture {
	rx: channel::Receiver<Packet>,
	/// The first buffer, awaited during `open` to prove something drives the stream.
	pending: Option<Packet>,
	layout: Layout,
	/// Why the loop ended, read once the channel closes.
	failure: Arc<Mutex<Option<Error>>>,
	_worker: Worker,
}

impl Capture {
	/// Start capturing `target`, failing here when the application is not
	/// running or PipeWire delivers nothing.
	pub(super) async fn open(target: Target, sample_rate: Option<u32>, channels: Option<u32>) -> Result<Self, Error> {
		let channels = match channels.unwrap_or(super::LOOPBACK_CHANNELS) {
			channels @ (1 | 2) => channels,
			other => {
				return Err(Error::Unsupported(format!(
					"PipeWire system and application audio captures 1 or 2 channels, not {other}"
				)));
			}
		};
		let sample_rate = sample_rate.unwrap_or(DEFAULT_SAMPLE_RATE);
		if sample_rate == 0 {
			return Err(Error::Unsupported("PipeWire audio capture at 0 Hz".into()));
		}
		let layout = Layout { sample_rate, channels };
		let source = match &target {
			Target::System => Source::System,
			Target::App(id) => {
				let app = Application::new(id);
				let Some(exit) = watch(&app)? else {
					return Err(Error::Device(format!("application {id:?} is not running")));
				};
				Source::App {
					id: id.clone(),
					app,
					exit,
				}
			}
		};

		let failure = Arc::new(Mutex::new(None));
		let (tx, mut rx) = channel::bounded();
		let (quit_tx, quit_rx) = pw::channel::channel::<()>();
		let thread = {
			let failure = failure.clone();
			let target = target.clone();
			std::thread::Builder::new()
				.name("moq-audio-pipewire".into())
				.spawn(move || {
					// The loop holds one sender and this frame the other, which closes
					// the channel only once the failure is recorded, so a reader that
					// sees the end finds its cause.
					let tx = Rc::new(tx);
					if let Err(err) = run(source, layout, tx.clone(), quit_rx) {
						tracing::warn!(error = %err, ?target, "PipeWire audio capture ended");
						*failure.lock().unwrap() = Some(err);
					}
					drop(tx);
				})
				.map_err(|err| Error::Capture(format!("spawn PipeWire thread: {err}")))?
		};
		let worker = Worker {
			quit: quit_tx,
			thread: Some(thread),
		};

		let first = match kio::clock::timeout(FIRST_BUFFER_TIMEOUT, rx.recv()).await {
			Ok(Some(packet)) => packet,
			Ok(None) => {
				return Err(take(&failure)
					.unwrap_or_else(|| Error::Capture("PipeWire capture stopped before any samples".into())));
			}
			Err(_) => {
				return Err(Error::Capture(match target {
					Target::System => format!(
						"no system audio from PipeWire within {FIRST_BUFFER_TIMEOUT:?}: nothing linked the capture to the default output's monitor (is a session manager such as WirePlumber running?)"
					),
					Target::App(_) => format!("no audio from PipeWire within {FIRST_BUFFER_TIMEOUT:?}"),
				}));
			}
		};

		tracing::info!(
			?target,
			sample_rate = layout.sample_rate,
			channels = layout.channels,
			"opened PipeWire audio capture"
		);

		Ok(Self {
			rx,
			pending: Some(first),
			layout,
			failure,
			_worker: worker,
		})
	}

	/// The PCM layout PipeWire converts to.
	pub(super) fn layout(&self) -> Layout {
		self.layout
	}

	/// Await the next buffer, `None` once the stream stops, or the error that
	/// stopped it. Cancel-safe: drop the future to stop reading.
	pub(super) async fn read(&mut self) -> Result<Option<Samples>, Error> {
		if let Some(packet) = self.pending.take() {
			return Ok(Some(Samples::timed(packet.samples, false, 0, packet.captured)));
		}
		match self.rx.recv().await {
			Some(packet) => {
				let dropped = self.rx.gap();
				Ok(Some(Samples::timed(
					packet.samples,
					dropped.is_some(),
					dropped.unwrap_or(0),
					packet.captured,
				)))
			}
			None => match take(&self.failure) {
				Some(err) => Err(err),
				None => Ok(None),
			},
		}
	}
}

fn take(failure: &Mutex<Option<Error>>) -> Option<Error> {
	failure.lock().unwrap().take()
}

/// Quits the PipeWire loop and joins its thread on drop. The loop answers the
/// quit at once, so the join does not wait on the daemon.
struct Worker {
	quit: pw::channel::Sender<()>,
	thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
	fn drop(&mut self) {
		let _ = self.quit.send(());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// A pidfd for one running process of `app`, readable once it exits, or `None`
/// when the application is not running. One is enough: when it exits, the
/// loop looks for another, so the capture ends only with the last. A pidfd
/// does not see an `exec`, so a watched process that becomes another program
/// counts until it exits, though its new streams are not the application's.
fn watch(app: &Application) -> Result<Option<OwnedFd>, Error> {
	for pid in app.processes()? {
		match pidfd(pid) {
			// Checked after opening, in case the id went to another process.
			Ok(fd) if app.runs(pid) => return Ok(Some(fd)),
			// The process exited since the scan.
			Ok(_) => {}
			Err(_) if !app.runs(pid) => {}
			Err(err) => return Err(err),
		}
	}
	Ok(None)
}

/// A pidfd for `pid`, readable once the process exits.
fn pidfd(pid: u32) -> Result<OwnedFd, Error> {
	let pid = libc::pid_t::try_from(pid).map_err(|_| Error::Device(format!("process {pid} is not a Linux pid")))?;
	// SAFETY: pidfd_open takes a pid and flags and returns a new descriptor or -1.
	let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
	if fd < 0 {
		return Err(Error::Capture(format!(
			"pidfd_open for process {pid}: {}",
			std::io::Error::last_os_error()
		)));
	}
	let fd = i32::try_from(fd).map_err(|_| Error::Capture("pidfd_open returned an invalid descriptor".into()))?;
	// SAFETY: the syscall just returned this descriptor, and nothing else owns it.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What the loop thread captures, resolved before it starts.
enum Source {
	System,
	App {
		id: String,
		app: Application,
		/// Readable once one of its processes exits.
		exit: OwnedFd,
	},
}

/// Why the main loop stopped running.
enum Stop {
	/// The capture was dropped.
	Quit,
	/// The watched process of the application exited, so look for another.
	Exited,
	/// The stream failed or was disconnected.
	Failed(Error),
}

/// Record why the loop stops. A quit or failure outranks an exit, which only
/// asks for another look at the application's processes.
fn halt(stop: &RefCell<Option<Stop>>, why: Stop) {
	let mut stop = stop.borrow_mut();
	if matches!(*stop, None | Some(Stop::Exited)) {
		*stop = Some(why);
	}
}

fn err(ctx: &str, e: impl std::fmt::Display) -> Error {
	Error::Capture(format!("{ctx}: {e}"))
}

/// The capture thread: connect, start the stream, and run until told to quit,
/// the stream fails, or the application exits.
fn run(
	source: Source,
	layout: Layout,
	tx: Rc<channel::Sender<Packet>>,
	quit: pw::channel::Receiver<()>,
) -> Result<(), Error> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| err("PipeWire main loop", e))?;
	let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| err("PipeWire context", e))?;
	let core = context.connect_rc(None).map_err(|e| err("connect to PipeWire", e))?;
	let stop: Rc<RefCell<Option<Stop>>> = Rc::default();

	let _quit = quit.attach(mainloop.loop_(), {
		let mainloop = mainloop.downgrade();
		let stop = stop.clone();
		move |()| {
			halt(&stop, Stop::Quit);
			if let Some(mainloop) = mainloop.upgrade() {
				mainloop.quit();
			}
		}
	});

	// A request racing an object's removal, such as binding a client that just
	// disconnected, fails without harming the stream. Losing the daemon fails
	// the stream itself, which ends the capture below.
	let _core = core
		.add_listener_local()
		.error(|id, _seq, res, message| tracing::debug!(id, res, message, "PipeWire request failed"))
		.register();

	let mut props = pw::properties::properties! {
		*pw::keys::MEDIA_TYPE => "Audio",
		*pw::keys::MEDIA_CATEGORY => "Capture",
		*pw::keys::MEDIA_ROLE => "Music",
		*pw::keys::NODE_NAME => "moq-audio-capture",
	};
	let mut flags = pw::stream::StreamFlags::MAP_BUFFERS;
	match source {
		Source::System => {
			props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
			flags |= pw::stream::StreamFlags::AUTOCONNECT;
		}
		Source::App { .. } => {
			// Linked by hand below, so the session manager must leave it alone,
			// and it runs with nothing linked so a quiet application is silence.
			props.insert(*pw::keys::NODE_AUTOCONNECT, "false");
			props.insert(*pw::keys::NODE_DONT_RECONNECT, "true");
			props.insert(*pw::keys::NODE_WANT_DRIVER, "true");
			props.insert(*pw::keys::NODE_ALWAYS_PROCESS, "true");
		}
	}
	let stream =
		pw::stream::StreamRc::new(core.clone(), "moq-audio-capture", props).map_err(|e| err("PipeWire stream", e))?;

	let _stream = stream
		.add_local_listener::<()>()
		.state_changed({
			let mainloop = mainloop.downgrade();
			let stop = stop.clone();
			move |_, _, _, state| {
				let ended = match state {
					pw::stream::StreamState::Error(message) => err("PipeWire stream failed", message),
					pw::stream::StreamState::Unconnected => Error::Capture("PipeWire disconnected the capture".into()),
					_ => return,
				};
				halt(&stop, Stop::Failed(ended));
				if let Some(mainloop) = mainloop.upgrade() {
					mainloop.quit();
				}
			}
		})
		.process(move |stream, _| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let chunk = data.chunk();
			let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
			let Some(bytes) = data
				.data()
				.and_then(|bytes| bytes.get(offset..offset.checked_add(size)?))
			else {
				return;
			};
			let samples = convert(bytes, layout.channels);
			if samples.is_empty() {
				return;
			}
			let frames = samples.len() as u64 / u64::from(layout.channels);
			let duration = Duration::from_nanos(frames * 1_000_000_000 / u64::from(layout.sample_rate));
			// The buffer holds the quantum that just ended.
			let now = Instant::now();
			let captured = now.checked_sub(duration).unwrap_or(now);
			let count = samples.len() as u64;
			tx.push(Packet { samples, captured }, count);
		})
		.register()
		.map_err(|e| err("PipeWire stream listener", e))?;

	let format = format(layout.sample_rate)?;
	let mut params = [spa::pod::Pod::from_bytes(&format).ok_or_else(|| Error::Capture("audio format pod".into()))?];
	stream
		.connect(spa::utils::Direction::Input, None, flags, &mut params)
		.map_err(|e| err("connect PipeWire stream", e))?;

	// An application's streams are followed through the registry, and the exit
	// of its last process ends the capture.
	let registry = core.get_registry_rc().map_err(|e| err("PipeWire registry", e))?;
	let (follow, app, mut exit) = match source {
		Source::System => (None, None, None),
		Source::App { id, app, exit } => {
			let follow = Follow::new(id.clone(), app.clone(), core.clone(), registry.clone(), stream.clone());
			(Some(follow), Some((id, app)), Some(exit))
		}
	};
	let _registry = follow.as_ref().map(|follow| follow.listen(&registry));

	let loop_ = mainloop.loop_();
	let ended = loop {
		// Watched only for this run: a source can't be dropped from its own
		// callback, so the loop stops and another process is looked up.
		let _watch = exit.take().map(|fd| {
			let mainloop = mainloop.downgrade();
			let stop = stop.clone();
			loop_.add_io(fd, spa::support::system::IoFlags::IN, move |_: &mut OwnedFd| {
				halt(&stop, Stop::Exited);
				if let Some(mainloop) = mainloop.upgrade() {
					mainloop.quit();
				}
			})
		});
		mainloop.run();
		// Read why the loop stopped before tearing down, which reports our own
		// disconnect as a state change.
		match stop.borrow_mut().take() {
			Some(Stop::Exited) => {}
			Some(Stop::Quit) | None => break None,
			Some(Stop::Failed(err)) => break Some(err),
		}
		let Some((id, app)) = &app else { break None };
		match watch(app) {
			Ok(Some(fd)) => exit = Some(fd),
			Ok(None) => break Some(Error::Capture(format!("application {id:?} exited"))),
			Err(err) => break Some(err),
		}
	};
	let _ = stream.disconnect();
	drop(follow);
	match ended {
		Some(err) => Err(err),
		None => Ok(()),
	}
}

/// The format the capture stream asks for: stereo `f32` at `rate`. PipeWire
/// converts whatever it links into this. A mono capture folds the pair itself,
/// since linking both sides into one port would sum them.
fn format(rate: u32) -> Result<Vec<u8>, Error> {
	let mut info = spa::param::audio::AudioInfoRaw::new();
	info.set_format(spa::param::audio::AudioFormat::F32LE);
	info.set_rate(rate);
	info.set_channels(2);
	let mut position = [0; spa::param::audio::MAX_CHANNELS];
	position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
	position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
	info.set_position(position);
	let object = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
		id: spa::param::ParamType::EnumFormat.as_raw(),
		properties: info.into(),
	};
	spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
		.map(|(cursor, _)| cursor.into_inner())
		.map_err(|e| err("serialize the audio format", format!("{e:?}")))
}

/// Interleaved stereo little-endian `f32` bytes as samples of `channels`.
fn convert(bytes: &[u8], channels: u32) -> Vec<f32> {
	let (samples, _) = bytes.as_chunks::<4>();
	let stereo = samples.iter().map(|sample| f32::from_le_bytes(*sample));
	match channels {
		1 => {
			let stereo: Vec<f32> = stereo.collect();
			let (pairs, _) = stereo.as_chunks::<2>();
			pairs.iter().map(|[left, right]| (left + right) * 0.5).collect()
		}
		_ => stereo.collect(),
	}
}

/// A playback stream's output port, or one of our capture stream's inputs.
#[derive(Clone, Debug)]
struct Port {
	node: u32,
	output: bool,
	channel: String,
}

/// Links every playback stream of one application into the capture stream, as
/// those streams come and go. All on the loop thread.
struct Follow {
	inner: Rc<RefCell<Graph>>,
}

/// What the registry has said so far.
struct Graph {
	id: String,
	app: Application,
	core: pw::core::CoreRc,
	registry: pw::registry::RegistryRc,
	stream: pw::stream::StreamRc,
	/// Playback stream nodes, by id, with the client that opened each.
	nodes: HashMap<u32, u32>,
	/// Clients bound to read their owner, by id, and whether the application
	/// owns each. `false` until the info arrives.
	clients: HashMap<u32, (bool, pw::client::Client, pw::client::ClientListener)>,
	ports: HashMap<u32, Port>,
	/// The links we made, by output and input port.
	links: HashMap<(u32, u32), pw::link::Link>,
	/// The ports of each of our links the registry has announced, by link id, so
	/// a link the daemon destroys (as the link factory does one that fails) is
	/// forgotten and made again on a later graph event.
	link_ids: HashMap<u32, (u32, u32)>,
	/// Nodes already logged as followed, so each is logged once.
	followed: HashSet<u32>,
}

impl Follow {
	fn new(
		id: String,
		app: Application,
		core: pw::core::CoreRc,
		registry: pw::registry::RegistryRc,
		stream: pw::stream::StreamRc,
	) -> Self {
		Self {
			inner: Rc::new(RefCell::new(Graph {
				id,
				app,
				core,
				registry,
				stream,
				nodes: HashMap::new(),
				clients: HashMap::new(),
				ports: HashMap::new(),
				links: HashMap::new(),
				link_ids: HashMap::new(),
				followed: HashSet::new(),
			})),
		}
	}

	fn listen(&self, registry: &pw::registry::RegistryRc) -> pw::registry::Listener {
		let added = Rc::downgrade(&self.inner);
		let removed = Rc::downgrade(&self.inner);
		registry
			.add_listener_local()
			.global(move |global| {
				let Some(graph) = added.upgrade() else { return };
				Graph::added(&graph, global);
			})
			.global_remove(move |id| {
				let Some(graph) = removed.upgrade() else { return };
				graph.borrow_mut().removed(id);
			})
			.register()
	}
}

impl Graph {
	fn added(this: &Rc<RefCell<Self>>, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) {
		let Some(props) = global.props else { return };
		match global.type_ {
			pw::types::ObjectType::Node => {
				if props.get(*pw::keys::MEDIA_CLASS) != Some("Stream/Output/Audio") {
					return;
				}
				let Some(client) = props.get(*pw::keys::CLIENT_ID).and_then(|id| id.parse().ok()) else {
					return;
				};
				this.borrow_mut().nodes.insert(global.id, client);
			}
			pw::types::ObjectType::Port => {
				let node = props.get(*pw::keys::NODE_ID).and_then(|id| id.parse().ok());
				let output = props.get(*pw::keys::PORT_DIRECTION).map(|direction| direction == "out");
				let channel = props.get(*pw::keys::AUDIO_CHANNEL);
				let (Some(node), Some(output), Some(channel)) = (node, output, channel) else {
					return;
				};
				let port = Port {
					node,
					output,
					channel: channel.to_string(),
				};
				this.borrow_mut().ports.insert(global.id, port);
			}
			pw::types::ObjectType::Client => Self::bind_client(this, global),
			pw::types::ObjectType::Link => {
				let port = |key| props.get(key).and_then(|id| id.parse().ok());
				let (Some(output), Some(input)) = (port(*pw::keys::LINK_OUTPUT_PORT), port(*pw::keys::LINK_INPUT_PORT))
				else {
					return;
				};
				let mut graph = this.borrow_mut();
				if graph.links.contains_key(&(output, input)) {
					graph.link_ids.insert(global.id, (output, input));
				}
				// A link changes nothing to relink.
				return;
			}
			_ => return,
		}
		this.borrow_mut().relink();
	}

	/// Bind a client to read its full properties: only those name the process
	/// or Flatpak app behind it.
	fn bind_client(this: &Rc<RefCell<Self>>, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) {
		let client: pw::client::Client = match this.borrow().registry.bind(global) {
			Ok(client) => client,
			Err(error) => {
				tracing::debug!(%error, id = global.id, "skipping a PipeWire client that would not bind");
				return;
			}
		};
		let id = global.id;
		let graph = Rc::downgrade(this);
		let listener = client
			.add_listener_local()
			.info(move |info| {
				let Some(props) = info.props() else { return };
				let Some(graph) = graph.upgrade() else { return };
				// Read once: a process tree only changes by exits, which end its streams.
				let owner = Owner::from_props(|key| props.get(key));
				let mut graph = graph.borrow_mut();
				let member = owner.is_some_and(|owner| graph.app.owns(&owner));
				if let Some(entry) = graph.clients.get_mut(&id) {
					entry.0 = member;
				}
				graph.relink();
			})
			.register();
		this.borrow_mut().clients.insert(id, (false, client, listener));
	}

	fn removed(&mut self, id: u32) {
		self.nodes.remove(&id);
		self.clients.remove(&id);
		self.followed.remove(&id);
		// The daemon destroys a link before either of its ports.
		if let Some(link) = self.link_ids.remove(&id) {
			self.links.remove(&link);
		}
		if self.ports.remove(&id).is_some() {
			// PipeWire destroys a port's links with it.
			self.links.retain(|&(output, input), _| output != id && input != id);
		}
	}

	/// Whether playback node `node` belongs to the application we follow.
	fn member(&self, node: u32) -> bool {
		self.nodes
			.get(&node)
			.and_then(|client| self.clients.get(client))
			.is_some_and(|(member, ..)| *member)
	}

	/// Link every output port of a followed node to the matching inputs of ours.
	fn relink(&mut self) {
		let ours = self.stream.node_id();
		let inputs: Vec<(u32, String)> = self
			.ports
			.iter()
			.filter(|(_, port)| port.node == ours && !port.output)
			.map(|(&id, port)| (id, port.channel.clone()))
			.collect();
		if inputs.is_empty() {
			return;
		}

		let mut wanted = Vec::new();
		for (&id, port) in &self.ports {
			if !port.output || !self.member(port.node) {
				continue;
			}
			let Some(side) = linux::side(&port.channel) else {
				continue;
			};
			for (input, channel) in &inputs {
				let matches = match side {
					Side::Both => true,
					Side::Left => channel == "FL",
					Side::Right => channel == "FR",
				};
				if matches && !self.links.contains_key(&(id, *input)) {
					wanted.push((port.node, id, *input));
				}
			}
		}

		for (node, output, input) in wanted {
			if self.followed.insert(node) {
				tracing::debug!(app = %self.id, node, "following an application's playback stream");
			}
			let props = pw::properties::properties! {
				*pw::keys::LINK_OUTPUT_NODE => node.to_string(),
				*pw::keys::LINK_OUTPUT_PORT => output.to_string(),
				*pw::keys::LINK_INPUT_NODE => ours.to_string(),
				*pw::keys::LINK_INPUT_PORT => input.to_string(),
				*pw::keys::OBJECT_LINGER => "false",
			};
			match self.core.create_object::<pw::link::Link>("link-factory", &props) {
				Ok(link) => {
					self.links.insert((output, input), link);
				}
				Err(error) => tracing::warn!(%error, app = %self.id, node, "could not link an application's stream"),
			}
		}
	}
}

/// List the applications with a playback stream open, each once however many
/// copies of it run.
pub(super) async fn apps() -> Result<Vec<App>, Error> {
	let (tx, rx) = oneshot::channel();
	std::thread::Builder::new()
		.name("moq-audio-apps".into())
		.spawn(move || {
			let _ = tx.send(owners());
		})
		.map_err(|err| Error::Capture(format!("spawn PipeWire thread: {err}")))?;
	let owners = rx
		.await
		.map_err(|_| Error::Capture("PipeWire listing thread exited".into()))??;

	let mut apps: Vec<App> = Vec::new();
	for owner in owners {
		if owner.is_us() {
			continue;
		}
		// A process that exited since its stream was listed is not capturable.
		let Some(id) = owner.identity() else { continue };
		if apps.iter().any(|app| app.id == id) {
			continue;
		}
		apps.push(App {
			name: linux::name(&id),
			id,
		});
	}
	apps.sort_by(|a, b| {
		a.name
			.to_lowercase()
			.cmp(&b.name.to_lowercase())
			.then_with(|| a.id.cmp(&b.id))
	});
	Ok(apps)
}

/// The owners of every playback stream node, read on a fresh connection.
fn owners() -> Result<Vec<Owner>, Error> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| err("PipeWire main loop", e))?;
	let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| err("PipeWire context", e))?;
	let core = context.connect_rc(None).map_err(|e| err("connect to PipeWire", e))?;
	let registry = core.get_registry_rc().map_err(|e| err("PipeWire registry", e))?;

	// Every global first, then each stream's client bound for its properties.
	let nodes: Rc<RefCell<Vec<u32>>> = Rc::default();
	let clients: Rc<RefCell<HashMap<u32, Option<Owner>>>> = Rc::default();
	let bound: Rc<RefCell<Vec<(pw::client::Client, pw::client::ClientListener)>>> = Rc::default();
	let globals = globals(&mainloop, &core, &registry)?;

	for global in &globals {
		let Some(props) = &global.props else { continue };
		if global.type_ == pw::types::ObjectType::Node
			&& props.get(*pw::keys::MEDIA_CLASS) == Some("Stream/Output/Audio")
			&& let Some(client) = props.get(*pw::keys::CLIENT_ID).and_then(|id| id.parse().ok())
		{
			nodes.borrow_mut().push(client);
		}
	}
	for global in &globals {
		if global.type_ != pw::types::ObjectType::Client || !nodes.borrow().contains(&global.id) {
			continue;
		}
		let Ok(client) = registry.bind::<pw::client::Client, _>(global) else {
			continue;
		};
		let id = global.id;
		let listener = client
			.add_listener_local()
			.info({
				let clients = clients.clone();
				move |info| {
					let owner = info.props().and_then(|props| Owner::from_props(|key| props.get(key)));
					clients.borrow_mut().insert(id, owner);
				}
			})
			.register();
		bound.borrow_mut().push((client, listener));
	}
	roundtrip(&mainloop, &core)?;

	let clients = clients.borrow();
	Ok(nodes
		.borrow()
		.iter()
		.filter_map(|client| clients.get(client).cloned().flatten())
		.collect())
}

/// Which cpal input devices are microphones, from one snapshot of the graph.
///
/// cpal reports a sink's monitor as an input, and describes it exactly like a
/// duplex interface, so only the node's `media.class` tells them apart.
#[derive(Debug, Default)]
pub(super) struct Microphones {
	/// The names of nodes that play audio, whose input is their monitor.
	sinks: HashSet<String>,
	/// The names of nodes that both play and record.
	duplexes: HashSet<String>,
}

impl Microphones {
	/// Read the graph of the daemon cpal lists.
	pub(super) fn query() -> Result<Self, Error> {
		pw::init();
		let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| err("PipeWire main loop", e))?;
		let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| err("PipeWire context", e))?;
		let core = context
			.connect_rc(cpal_remote())
			.map_err(|e| err("connect to PipeWire", e))?;
		let registry = core.get_registry_rc().map_err(|e| err("PipeWire registry", e))?;

		let mut microphones = Self::default();
		for global in globals(&mainloop, &core, &registry)? {
			if global.type_ == pw::types::ObjectType::Node
				&& let Some(props) = &global.props
				&& let Some(class) = props.get(*pw::keys::MEDIA_CLASS)
			{
				// cpal's name for a node without one.
				microphones.insert(props.get(*pw::keys::NODE_NAME).unwrap_or("unknown"), class);
			}
		}
		Ok(microphones)
	}

	fn insert(&mut self, name: &str, class: &str) {
		let names = match class {
			"Audio/Sink" | "Audio/Sink/Internal" => &mut self.sinks,
			"Audio/Duplex" | "Audio/Duplex/Internal" => &mut self.duplexes,
			_ => return,
		};
		names.insert(name.to_string());
	}

	/// Whether the cpal input `name` records something other than an output's
	/// monitor. `output` is whether cpal says it also plays.
	pub(super) fn contains(&self, name: &str, output: bool) -> bool {
		match name {
			// cpal's stand-ins for the default input and the default output's monitor.
			"input_default" => true,
			"sink_default" => false,
			// Opening an id takes the first node with that name, which could be the sink.
			_ if self.sinks.contains(name) => false,
			// Either a duplex or a sink that has since vanished.
			_ => !output || self.duplexes.contains(name),
		}
	}
}

/// The properties that connect to the daemon cpal's PipeWire host does, which
/// looks past `XDG_RUNTIME_DIR` to its parent for a Snap.
fn cpal_remote() -> Option<pw::properties::PropertiesBox> {
	let runtime = std::env::var("PIPEWIRE_RUNTIME_DIR").ok().map(PathBuf::from);
	let xdg = std::env::var("XDG_RUNTIME_DIR").ok().map(PathBuf::from);
	let parent = xdg.as_deref().and_then(Path::parent).map(Path::to_path_buf);
	let socket = [runtime, xdg, parent]
		.into_iter()
		.flatten()
		.map(|dir| dir.join("pipewire-0"))
		.find(|socket| socket.exists())?;
	Some(pw::properties::properties! {
		*pw::keys::REMOTE_NAME => socket.to_string_lossy().as_ref(),
	})
}

/// Every object in the graph, with the properties the registry announces.
fn globals(
	mainloop: &pw::main_loop::MainLoopRc,
	core: &pw::core::CoreRc,
	registry: &pw::registry::RegistryRc,
) -> Result<Vec<pw::registry::GlobalObject<pw::properties::PropertiesBox>>, Error> {
	let globals: Rc<RefCell<Vec<_>>> = Rc::default();
	let _listener = registry
		.add_listener_local()
		.global({
			let globals = globals.clone();
			move |global| globals.borrow_mut().push(global.to_owned())
		})
		.register();
	roundtrip(mainloop, core)?;
	Ok(globals.take())
}

/// Run `mainloop` until the daemon has answered every request sent before this
/// one on `core`.
fn roundtrip(mainloop: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> Result<(), Error> {
	let outcome: Rc<RefCell<Option<Result<(), Error>>>> = Rc::default();
	let pending = core.sync(0).map_err(|e| err("PipeWire sync", e))?;
	let _core = core
		.add_listener_local()
		.done({
			let outcome = outcome.clone();
			let mainloop = mainloop.downgrade();
			move |id, seq| {
				if id == pw::core::PW_ID_CORE && seq == pending {
					outcome.borrow_mut().get_or_insert(Ok(()));
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
				}
			}
		})
		.error({
			let outcome = outcome.clone();
			let mainloop = mainloop.downgrade();
			move |id, _, _, message| {
				if id == pw::core::PW_ID_CORE {
					outcome.borrow_mut().get_or_insert(Err(err("PipeWire", message)));
					if let Some(mainloop) = mainloop.upgrade() {
						mainloop.quit();
					}
				}
			}
		})
		.register();
	let timer = mainloop.loop_().add_timer({
		let mainloop = mainloop.downgrade();
		move |_| {
			if let Some(mainloop) = mainloop.upgrade() {
				mainloop.quit();
			}
		}
	});
	timer
		.update_timer(Some(QUERY_TIMEOUT), None)
		.into_result()
		.map_err(|e| err("PipeWire timer", e))?;

	mainloop.run();
	let outcome = outcome.borrow_mut().take();
	outcome.unwrap_or_else(|| {
		Err(Error::Capture(format!(
			"PipeWire did not answer within {QUERY_TIMEOUT:?}"
		)))
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn bytes(samples: &[f32]) -> Vec<u8> {
		samples.iter().flat_map(|sample| sample.to_le_bytes()).collect()
	}

	#[test]
	fn stereo_passes_through() {
		assert_eq!(convert(&bytes(&[0.25, -0.5, 1.0, 0.0]), 2), vec![0.25, -0.5, 1.0, 0.0]);
	}

	#[test]
	fn mono_averages_the_pair() {
		assert_eq!(convert(&bytes(&[0.25, 0.75, -1.0, 1.0]), 1), vec![0.5, 0.0]);
	}

	#[test]
	fn the_format_serializes() {
		let format = format(44_100).unwrap();
		assert!(spa::pod::Pod::from_bytes(&format).is_some());
	}

	#[tokio::test]
	async fn more_than_two_channels_are_refused() {
		let result = Capture::open(Target::System, None, Some(6)).await;
		assert!(matches!(result, Err(Error::Unsupported(_))));
	}

	/// A sink's name is never a microphone, even when a source or duplex shares
	/// it, and a device that also plays needs a duplex to vouch for it.
	#[test]
	fn microphones_leave_out_sinks_and_whatever_shares_their_name() {
		let mut microphones = Microphones::default();
		for (name, class) in [
			("speaker", "Audio/Sink"),
			("filter", "Audio/Sink/Internal"),
			("mic", "Audio/Source"),
			("interface", "Audio/Duplex"),
			("bridge", "Audio/Duplex/Internal"),
			("shared", "Audio/Source"),
			("shared", "Audio/Sink"),
			("both", "Audio/Duplex"),
			("both", "Audio/Sink"),
			("player", "Stream/Output/Audio"),
			// A node may take the name cpal gives the default input.
			("input_default", "Audio/Sink"),
		] {
			microphones.insert(name, class);
		}

		for (name, output, expected) in [
			("speaker", true, false),
			("filter", true, false),
			("mic", false, true),
			("interface", true, true),
			("bridge", true, true),
			("shared", false, false),
			("shared", true, false),
			("both", true, false),
			("input_default", false, true),
			("sink_default", true, false),
			// Gone from the graph since cpal listed it.
			("vanished", true, false),
			("vanished", false, true),
			// Plays, but is no duplex.
			("player", true, false),
		] {
			assert_eq!(microphones.contains(name, output), expected, "{name}, plays: {output}");
		}
	}

	/// Null nodes that live as long as this connection.
	struct Nodes {
		_nodes: Vec<pw::node::Node>,
		_core: pw::core::CoreRc,
	}

	impl Nodes {
		/// Create a node of each `(name, media.class)` and wait for the registry
		/// to announce them all.
		fn create(nodes: &[(&str, &str)]) -> Self {
			pw::init();
			let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
			let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
			let core = context.connect_rc(cpal_remote()).unwrap();
			let created = nodes
				.iter()
				.map(|(name, class)| {
					let props = pw::properties::properties! {
						*pw::keys::FACTORY_NAME => "support.null-audio-sink",
						*pw::keys::NODE_NAME => *name,
						// The same as the default sink's, so only the class tells them apart.
						*pw::keys::NODE_DESCRIPTION => "moq null sink",
						*pw::keys::MEDIA_CLASS => *class,
						*pw::keys::OBJECT_LINGER => "false",
						"audio.position" => "[ FL FR ]",
					};
					core.create_object::<pw::node::Node>("adapter", &props).unwrap()
				})
				.collect();
			roundtrip(&mainloop, &core).unwrap();

			let registry = core.get_registry_rc().unwrap();
			let globals = globals(&mainloop, &core, &registry).unwrap();
			for (name, class) in nodes {
				assert!(
					globals.iter().filter_map(|global| global.props.as_ref()).any(|props| {
						props.get(*pw::keys::NODE_NAME) == Some(name)
							&& props.get(*pw::keys::MEDIA_CLASS) == Some(class)
					}),
					"{name} was never announced"
				);
			}
			Self {
				_nodes: created,
				_core: core,
			}
		}
	}

	/// The input ids cpal's PipeWire host reports, monitors included. One repeats
	/// when its node announces itself again while cpal is listing.
	fn cpal_inputs() -> Vec<String> {
		use cpal::traits::{DeviceTrait, HostTrait};
		let host = cpal::host_from_id(cpal::HostId::PipeWire).unwrap();
		let inputs = host.input_devices().unwrap();
		inputs.map(|device| device.id().unwrap().to_string()).collect()
	}

	/// The microphone list leaves out every output's monitor, with and without a
	/// real input to show, while a monitor's saved id still opens.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn microphones_leave_out_output_monitors() {
		use crate::capture::{Config, Producer, Source, devices};

		const DEFAULT: &str = "pipewire:input_default";
		const MONITORS: [&str; 2] = ["pipewire:sink_default", "pipewire:moq-null"];
		const INTERNAL: &str = "pipewire:moq-test-internal";
		const MICROPHONES: [&str; 2] = ["pipewire:moq-test-source", "pipewire:moq-test-duplex"];
		let count = |ids: &[String], id: &str| ids.iter().filter(|listed| *listed == id).count();

		kio::clock::host_time();

		// No source at all: the default input stays, and is still the default.
		let raw = cpal_inputs();
		for id in MONITORS {
			assert!(raw.iter().any(|listed| listed == id), "cpal lists {id}: {raw:?}");
		}
		let listed = devices().await.unwrap();
		let ids: Vec<_> = listed.iter().map(|device| device.id.clone()).collect();
		assert_eq!(count(&ids, DEFAULT), 1, "{ids:?}");
		for id in MONITORS {
			assert_eq!(count(&ids, id), 0, "{ids:?}");
		}
		let defaults = |listed: &[crate::capture::Device]| -> Vec<String> {
			let defaults = listed.iter().filter(|device| device.default);
			defaults.map(|device| device.id.clone()).collect()
		};
		assert_eq!(defaults(&listed), [DEFAULT]);

		let _nodes = Nodes::create(&[
			("moq-test-source", "Audio/Source"),
			("moq-test-duplex", "Audio/Duplex"),
			("moq-test-internal", "Audio/Sink/Internal"),
		]);
		let raw = cpal_inputs();
		for id in MONITORS.into_iter().chain(MICROPHONES).chain([INTERNAL]) {
			assert!(raw.iter().any(|listed| listed == id), "cpal lists {id}: {raw:?}");
		}
		let listed = devices().await.unwrap();
		let ids: Vec<_> = listed.iter().map(|device| device.id.clone()).collect();
		for id in MICROPHONES.into_iter().chain([DEFAULT]) {
			assert_eq!(count(&ids, id), 1, "{ids:?}");
		}
		for id in MONITORS.into_iter().chain([INTERNAL]) {
			assert_eq!(count(&ids, id), 0, "{ids:?}");
		}
		assert_eq!(defaults(&listed), [DEFAULT]);

		let open = |id: &str| {
			Producer::open(Config {
				source: Source::Microphone(Some(id.into())),
				..Config::default()
			})
		};
		for id in MONITORS {
			let producer = open(id).await.unwrap();
			assert_eq!(producer.consume().device().unwrap().id, id);
		}
		// An output with no monitor of its own is no capture source.
		let Err(why) = open("pipewire:output_default").await else {
			panic!("an output opened as a microphone");
		};
		assert!(matches!(why, Error::Device(_)), "{why}");
	}

	/// A scratch directory holding copies of system binaries, so each copy is an
	/// application no other process on the host shares.
	struct Scratch(std::path::PathBuf);

	impl Scratch {
		fn new(name: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("moq-audio-{name}-{}", std::process::id()));
			std::fs::create_dir_all(&dir).unwrap();
			Self(dir)
		}

		/// Copy the executable `name` on PATH under a name of our own.
		fn copy(&self, name: &str) -> String {
			let path = std::env::var_os("PATH")
				.and_then(|paths| {
					std::env::split_paths(&paths)
						.map(|dir| dir.join(name))
						.find(|path| path.is_file())
				})
				.unwrap_or_else(|| panic!("{name} is not on PATH"));
			let copy = self.0.join(format!("moq-test-{name}"));
			std::fs::copy(&path, &copy).unwrap();
			copy.to_str().unwrap().to_string()
		}

		/// Write `seconds` of a half-scale stereo tone at `hz` as raw `f32`.
		fn tone(&self, seconds: f32, hz: f32) -> String {
			let frames = (48_000.0 * seconds) as usize;
			let mut bytes = Vec::with_capacity(frames * 8);
			for frame in 0..frames {
				let value = (std::f32::consts::TAU * hz * frame as f32 / 48_000.0).sin() * 0.5;
				bytes.extend_from_slice(&value.to_le_bytes());
				bytes.extend_from_slice(&value.to_le_bytes());
			}
			let path = self.0.join(format!("tone-{seconds}-{hz}.raw"));
			std::fs::write(&path, bytes).unwrap();
			path.to_str().unwrap().to_string()
		}
	}

	impl Drop for Scratch {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// A child in its own process group, killed with everything it started on
	/// drop, so a failed assertion leaves no player behind.
	struct Child(std::process::Child);

	impl Child {
		fn spawn(command: &mut std::process::Command) -> Self {
			use std::os::unix::process::CommandExt;
			Self(command.process_group(0).spawn().unwrap())
		}

		fn kill(&mut self) {
			let group = libc::pid_t::try_from(self.0.id()).unwrap();
			// SAFETY: signals the process group this child leads, which only it and
			// what it started belong to.
			unsafe { libc::kill(-group, libc::SIGKILL) };
			let _ = self.0.wait();
		}
	}

	impl Drop for Child {
		fn drop(&mut self) {
			self.kill();
		}
	}

	/// Play `file` unlinked, so only our capture's link drives it.
	const PLAY: &str = "--raw --format f32 --rate 48000 --channels 2 --target 0";

	/// What a stretch of capture held.
	struct Heard {
		/// How much of it was not silent.
		loud: Duration,
		/// How many separate sounds started in it, each after at least 50 ms of silence.
		onsets: usize,
	}

	/// Read `duration` of capture in 10 ms blocks, a block loud when any sample is.
	async fn listen(capture: &mut Capture, duration: Duration) -> Heard {
		let layout = capture.layout();
		let block = (layout.sample_rate / 100) as usize * layout.channels as usize;
		let blocks = (duration.as_millis() / 10) as usize;
		let mut pending = Vec::new();
		let (mut loud, mut onsets, mut quiet) = (0, 0, usize::MAX);
		for _ in 0..blocks {
			while pending.len() < block {
				let samples = capture.read().await.unwrap().expect("capture stopped");
				pending.extend_from_slice(&samples.data);
			}
			let rest = pending.split_off(block);
			if pending.iter().any(|sample| sample.abs() > 0.1) {
				loud += 1;
				if quiet >= 5 {
					onsets += 1;
				}
				quiet = 0;
			} else {
				quiet = quiet.saturating_add(1);
			}
			pending = rest;
		}
		Heard {
			loud: Duration::from_millis(loud * 10),
			onsets,
		}
	}

	async fn audible(capture: &mut Capture, duration: Duration) -> Duration {
		listen(capture, duration).await.loud
	}

	/// The mean square of `duration` of capture.
	async fn power(capture: &mut Capture, duration: Duration) -> f32 {
		let layout = capture.layout();
		let wanted = (duration.as_secs_f32() * layout.sample_rate as f32) as usize * layout.channels as usize;
		let (mut sum, mut count) = (0.0, 0);
		while count < wanted {
			let samples = capture.read().await.unwrap().expect("capture stopped");
			sum += samples.data.iter().map(|sample| sample * sample).sum::<f32>();
			count += samples.data.len();
		}
		sum / count as f32
	}

	/// Read until the capture ends, returning why.
	async fn ended(capture: &mut Capture) -> Error {
		loop {
			match capture.read().await {
				Ok(Some(_)) => continue,
				Ok(None) => panic!("capture ended without saying why"),
				Err(err) => return err,
			}
		}
	}

	/// Wait until `apps` lists `id`, returning how many entries it has.
	async fn listed(id: &str) -> Vec<App> {
		let deadline = Instant::now().saturating_add(Duration::from_secs(10));
		loop {
			let listed: Vec<App> = apps().await.unwrap().into_iter().filter(|app| app.id == id).collect();
			if !listed.is_empty() {
				return listed;
			}
			assert!(Instant::now() < deadline, "{id} was never listed");
			kio::clock::sleep(Duration::from_millis(100)).await;
		}
	}

	/// An application playing is listed by its executable, captured from its
	/// stream, and ends the capture when it exits.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn an_application_is_listed_captured_and_ends_with_it() {
		kio::clock::host_time();
		let scratch = Scratch::new("listed");
		let player = scratch.copy("pw-cat");
		let tone = scratch.tone(30.0, 440.0);
		let mut child = Child::spawn(
			std::process::Command::new(&player)
				.args(["--playback"])
				.args(PLAY.split(' '))
				.arg(&tone),
		);

		// The player's stream appears once it has connected.
		let app = listed(&player).await.remove(0);
		assert_eq!(app.name, "moq-test-pw-cat");

		let mut capture = Capture::open(Target::App(app.id), None, None).await.unwrap();
		let heard = audible(&mut capture, Duration::from_secs(1)).await;
		assert!(heard > Duration::from_millis(500), "heard only {heard:?} of the tone");

		child.kill();
		let why = ended(&mut capture).await;
		assert!(why.to_string().contains("exited"), "{why}");
	}

	/// Two separate copies of one executable are one application: listed once,
	/// mixed together, and captured until the last of them exits.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn every_copy_of_an_application_is_mixed_until_the_last_exits() {
		kio::clock::host_time();
		let scratch = Scratch::new("copies");
		let player = scratch.copy("pw-cat");
		let play = |tone: &str| {
			Child::spawn(
				std::process::Command::new(&player)
					.args(["--playback"])
					.args(PLAY.split(' '))
					.arg(tone),
			)
		};
		// Separate process groups, so neither started the other. Tones at
		// different pitches add their power when mixed.
		let mut first = play(&scratch.tone(30.0, 440.0));
		let mut second = play(&scratch.tone(30.0, 660.0));

		assert_eq!(listed(&player).await.len(), 1, "one entry for every copy");
		let mut capture = Capture::open(Target::App(player.clone()), None, None).await.unwrap();

		// One half-scale tone has a mean square of 1/8, and both together 1/4.
		let deadline = Instant::now().saturating_add(Duration::from_secs(10));
		loop {
			let power = power(&mut capture, Duration::from_millis(500)).await;
			if power > 0.19 {
				break;
			}
			assert!(
				Instant::now() < deadline,
				"never heard both copies (mean square {power})"
			);
		}

		first.kill();
		let heard = audible(&mut capture, Duration::from_secs(1)).await;
		assert!(
			heard > Duration::from_millis(500),
			"the second copy went quiet: {heard:?}"
		);

		second.kill();
		let why = ended(&mut capture).await;
		assert!(why.to_string().contains("exited"), "{why}");
	}

	/// System audio is the default output's monitor: a player the session
	/// manager links to that output is heard.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn system_audio_hears_the_default_output() {
		kio::clock::host_time();
		let scratch = Scratch::new("system");
		let tone = scratch.tone(30.0, 440.0);
		let _child = Child::spawn(
			std::process::Command::new("pw-cat")
				.args([
					"--playback",
					"--raw",
					"--format",
					"f32",
					"--rate",
					"48000",
					"--channels",
					"2",
				])
				.arg(&tone),
		);

		let mut capture = Capture::open(Target::System, None, Some(1)).await.unwrap();
		assert_eq!(capture.layout().channels, 1);
		// The player may still be connecting when the capture opens.
		let heard = audible(&mut capture, Duration::from_secs(3)).await;
		assert!(heard > Duration::from_secs(1), "heard only {heard:?} of the tone");
	}

	/// System audio opens and keeps delivering while nothing plays: the
	/// capture is what wakes an idle output.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn system_audio_runs_while_nothing_plays() {
		kio::clock::host_time();
		let mut capture = Capture::open(Target::System, Some(44_100), None).await.unwrap();
		assert_eq!(capture.layout().sample_rate, 44_100);
		let mut frames = 0;
		while frames < 44_100 {
			let samples = capture.read().await.unwrap().expect("capture stopped");
			frames += samples.data.len() / 2;
		}
	}

	/// A capture opened while the application plays nothing delivers silence,
	/// then follows each stream the application opens, including those of
	/// processes it starts.
	#[tokio::test]
	#[ignore = "needs a PipeWire daemon; run by just rs audio-devices"]
	async fn a_capture_follows_streams_the_application_opens_later() {
		kio::clock::host_time();
		let scratch = Scratch::new("follow");
		let shell = scratch.copy("sh");
		let tone = scratch.tone(0.4, 440.0);
		// Quiet for the open, then a fresh player, and so a fresh stream, for each
		// 0.4 s tone, with a pause between them.
		let script = format!("sleep 1; while :; do pw-cat --playback {PLAY} \"$1\" || exit 1; sleep 0.2; done");
		let _child = Child::spawn(
			std::process::Command::new(&shell)
				.args(["-c", &script, "sh"])
				.arg(&tone),
		);

		let mut capture = Capture::open(Target::App(shell), None, None).await.unwrap();
		let heard = listen(&mut capture, Duration::from_secs(4)).await;
		// Each tone is a stream the capture found after it opened.
		assert!(heard.onsets >= 2, "heard {} players in {:?}", heard.onsets, heard.loud);
	}
}
