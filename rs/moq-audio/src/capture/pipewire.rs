//! System and per-application audio on Linux, through PipeWire.
//!
//! Mix playback streams directly, before output-device volume, mute and
//! effects. A sink monitor would also include our own playback. Stream volume
//! and mute applied at the playback ports are still audible in the mix.
//! Follow all outputs, including streams that move between sinks and streams
//! with no sink. Each output port is linked once per stereo side.
//!
//! System capture excludes this process and its visible descendants.
//! Native clients (including pipewire-alsa) have a server-observed PID.
//! The peer for pipewire-pulse is a proxy. For local sockets we assume
//! our own clients report their PID honestly and leave the peer's sandbox
//! properties intact. Compare Flatpak app IDs and Snap instance names,
//! never a sandbox's local PID. A host recorder can exclude a Flatpak it
//! launched if PipeWire names an instance with a visible host process.
//! Otherwise a separate sandbox or an already reparented child can be
//! heard. Inside Flatpak we exclude our whole app and skip unsandboxed
//! Pulse clients. Remote and unidentified Pulse clients are skipped.
//! Virtual relays and JACK duplex DSP nodes are skipped. A separate app
//! replaying audio as ordinary playback is indistinguishable from a player.
//! Capturing only needs a graph driver. Players must expose positioned DSP
//! ports, normally configured by the session manager.
//!
//! An application has no node to target: each stream it opens is a playback
//! node of its own, linked to whichever sink the session manager picked. So
//! this links each of those nodes' output ports into the capture stream
//! itself, and PipeWire mixes everything linked to one port. Every running copy
//! of the application counts, so several copies are mixed together. A registry
//! listener links each stream the application opens later and forgets those it
//! closes. A pidfd on one of its processes wakes the loop when that one exits,
//! and the loop watches another, ending the capture once none remain.
//! Both targets ask the graph driver to keep delivering silence when idle.
//!
//! A dedicated thread runs the PipeWire main loop and forwards each buffer
//! over the bounded channel the other loopback backends use. Dropping the
//! capture quits the loop and joins the thread.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use moq_net::clock::Instant;
use pipewire as pw;
use pw::spa;
use tokio::sync::oneshot;

use super::linux::{self, Application, Owner, Recorder, Side};
use super::{App, Layout, Samples, channel};
use crate::Error;

/// The rate asked of PipeWire when the caller doesn't pin one, matching the
/// macOS and Windows defaults. PipeWire resamples from the graph's rate.
const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// How long `open` waits for the first buffer. A graph without a driver cannot deliver one.
const FIRST_BUFFER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a listing waits for the daemon to answer.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Whose audio a capture records.
#[derive(Clone, Debug)]
pub(super) enum Target {
	/// Other processes' playback across all outputs.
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
				return Err(Error::Capture(format!(
					"no audio from PipeWire within {FIRST_BUFFER_TIMEOUT:?}"
				)));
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
		// Own the links. Keep delivering silence even with nothing linked.
		*pw::keys::NODE_AUTOCONNECT => "false",
		*pw::keys::NODE_DONT_RECONNECT => "true",
		*pw::keys::NODE_WANT_DRIVER => "true",
		*pw::keys::NODE_ALWAYS_PROCESS => "true",
	};
	if matches!(source, Source::System) {
		// Without a session manager nobody else configures the input ports.
		// This also lets the graph's dummy driver clock an empty capture.
		props.insert("adapter.auto-port-config", "{ mode = dsp position = preserve }");
		// Let WirePlumber use those ports as-is. Reconfiguring an already
		// running adapter suspends it until the next graph change.
		props.insert("item.features.no-format", "true");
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
		.connect(
			spa::utils::Direction::Input,
			None,
			pw::stream::StreamFlags::MAP_BUFFERS,
			&mut params,
		)
		.map_err(|e| err("connect PipeWire stream", e))?;

	let registry = core.get_registry_rc().map_err(|e| err("PipeWire registry", e))?;
	let (app, mut exit) = match source {
		Source::System => (None, None),
		Source::App { id, app, exit } => (Some((id, app)), Some(exit)),
	};
	let follow = Follow::new(
		app.as_ref().map(|(_, app)| app.clone()),
		core.clone(),
		registry.clone(),
		stream.clone(),
	);
	let _registry = follow.listen(&registry);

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

/// One playback stream, its output ports and the subscription that tells
/// a real player from the output half of a virtual filter.
struct Playback {
	client: u32,
	direct: bool,
	outputs: HashSet<u32>,
	_binding: Option<(pw::node::NodeListener, pw::node::Node)>,
}

struct Client {
	/// None until the first info. An error becomes false when logged for
	/// the first playback node, so one client can't flood the log.
	member: Option<Result<bool, &'static str>>,
	pending: HashSet<u32>,
	_binding: (pw::client::ClientListener, pw::client::Client),
}

/// Only two inputs belong to us. A port event checks those two, a node
/// update its own ports, and a client's initial info just its own streams.
/// Only replacing our own stereo inputs needs all playback ports again.
#[derive(Default)]
struct Ports {
	inputs: [Option<u32>; 2],
	outputs: HashMap<u32, (u32, Side)>,
	links: HashMap<(u32, u32), pw::link::Link>,
	link_ids: HashMap<u32, (u32, u32)>,
	/// The link factory can remove a failed link without removing its ports.
	/// Revisit those outputs on independent changes, never on our own link
	/// events (which could feed a persistent failure back into itself).
	disconnected: BTreeSet<u32>,
}

struct Follow {
	inner: Rc<RefCell<Graph>>,
}

struct Graph {
	app: Option<Application>,
	recorder: Option<Recorder>,
	core: pw::core::CoreRc,
	registry: pw::registry::RegistryRc,
	stream: pw::stream::StreamRc,
	nodes: HashMap<u32, Playback>,
	clients: HashMap<u32, Client>,
	ports: Ports,
	warnings: usize,
}

impl Follow {
	fn new(
		app: Option<Application>,
		core: pw::core::CoreRc,
		registry: pw::registry::RegistryRc,
		stream: pw::stream::StreamRc,
	) -> Self {
		Self {
			inner: Rc::new(RefCell::new(Graph {
				app,
				recorder: None,
				core,
				registry,
				stream,
				nodes: HashMap::new(),
				clients: HashMap::new(),
				ports: Ports::default(),
				warnings: 0,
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

type Global<'a> = pw::registry::GlobalObject<&'a spa::utils::dict::DictRef>;

impl Graph {
	fn added(this: &Rc<RefCell<Self>>, global: &Global<'_>) {
		let Some(props) = global.props else { return };
		let id = global.id;
		let number = |key| props.get(key).and_then(|value| value.parse::<u32>().ok());
		if matches!(
			global.type_,
			pw::types::ObjectType::Client | pw::types::ObjectType::Node | pw::types::ObjectType::Port
		) {
			let mut graph = this.borrow_mut();
			// One stereo pair per event, independent of the size of the graph.
			for _ in 0..graph.ports.inputs.len() {
				let Some(output) = graph.ports.disconnected.pop_first() else {
					break;
				};
				graph.update_port(output);
			}
		}
		match global.type_ {
			pw::types::ObjectType::Client => Self::bind_client(this, global),
			pw::types::ObjectType::Node if props.get(*pw::keys::MEDIA_CLASS) == Some("Stream/Output/Audio") => {
				Self::bind_node(this, global, props);
			}
			// JACK's default Duplex/DSP node has no playback class. It
			// could be a mixer or microphone relay with arbitrary routing.
			pw::types::ObjectType::Node
				if props.get(*pw::keys::CLIENT_API) == Some("jack")
					&& props.get(*pw::keys::MEDIA_TYPE) == Some("Audio") =>
			{
				this.borrow_mut()
					.warn(props.get(*pw::keys::NODE_NAME), "JACK node without a playback class");
			}
			pw::types::ObjectType::Port => {
				let (Some(node), Some(channel)) = (number(*pw::keys::NODE_ID), props.get(*pw::keys::AUDIO_CHANNEL))
				else {
					return;
				};
				let mut graph = this.borrow_mut();
				match props.get(*pw::keys::PORT_DIRECTION) {
					Some("in") if node == graph.stream.node_id() => {
						let side = match channel {
							"FL" => 0,
							"FR" => 1,
							_ => return,
						};
						graph.ports.inputs[side] = Some(id);
						for output in graph.ports.outputs.keys().copied().collect::<Vec<_>>() {
							graph.update_port(output);
						}
					}
					Some("out") if matches!(props.get(*pw::keys::PORT_MONITOR), None | Some("false" | "0")) => {
						let Some(side) = linux::side(channel) else { return };
						let Some(playback) = graph.nodes.get_mut(&node) else {
							return;
						};
						playback.outputs.insert(id);
						graph.ports.outputs.insert(id, (node, side));
						graph.update_port(id);
					}
					_ => {}
				}
			}
			pw::types::ObjectType::Link => {
				let (Some(output), Some(input)) =
					(number(*pw::keys::LINK_OUTPUT_PORT), number(*pw::keys::LINK_INPUT_PORT))
				else {
					return;
				};
				let mut graph = this.borrow_mut();
				if graph.ports.links.contains_key(&(output, input)) {
					graph.ports.link_ids.insert(id, (output, input));
				} else if !graph.ports.inputs.contains(&Some(input)) {
					// A new route, e.g. after a move to a different sink.
					graph.update_port(output);
				}
			}
			_ => {}
		}
	}

	fn bind_node(this: &Rc<RefCell<Self>>, global: &Global<'_>, props: &spa::utils::dict::DictRef) {
		let id = global.id;
		let mut graph = this.borrow_mut();
		let name = props
			.get(*pw::keys::APP_NAME)
			.or_else(|| props.get(*pw::keys::NODE_NAME));
		let Some(client) = props.get(*pw::keys::CLIENT_ID).and_then(|id| id.parse::<u32>().ok()) else {
			graph.warn(name, "no playback client");
			return;
		};
		let Some(owner) = graph.clients.get_mut(&client) else {
			graph.warn(name, "unavailable playback client");
			return;
		};
		let member = owner.member;
		if let Some(Err(reason)) = member {
			owner.member = Some(Ok(false));
			graph.warn(name, reason);
			return;
		}
		if member == Some(Ok(false)) {
			return;
		}
		// Only the full NodeInfo has node.virtual and node.link-group.
		// Do not link even briefly before it arrives.
		let binding = if graph.app.is_none() {
			let Ok(node) = graph.registry.bind::<pw::node::Node, _>(global) else {
				graph.warn(name, "cannot inspect playback node");
				return;
			};
			let weak = Rc::downgrade(this);
			let listener = node
				.add_listener_local()
				.info(move |info| {
					let Some(graph) = weak.upgrade() else { return };
					let Some(props) = info.props() else { return };
					if !info.change_mask().contains(pw::node::NodeChangeMask::PROPS) {
						return;
					}
					let direct = direct_playback(|key| props.get(key));
					let mut graph = graph.borrow_mut();
					if let Some(node) = graph.nodes.get_mut(&id)
						&& node.direct != direct
					{
						node.direct = direct;
						graph.update_node(id);
					}
				})
				.register();
			Some((listener, node))
		} else {
			None
		};
		if member.is_none() {
			graph.clients.get_mut(&client).unwrap().pending.insert(id);
		}
		graph.nodes.insert(
			id,
			Playback {
				client,
				direct: binding.is_none(),
				outputs: HashSet::new(),
				_binding: binding,
			},
		);
	}

	fn bind_client(this: &Rc<RefCell<Self>>, global: &Global<'_>) {
		let id = global.id;
		let mut graph = this.borrow_mut();
		// The daemon binds our connection before sending the registry. Read
		// its own credentials in the same namespace as every other peer.
		if graph.app.is_none() && graph.recorder.is_none()
			// SAFETY: the live core owns this client proxy for its whole lifetime.
			&& id == unsafe { pw::sys::pw_proxy_get_bound_id(pw::sys::pw_core_get_client(graph.core.as_raw_ptr()).cast()) }
		{
			graph.recorder = global
				.props
				.and_then(|p| p.get("pipewire.sec.pid")?.parse().ok())
				.filter(|&pid| pid > 0)
				.map(Recorder::new);
		}

		let Ok(client) = graph.registry.bind::<pw::client::Client, _>(global) else {
			return;
		};
		let weak = Rc::downgrade(this);
		let listener = client
			.add_listener_local()
			.info(move |info| {
				let Some(graph) = weak.upgrade() else { return };
				let Some(props) = info.props() else { return };
				let mut graph = graph.borrow_mut();
				// Classify once at connection time, while ancestry is still visible.
				if graph.clients.get(&id).is_none_or(|client| client.member.is_some()) {
					return;
				}
				let result = match &graph.app {
					Some(app) => Ok(Owner::from_props(|key| props.get(key)).is_some_and(|owner| app.owns(&owner))),
					None => graph
						.recorder
						.as_ref()
						.ok_or("unknown PipeWire recorder PID")
						.and_then(|recorder| recorder.includes(|key| props.get(key))),
				};
				let client = graph.clients.get_mut(&id).unwrap();
				client.member = Some(result);
				let pending = std::mem::take(&mut client.pending);
				if pending.is_empty() {
					return;
				}
				match result {
					Ok(true) => {
						for node in pending {
							graph.update_node(node);
						}
					}
					Ok(false) => {}
					Err(reason) => {
						client.member = Some(Ok(false));
						graph.warn(props.get(*pw::keys::APP_NAME), reason);
					}
				}
			})
			.register();
		graph.clients.insert(
			id,
			Client {
				member: None,
				pending: HashSet::new(),
				_binding: (listener, client),
			},
		);
	}

	fn warn(&mut self, name: Option<&str>, reason: &str) {
		// One default pipewire-pulse server's worth of distinct clients
		// (module-protocol-pulse/server.c MAX_CLIENTS), even under churn.
		const LIMIT: usize = 64;
		if self.app.is_some() || self.warnings >= LIMIT {
			return;
		}
		self.warnings += 1;
		tracing::warn!(client = ?name.unwrap_or("unknown"), reason, "omitting playback from PipeWire system audio");
		if self.warnings == LIMIT {
			tracing::warn!("suppressing further PipeWire ownership warnings for this capture");
		}
	}

	fn removed(&mut self, id: u32) {
		if let Some(link) = self.ports.link_ids.remove(&id)
			&& self.ports.links.remove(&link).is_some()
		{
			self.ports.disconnected.insert(link.0);
		}
		if let Some((node, _)) = self.ports.outputs.remove(&id) {
			self.ports.disconnected.remove(&id);
			if let Some(node) = self.nodes.get_mut(&node) {
				node.outputs.remove(&id);
			}
			for input in self.ports.inputs.into_iter().flatten() {
				self.ports.links.remove(&(id, input));
			}
		}
		for input in &mut self.ports.inputs {
			if *input == Some(id) {
				*input = None;
				self.ports.links.retain(|&(_, port), _| port != id);
			}
		}
		if let Some(node) = self.nodes.remove(&id)
			&& let Some(client) = self.clients.get_mut(&node.client)
		{
			client.pending.remove(&id);
		}
		self.clients.remove(&id);
	}

	fn update_node(&mut self, id: u32) {
		if let Some(node) = self.nodes.get(&id) {
			for output in node.outputs.iter().copied().collect::<Vec<_>>() {
				self.update_port(output);
			}
		}
	}

	fn update_port(&mut self, output: u32) {
		self.ports.disconnected.remove(&output);
		let Some(&(node, side)) = self.ports.outputs.get(&output) else {
			return;
		};
		let Some(playback) = self.nodes.get(&node) else { return };
		let follow = playback.direct
			&& self
				.clients
				.get(&playback.client)
				.is_some_and(|client| client.member == Some(Ok(true)));
		for (index, input) in self.ports.inputs.into_iter().enumerate() {
			let Some(input) = input else { continue };
			if !follow || matches!((side, index), (Side::Left, 1) | (Side::Right, 0)) {
				self.ports.links.remove(&(output, input));
				continue;
			}
			if self.ports.links.contains_key(&(output, input)) {
				continue;
			}
			let props = pw::properties::properties! {
				*pw::keys::LINK_OUTPUT_NODE => node.to_string(),
				*pw::keys::LINK_OUTPUT_PORT => output.to_string(),
				*pw::keys::LINK_INPUT_NODE => self.stream.node_id().to_string(),
				*pw::keys::LINK_INPUT_PORT => input.to_string(),
				*pw::keys::OBJECT_LINGER => "false",
			};
			match self.core.create_object::<pw::link::Link>("link-factory", &props) {
				Ok(link) => {
					self.ports.links.insert((output, input), link);
				}
				Err(error) => tracing::warn!(%error, node, "could not link a playback stream"),
			}
		}
	}
}

/// Loopback, echo-cancel and combine-stream also expose Stream/Output/Audio.
/// Their virtual, internally linked playback halves would replay a mix or mic.
fn direct_playback<'a>(prop: impl Fn(&str) -> Option<&'a str>) -> bool {
	prop("media.class") == Some("Stream/Output/Audio")
		&& prop("node.link-group").is_none()
		&& ["node.virtual", "stream.monitor", "stream.capture.sink"]
			.iter()
			.all(|key| matches!(prop(key), None | Some("false" | "0")))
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
	let globals: Rc<RefCell<Vec<pw::registry::GlobalObject<pw::properties::PropertiesBox>>>> = Rc::default();
	let _listener = registry
		.add_listener_local()
		.global({
			let globals = globals.clone();
			move |global| globals.borrow_mut().push(global.to_owned())
		})
		.register();
	roundtrip(&mainloop, &core)?;

	for global in globals.borrow().iter() {
		let Some(props) = &global.props else { continue };
		if global.type_ == pw::types::ObjectType::Node
			&& props.get(*pw::keys::MEDIA_CLASS) == Some("Stream/Output/Audio")
			&& let Some(client) = props.get(*pw::keys::CLIENT_ID).and_then(|id| id.parse().ok())
		{
			nodes.borrow_mut().push(client);
		}
	}
	for global in globals.borrow().iter() {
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

	mod system;

	/// An empty system capture still delivers buffers at the requested rate.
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
