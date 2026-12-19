//! Hosting a CLAP plugin through clack.

use std::ffi::CString;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::Sender;

use clack_extensions::audio_ports::{AudioPortInfoBuffer, PluginAudioPorts};
use clack_extensions::gui::{GuiApiType, GuiConfiguration, GuiSize, HostGui, HostGuiImpl, PluginGui};
use clack_extensions::latency::PluginLatency;
use clack_extensions::params::{
	HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags, PluginParams,
};
#[cfg(target_os = "linux")]
use clack_extensions::posix_fd::{FdFlags, HostPosixFd, HostPosixFdImpl, PluginPosixFd};
use clack_extensions::state::{HostState, HostStateImpl, PluginState};
#[cfg(target_os = "linux")]
use clack_extensions::timer::{HostTimer, HostTimerImpl, PluginTimer, TimerId};
use clack_host::prelude::*;

use super::super::state::{Parts, State};
use super::events::{Events, Window};
#[cfg(target_os = "linux")]
use super::events::{Fired, Interest, Registry};
use super::{Audio, Context, Notify, Opened, Plugin, Setup, Task, Work, check_channels, deinterleave, interleave};

/// The windowing API an editor uses on this platform.
#[cfg(target_os = "macos")]
const API: GuiApiType<'static> = GuiApiType::COCOA;
#[cfg(windows)]
const API: GuiApiType<'static> = GuiApiType::WIN32;
#[cfg(not(any(target_os = "macos", windows)))]
const API: GuiApiType<'static> = GuiApiType::X11;

/// The host side of the plugin's callbacks.
pub(super) struct Handlers;

impl HostHandlers for Handlers {
	type Shared<'a> = Shared;
	type MainThread<'a> = MainThread;
	type AudioProcessor<'a> = ();

	fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Self::Shared<'_>) {
		builder.register::<HostState>();
		builder.register::<HostParams>();
		builder.register::<HostGui>();
		#[cfg(target_os = "linux")]
		{
			builder.register::<HostTimer>();
			builder.register::<HostPosixFd>();
		}
	}
}

/// What the plugin may ask from any thread, which goes to the main or audio thread.
pub(super) struct Shared {
	notify: Notify,
	work: Sender<Work>,
	/// The editor opening or open, whose id the plugin's editor callbacks carry.
	editor: Mutex<Option<u64>>,
}

impl Shared {
	fn editor(&self) -> Option<u64> {
		*self.editor.lock().expect("not poisoned")
	}
}

impl SharedHandler<'_> for Shared {
	/// Never honored: a plugin keeps its configuration until the chain sets it again.
	fn request_restart(&self) {}

	/// Nothing to do: the host processes every block the chain sends regardless.
	fn request_process(&self) {}

	fn request_callback(&self) {
		self.notify.send(Task::Callback);
	}
}

impl HostGuiImpl for Shared {
	fn resize_hints_changed(&self) {}

	fn request_resize(&self, size: GuiSize) -> Result<(), HostError> {
		let id = self.editor().ok_or(HostError::Message("no editor is open"))?;
		self.notify.send(Task::Resize {
			id,
			width: size.width,
			height: size.height,
		});
		Ok(())
	}

	fn request_show(&self) -> Result<(), HostError> {
		Ok(())
	}

	fn request_hide(&self) -> Result<(), HostError> {
		Ok(())
	}

	fn closed(&self, _was_destroyed: bool) {
		if let Some(id) = self.editor() {
			self.notify.send(Task::EditorClosed(id));
		}
	}
}

impl HostParamsImplShared for Shared {
	fn request_flush(&self) {
		// Gone only once the audio thread failed, which it reports.
		let _ = self.work.send(Work::Flush);
	}
}

/// What the plugin asks on the main thread.
pub(super) struct MainThread {
	#[cfg(target_os = "linux")]
	registry: Registry,
}

impl MainThreadHandler<'_> for MainThread {}

impl HostStateImpl for MainThread {
	/// Nothing to do: the chain reads the settings when it wants them.
	fn mark_dirty(&self) {}
}

impl HostParamsImplMainThread for MainThread {
	/// Nothing to do: the host shows no parameters of its own.
	fn rescan(&self, _flags: ParamRescanFlags) {}

	fn clear(&self, _param_id: ClapId, _flags: ParamClearFlags) {}
}

#[cfg(target_os = "linux")]
impl HostTimerImpl for MainThread {
	fn register_timer(&self, period_ms: u32) -> Result<TimerId, HostError> {
		Ok(TimerId(
			self.registry.timer(std::time::Duration::from_millis(period_ms.into())),
		))
	}

	fn unregister_timer(&self, timer_id: TimerId) -> Result<(), HostError> {
		match self.registry.cancel(timer_id.0) {
			true => Ok(()),
			false => Err(HostError::Message("no such timer")),
		}
	}
}

#[cfg(target_os = "linux")]
impl HostPosixFdImpl for MainThread {
	fn register_fd(&self, fd: std::os::fd::RawFd, flags: FdFlags) -> Result<(), HostError> {
		match self.registry.watch(fd, interest(flags)) {
			true => Ok(()),
			false => Err(HostError::Message("the descriptor is already registered")),
		}
	}

	fn modify_fd(&self, fd: std::os::fd::RawFd, flags: FdFlags) -> Result<(), HostError> {
		match self.registry.modify(fd, interest(flags)) {
			true => Ok(()),
			false => Err(HostError::Message("the descriptor is not registered")),
		}
	}

	fn unregister_fd(&self, fd: std::os::fd::RawFd) -> Result<(), HostError> {
		match self.registry.unwatch(fd) {
			true => Ok(()),
			false => Err(HostError::Message("the descriptor is not registered")),
		}
	}
}

#[cfg(target_os = "linux")]
fn interest(flags: FdFlags) -> Interest {
	Interest {
		read: flags.contains(FdFlags::READ),
		write: flags.contains(FdFlags::WRITE),
		error: flags.contains(FdFlags::ERROR),
	}
}

/// Planar buffers for every port in one direction, one plane per channel.
type Ports = Vec<Vec<Vec<f32>>>;

pub(super) fn open(
	path: &Path,
	id: Option<&str>,
	setup: &Setup,
	state: Option<&State>,
	context: &Context,
) -> Result<Opened<Clap>, String> {
	// SAFETY: loading a CLAP library runs the plugin's own code, which nothing can
	// check. That is why only this throwaway host process loads it: a plugin that
	// misbehaves takes down the host, never the chain.
	let entry = unsafe { PluginEntry::load(path) }.map_err(|error| format!("loading {}: {error}", path.display()))?;
	let factory = entry
		.get_plugin_factory()
		.ok_or_else(|| format!("{} has no plugin factory", path.display()))?;

	let mut ids = Vec::new();
	let mut found = None;
	for descriptor in factory.plugin_descriptors() {
		let Some(plugin_id) = descriptor.id() else { continue };
		let text = plugin_id.to_string_lossy();
		if found.is_none() && id.is_none_or(|id| id == text) {
			let name = descriptor
				.name()
				.map_or_else(|| text.to_string(), |name| name.to_string_lossy().into());
			found = Some((plugin_id.to_owned(), name));
		}
		ids.push(text.into_owned());
	}
	let (plugin_id, name): (CString, String) = found.ok_or_else(|| match id {
		Some(id) => format!("{} has no CLAP plugin {id:?}; it offers {ids:?}", path.display()),
		None => format!("{} offers no CLAP plugins", path.display()),
	})?;

	let info = HostInfo::new(
		"moq-audio",
		"moq",
		"https://github.com/moq-dev/moq",
		env!("CARGO_PKG_VERSION"),
	)
	.map_err(|error| format!("describing the host: {error}"))?;
	let shared = Shared {
		notify: context.notify.clone(),
		work: context.work.clone(),
		editor: Mutex::new(None),
	};
	let main = MainThread {
		#[cfg(target_os = "linux")]
		registry: context.registry.clone(),
	};
	let mut instance = PluginInstance::<Handlers>::new(|_| shared, |_| main, &entry, &plugin_id, &info)
		.map_err(|error| format!("instantiating {name}: {error}"))?;

	let (inputs, outputs) = ports(&mut instance, setup).map_err(|error| format!("{name}: {error}"))?;

	let handle = instance.plugin_handle();
	let settings = handle.get_extension::<PluginState>();
	let gui = handle.get_extension::<PluginGui>();
	if let Some(state) = state {
		let Parts::Clap(stream) = state.parts() else {
			return Err("a VST3 plugin's settings cannot load into a CLAP plugin".into());
		};
		let settings = settings.ok_or_else(|| format!("{name} keeps no settings to load"))?;
		settings
			.load(&handle, &mut &stream[..])
			.map_err(|_| format!("{name} refused its saved settings"))?;
	}

	let config = PluginAudioConfiguration {
		sample_rate: setup.sample_rate.into(),
		min_frames_count: 1,
		max_frames_count: setup.max_frames,
	};
	let processor = instance
		.activate(|_, _| (), config)
		.map_err(|error| format!("activating {name}: {error}"))?;
	// CLAP asks for latency once active; a plugin without the extension adds none.
	let handle = instance.plugin_handle();
	let latency = handle
		.get_extension::<PluginLatency>()
		.map_or(0, |extension| extension.get(&handle));
	let processor = match processor.start_processing() {
		Ok(processor) => processor,
		Err(error) => {
			let message = format!("starting {name}: {error}");
			instance.deactivate(error.into_stopped_processor());
			return Err(message);
		}
	};

	let audio = ClapAudio {
		channels: setup.channels as usize,
		input_ports: AudioPorts::with_capacity(inputs.iter().map(Vec::len).sum(), inputs.len()),
		output_ports: AudioPorts::with_capacity(outputs.iter().map(Vec::len).sum(), outputs.len()),
		inputs,
		outputs,
		processor,
		events: EventBuffer::new(),
	};
	#[cfg(target_os = "linux")]
	let (timer, posix_fd) = {
		let handle = instance.plugin_handle();
		(
			handle.get_extension::<PluginTimer>(),
			handle.get_extension::<PluginPosixFd>(),
		)
	};
	Ok(Opened {
		plugin: Clap {
			instance,
			name: name.clone(),
			settings,
			gui,
			editor: None,
			#[cfg(target_os = "linux")]
			timer,
			#[cfg(target_os = "linux")]
			posix_fd,
		},
		audio,
		name,
		latency,
	})
}

/// Allocate planes for every port the plugin declares, after checking that its
/// main ports (the first of each direction, as CLAP defines them) map onto the source.
fn ports(instance: &mut PluginInstance<Handlers>, setup: &Setup) -> Result<(Ports, Ports), String> {
	let handle = instance.plugin_handle();
	let extension = handle
		.get_extension::<PluginAudioPorts>()
		.ok_or("the plugin does not declare its audio ports")?;
	let mut buffer = AudioPortInfoBuffer::new();
	let mut direction = |is_input: bool| -> Result<Ports, String> {
		let label = if is_input { "input" } else { "output" };
		let count = extension.count(&handle, is_input);
		if count == 0 {
			return Err(format!("the plugin has no audio {label}"));
		}
		(0..count)
			.map(|index| {
				let info = extension
					.get(&handle, index, is_input, &mut buffer)
					.ok_or_else(|| format!("the plugin did not describe {label} port {index}"))?;
				if index == 0 {
					if info.channel_count == 0 {
						return Err(format!("the plugin's main {label} has no channels"));
					}
					check_channels(setup.channels, info.channel_count)?;
				}
				let planes = (0..info.channel_count)
					.map(|_| Vec::with_capacity(setup.max_frames as usize))
					.collect();
				Ok(planes)
			})
			.collect()
	};
	Ok((direction(true)?, direction(false)?))
}

/// An active CLAP plugin's main-thread side.
pub(super) struct Clap {
	instance: PluginInstance<Handlers>,
	/// The editor window's title.
	name: String,
	settings: Option<PluginState>,
	gui: Option<PluginGui>,
	editor: Option<Editor>,
	#[cfg(target_os = "linux")]
	timer: Option<PluginTimer>,
	#[cfg(target_os = "linux")]
	posix_fd: Option<PluginPosixFd>,
}

/// An open editor: the plugin's own floating window, or one of ours it embeds into.
struct Editor {
	gui: PluginGui,
	/// The window the plugin embeds into, or `None` when it floats its own.
	window: Option<Window>,
}

impl Clap {
	/// Tag the plugin's editor callbacks with editor `id`, or drop them when `None`.
	fn tag(&self, id: Option<u64>) {
		self.instance
			.access_shared_handler(|shared| *shared.editor.lock().expect("not poisoned") = id);
	}

	/// Open a floating editor, or failing that, an embedded one.
	fn create(&mut self, gui: PluginGui, events: &mut Events) -> Result<Editor, String> {
		let handle = self.instance.plugin_handle();
		let floating = GuiConfiguration {
			api_type: API,
			is_floating: true,
		};
		let embedded = GuiConfiguration {
			api_type: API,
			is_floating: false,
		};
		if gui.is_api_supported(&handle, floating) {
			gui.create(&handle, floating)
				.map_err(|error| format!("opening the editor: {error}"))?;
			let title = CString::new(self.name.replace('\0', "")).unwrap_or_default();
			gui.suggest_title(&handle, &title);
			return Ok(Editor { gui, window: None });
		}
		if !gui.is_api_supported(&handle, embedded) {
			return Err(format!(
				"the plugin's editor needs a windowing API other than {}",
				API.0.to_string_lossy()
			));
		}
		gui.create(&handle, embedded)
			.map_err(|error| format!("opening the editor: {error}"))?;
		let size = gui.get_size(&handle).unwrap_or(GuiSize {
			width: 640,
			height: 480,
		});
		let window = match events.window(&self.name, size.width, size.height) {
			Ok(window) => window,
			Err(error) => {
				gui.destroy(&handle);
				return Err(error);
			}
		};
		#[cfg(target_os = "linux")]
		let parent = clack_extensions::gui::Window::from_x11_handle(window.id().into());
		#[cfg(not(target_os = "linux"))]
		let parent = clack_extensions::gui::Window::from_generic_ptr(API, window.parent());
		// SAFETY: the window outlives the plugin's editor, which `close_editor` destroys first.
		if let Err(error) = unsafe { gui.set_parent(&handle, parent) } {
			gui.destroy(&handle);
			return Err(format!("embedding the editor: {error}"));
		}
		Ok(Editor {
			gui,
			window: Some(window),
		})
	}
}

impl Plugin for Clap {
	type Audio = ClapAudio;

	fn save(&mut self) -> Result<Option<State>, String> {
		let Some(settings) = self.settings else { return Ok(None) };
		let mut stream = Vec::new();
		settings
			.save(&self.instance.plugin_handle(), &mut stream)
			.map_err(|_| format!("{} failed to save its settings", self.name))?;
		State::clap(&stream).map(Some)
	}

	fn open_editor(&mut self, id: u64, events: &mut Events) -> Result<(), String> {
		let gui = self.gui.ok_or("the plugin has no editor")?;
		events.start()?;
		// Before the plugin can call back, which it may as it shows.
		self.tag(Some(id));
		let editor = self.create(gui, events).and_then(|editor| {
			let handle = self.instance.plugin_handle();
			match gui.show(&handle) {
				Ok(()) => Ok(editor),
				Err(error) => {
					gui.destroy(&handle);
					Err(format!("showing the editor: {error}"))
				}
			}
		});
		match editor {
			Ok(editor) => {
				self.editor = Some(editor);
				Ok(())
			}
			Err(error) => {
				self.tag(None);
				Err(error)
			}
		}
	}

	fn close_editor(&mut self) {
		let Some(editor) = self.editor.take() else { return };
		// Whatever the plugin says of this editor from here on is stale.
		self.tag(None);
		// The plugin's view goes before the window it sits in.
		editor.gui.destroy(&self.instance.plugin_handle());
		drop(editor.window);
	}

	fn editor_closed(&self) -> bool {
		self.editor
			.as_ref()
			.and_then(|editor| editor.window.as_ref())
			.is_some_and(Window::closed)
	}

	fn callback(&mut self) {
		self.instance.call_on_main_thread_callback();
	}

	fn resize(&mut self, width: u32, height: u32) {
		let Some(Editor {
			gui,
			window: Some(window),
		}) = &mut self.editor
		else {
			return;
		};
		window.resize(width, height);
		let _ = gui.set_size(&self.instance.plugin_handle(), GuiSize { width, height });
	}

	#[cfg(target_os = "linux")]
	fn fired(&mut self, fired: Fired) {
		let handle = self.instance.plugin_handle();
		match fired {
			Fired::Fd(fd, interest) => {
				let Some(posix_fd) = self.posix_fd else { return };
				let mut flags = FdFlags::empty();
				flags.set(FdFlags::READ, interest.read);
				flags.set(FdFlags::WRITE, interest.write);
				flags.set(FdFlags::ERROR, interest.error);
				posix_fd.on_fd(&handle, fd, flags);
			}
			Fired::Timer(id) => {
				if let Some(timer) = self.timer {
					timer.on_timer(&handle, TimerId(id));
				}
			}
		}
	}

	fn close(mut self, stopped: StoppedPluginAudioProcessor<Handlers>) {
		self.close_editor();
		// clack leaks an instance whose processor is still alive, so deactivate
		// before the instance itself is destroyed.
		self.instance.deactivate(stopped);
	}
}

/// An active, processing CLAP plugin's audio side.
pub(super) struct ClapAudio {
	/// The source's interleaved channel count.
	channels: usize,
	/// The planar buffers for each port; port 0 is the main one, and the rest
	/// (side chains, auxiliary outputs) carry silence in and are dropped out.
	inputs: Ports,
	outputs: Ports,
	input_ports: AudioPorts,
	output_ports: AudioPorts,
	processor: StartedPluginAudioProcessor<Handlers>,
	/// The plugin's output events from the latest block or flush, which tell
	/// a host showing the plugin's parameters what changed. This one shows
	/// none, and reads the settings when the chain asks.
	events: EventBuffer,
}

impl Audio for ClapAudio {
	type Stopped = StoppedPluginAudioProcessor<Handlers>;

	fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), String> {
		let frames = input.len() / self.channels;

		deinterleave(input, self.channels, &mut self.inputs[0]);
		for plane in self.inputs.iter_mut().skip(1).chain(&mut self.outputs).flatten() {
			plane.clear();
			plane.resize(frames, 0.0);
		}

		let audio_inputs = self
			.input_ports
			.with_input_buffers(self.inputs.iter_mut().map(|port| AudioPortBuffer {
				latency: 0,
				channels: AudioPortBufferType::f32_input_only(port.iter_mut().map(InputChannel::variable)),
			}));
		let mut audio_outputs = self
			.output_ports
			.with_output_buffers(self.outputs.iter_mut().map(|port| AudioPortBuffer {
				latency: 0,
				channels: AudioPortBufferType::f32_output_only(port.iter_mut().map(Vec::as_mut_slice)),
			}));
		// Every status but an error just advises whether the plugin may sleep, and
		// the host keeps processing whatever the chain sends regardless.
		self.processor
			.process(
				&audio_inputs,
				&mut audio_outputs,
				&InputEvents::empty(),
				&mut OutputEvents::from_buffer(&mut self.events),
				None,
				None,
			)
			.map_err(|error| format!("processing: {error}"))?;

		interleave(&self.outputs[0], self.channels, output);
		self.events.clear();
		Ok(())
	}

	fn flush(&mut self) -> Result<(), String> {
		let mut handle = self.processor.plugin_handle();
		if let Some(params) = handle.get_extension::<PluginParams>() {
			params.flush_active(
				&mut handle,
				&InputEvents::empty(),
				&mut OutputEvents::from_buffer(&mut self.events),
			);
		}
		self.events.clear();
		Ok(())
	}

	fn stop(self) -> Self::Stopped {
		self.processor.stop_processing()
	}
}

#[cfg(test)]
mod test;
