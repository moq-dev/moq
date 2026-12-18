//! Hosts one VST3 audio module through the raw COM bindings.

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::sync::mpsc::Sender;

use ::vst3::Steinberg::Vst::*;
use ::vst3::Steinberg::*;
use ::vst3::{Class, ComPtr, ComRef, ComWrapper, Interface};
use libloading::Library;

use super::super::state::{Parts, State};
use super::events::{Events, Window};
use super::{Audio, Context, Notify, Opened, Plugin, Setup, Task, Work, check_channels, deinterleave, interleave};

const AUDIO_MODULE: &str = "Audio Module Class";

/// The window type an editor embeds into on this platform.
#[cfg(target_os = "macos")]
const PLATFORM: FIDString = kPlatformTypeNSView;
#[cfg(windows)]
const PLATFORM: FIDString = kPlatformTypeHWND;
#[cfg(not(any(target_os = "macos", windows)))]
const PLATFORM: FIDString = kPlatformTypeX11EmbedWindowID;

pub(super) fn open(
	path: &Path,
	id: Option<&str>,
	setup: &Setup,
	state: Option<&State>,
	context: &Context,
) -> Result<Opened<Vst3>, String> {
	// Locals drop in reverse order, so an early return unwinds exactly what was set up.
	let module = Module::load(path)?;
	let factory = module.factory()?;
	let (cid, name) = find_class(&factory, path, id)?;

	let host = ComWrapper::new(HostApplication);
	let context_object = host
		.to_com_ptr::<FUnknown>()
		.ok_or("the host application has no FUnknown")?;

	let component: ComPtr<IComponent> = create(&factory, &cid).map_err(|error| format!("creating {name}: {error}"))?;
	// SAFETY: `component` is live and not yet initialized, and `context_object` outlives the component's use of it.
	check(
		unsafe { component.initialize(context_object.as_ptr()) },
		"IComponent::initialize",
	)?;
	let initialized = Initialized::new(&component);
	let processor = component
		.cast::<IAudioProcessor>()
		.ok_or_else(|| format!("{name} has no IAudioProcessor"))?;

	let controller = Controller::open(&factory, &component, &context_object)?;
	// The edit controller is a separate object, or the component itself.
	let edit = match &controller {
		Some(controller) => Some(controller.edit.clone()),
		None => component.cast::<IEditController>(),
	};
	let handler = ComWrapper::new(Handler {
		work: context.work.clone(),
		notify: context.notify.clone(),
	});
	if let Some(edit) = &edit {
		let handler = handler
			.to_com_ptr::<IComponentHandler>()
			.ok_or("the component handler has no IComponentHandler")?;
		// SAFETY: `edit` is live and initialized, and holds its own reference to the handler.
		unsafe { edit.setComponentHandler(handler.as_ptr()) };
	}
	match state {
		Some(state) => load(&component, edit.as_ref(), state).map_err(|error| format!("{name}: {error}"))?,
		None => {
			if let Some(controller) = &controller {
				sync(&component, &controller.edit)?;
			}
		}
	}

	let (inputs, outputs) = Buses::configure(&component, &processor, setup)?;

	// SAFETY: `processor` is live, initialized, and inactive.
	let sample32 = unsafe { processor.canProcessSampleSize(SymbolicSampleSizes_::kSample32 as _) };
	if sample32 != kResultTrue {
		return Err(format!("{name} does not process 32-bit samples ({sample32})"));
	}
	let mut process_setup = ProcessSetup {
		processMode: ProcessModes_::kRealtime as _,
		symbolicSampleSize: SymbolicSampleSizes_::kSample32 as _,
		maxSamplesPerBlock: setup.max_frames as i32,
		sampleRate: setup.sample_rate as f64,
	};
	// SAFETY: `processor` is live and inactive, and `process_setup` outlives the call.
	check(
		unsafe { processor.setupProcessing(&mut process_setup) },
		"IAudioProcessor::setupProcessing",
	)?;

	// SAFETY: `component` is live, initialized, and set up.
	check(unsafe { component.setActive(1) }, "IComponent::setActive")?;
	let active = Active(component.clone());

	// SAFETY: `processor` is live and active. Many plugins leave setProcessing unimplemented.
	let processing = unsafe { processor.setProcessing(1) };
	if processing != kResultOk && processing != kNotImplemented {
		return Err(format!("IAudioProcessor::setProcessing failed ({processing})"));
	}
	// SAFETY: `processor` is live and active, when VST3 reports latency.
	let latency = unsafe { processor.getLatencySamples() };

	Ok(Opened {
		audio: Vst3Audio {
			channels: setup.channels as usize,
			inputs,
			outputs,
			edits: Vec::new(),
			processing: Processing(processor),
		},
		plugin: Vst3 {
			name: name.clone(),
			editor: None,
			#[cfg(target_os = "linux")]
			run_loop: RunLoop {
				registry: context.registry.clone(),
				handlers: Rc::default(),
			},
			edit: edit.clone(),
			work: context.work.clone(),
			component,
			_active: active,
			_handler: handler,
			_controller: controller,
			_component: initialized,
			_context: context_object,
			_host: host,
			_factory: factory,
			_module: module,
		},
		name,
		latency,
	})
}

/// Load saved settings: the component's, which the controller then mirrors, then the controller's own.
fn load(component: &ComPtr<IComponent>, edit: Option<&ComPtr<IEditController>>, state: &State) -> Result<(), String> {
	let Parts::Vst3 {
		component: saved,
		controller: own,
	} = state.parts()
	else {
		return Err("a CLAP plugin's settings cannot load into a VST3 plugin".into());
	};
	let refused = |call: &str, result: tresult| format!("it refused its saved settings ({call}: {result})");
	// A component that saved nothing keeps its settings in the controller
	// alone, and may refuse to load any of its own.
	if !saved.is_empty() {
		// SAFETY: `component` is live and initialized, and the stream outlives the call.
		let result = Stream::reading(saved, |stream| unsafe { component.setState(stream) })?;
		if result != kResultOk {
			return Err(refused("IComponent::setState", result));
		}
	}
	let Some(edit) = edit else {
		// The controller's own settings live nowhere else, so dropping them is no load.
		return match own.is_empty() {
			true => Ok(()),
			false => Err("it has no edit controller for its saved controller settings".into()),
		};
	};
	if !saved.is_empty() {
		// SAFETY: `edit` is live and initialized, and the stream outlives the call.
		let result = Stream::reading(saved, |stream| unsafe { edit.setComponentState(stream) })?;
		if result != kResultOk && result != kNotImplemented {
			return Err(refused("IEditController::setComponentState", result));
		}
	}
	if !own.is_empty() {
		// SAFETY: as above.
		let result = Stream::reading(own, |stream| unsafe { edit.setState(stream) })?;
		// Unlike the component's settings it mirrors above, these exist only
		// here, so a controller that cannot take them refuses them.
		if result != kResultOk {
			return Err(refused("IEditController::setState", result));
		}
	}
	Ok(())
}

/// Hand the component's state to a separate controller.
fn sync(component: &ComPtr<IComponent>, edit: &ComPtr<IEditController>) -> Result<(), String> {
	// SAFETY: `component` is live, and the stream outlives the call.
	let Some(state) = Stream::writing(|stream| unsafe { component.getState(stream) }, "IComponent::getState")? else {
		return Ok(());
	};
	// SAFETY: `edit` is live and initialized, and the stream outlives the call.
	let result = Stream::reading(&state, |stream| unsafe { edit.setComponentState(stream) })?;
	if result == kNotImplemented {
		return Ok(());
	}
	check(result, "IEditController::setComponentState")
}

/// A loaded, active module's main-thread side. Fields drop in declaration
/// order, which is the VST3 teardown order once the audio side has stopped
/// processing: close the editor, deactivate, disconnect, terminate, release,
/// then exit and unload the module.
pub(super) struct Vst3 {
	/// The editor window's title.
	name: String,
	editor: Option<View>,
	#[cfg(target_os = "linux")]
	run_loop: RunLoop,
	edit: Option<ComPtr<IEditController>>,
	/// Where parameter values go to the processor.
	work: Sender<Work>,
	component: ComPtr<IComponent>,
	_active: Active,
	_handler: ComWrapper<Handler>,
	_controller: Option<Controller>,
	_component: Initialized,
	_context: ComPtr<FUnknown>,
	_host: ComWrapper<HostApplication>,
	_factory: ComPtr<IPluginFactory>,
	_module: Module,
}

impl Plugin for Vst3 {
	type Audio = Vst3Audio;

	fn save(&mut self) -> Result<Option<State>, String> {
		// SAFETY: the component is live, and the stream outlives the call.
		let component = Stream::writing(
			|stream| unsafe { self.component.getState(stream) },
			"IComponent::getState",
		)?;
		let controller = match &self.edit {
			// SAFETY: the controller is live, and the stream outlives the call.
			Some(edit) => Stream::writing(|stream| unsafe { edit.getState(stream) }, "IEditController::getState")?,
			None => None,
		};
		if component.is_none() && controller.is_none() {
			return Ok(None);
		}
		State::vst3(&component.unwrap_or_default(), &controller.unwrap_or_default()).map(Some)
	}

	/// A view resizes through its own frame and closes with its own window, so
	/// nothing it asks reaches a later editor, and the id goes unused.
	fn open_editor(&mut self, _id: u64, events: &mut Events) -> Result<(), String> {
		let edit = self.edit.as_ref().ok_or("the plugin has no editor")?;
		events.start()?;
		// SAFETY: `edit` is live and initialized; a view comes with one reference for us.
		let view =
			unsafe { ComPtr::from_raw(edit.createView(c"editor".as_ptr())) }.ok_or("the plugin has no editor")?;
		// SAFETY: `view` is live, and `PLATFORM` is a constant string.
		if unsafe { view.isPlatformTypeSupported(PLATFORM) } != kResultTrue {
			return Err("the plugin's editor does not embed in this platform's windows".into());
		}
		let mut rect = ViewRect {
			left: 0,
			top: 0,
			right: 640,
			bottom: 480,
		};
		// SAFETY: `view` is live, and `rect` outlives the call. A view that
		// keeps no size of its own leaves the default.
		unsafe { view.getSize(&mut rect) };
		let (width, height) = size(&rect);
		let window = Rc::new(RefCell::new(events.window(&self.name, width, height)?));
		let frame = ComWrapper::new(Frame {
			window: window.clone(),
			#[cfg(target_os = "linux")]
			run_loop: self.run_loop.clone(),
		});
		let frame = frame
			.to_com_ptr::<IPlugFrame>()
			.ok_or("the editor frame has no IPlugFrame")?;
		// SAFETY: `view` is live, and `View` keeps the frame alive until the view lets go of it.
		unsafe { view.setFrame(frame.as_ptr()) };
		let parent = window.borrow().parent();
		// SAFETY: `view` is live, and the window outlives it, since `View` removes the view first.
		let attached = unsafe { view.attached(parent, PLATFORM) };
		if attached != kResultOk {
			// SAFETY: `view` is live.
			unsafe { view.setFrame(ptr::null_mut()) };
			return Err(format!("IPlugView::attached failed ({attached})"));
		}
		self.editor = Some(View {
			view,
			_frame: frame,
			window,
		});
		Ok(())
	}

	fn close_editor(&mut self) {
		self.editor = None;
	}

	fn parameters(&mut self) {
		let Some(edit) = &self.edit else { return };
		// SAFETY: `edit` is live and initialized.
		let count = unsafe { edit.getParameterCount() };
		for index in 0..count {
			// SAFETY: a ParameterInfo is plain data, which the call fills in.
			let mut info: ParameterInfo = unsafe { std::mem::zeroed() };
			// SAFETY: `edit` is live, and `info` outlives the call.
			if unsafe { edit.getParameterInfo(index, &mut info) } != kResultOk
				|| info.flags & ParameterInfo_::ParameterFlags_::kIsReadOnly != 0
			{
				continue;
			}
			// SAFETY: `edit` is live.
			let value = unsafe { edit.getParamNormalized(info.id) };
			// Gone only once the audio thread failed, which it reports.
			let _ = self.work.send(Work::Edit { id: info.id, value });
		}
	}

	fn editor_closed(&self) -> bool {
		self.editor.as_ref().is_some_and(|view| view.window.borrow().closed())
	}

	#[cfg(target_os = "linux")]
	fn fired(&mut self, fired: super::events::Fired) {
		self.run_loop.fire(fired);
	}

	fn close(mut self, _stopped: ()) {
		self.close_editor();
	}
}

/// A view's size in pixels, or points on macOS.
fn size(rect: &ViewRect) -> (u32, u32) {
	let width = rect.right.saturating_sub(rect.left).max(1);
	let height = rect.bottom.saturating_sub(rect.top).max(1);
	(width as u32, height as u32)
}

/// An open editor: the plugin's view, attached to our window.
struct View {
	view: ComPtr<IPlugView>,
	/// Our own reference to the view's frame, which a plugin may hold without
	/// one of its own, so it outlives the view letting go of it.
	_frame: ComPtr<IPlugFrame>,
	window: Rc<RefCell<Window>>,
}

impl Drop for View {
	fn drop(&mut self) {
		// SAFETY: the view is live and attached; the frame and window go only after this.
		unsafe {
			self.view.removed();
			self.view.setFrame(ptr::null_mut());
		}
	}
}

/// The editor's frame, which resizes our window when the view asks.
struct Frame {
	window: Rc<RefCell<Window>>,
	#[cfg(target_os = "linux")]
	run_loop: RunLoop,
}

#[cfg(not(target_os = "linux"))]
impl Class for Frame {
	type Interfaces = (IPlugFrame,);
}

/// On Linux the frame is also the run loop a view's own timers and descriptors run on.
#[cfg(target_os = "linux")]
impl Class for Frame {
	type Interfaces = (IPlugFrame, Linux::IRunLoop);
}

impl IPlugFrameTrait for Frame {
	unsafe fn resizeView(&self, view: *mut IPlugView, new_size: *mut ViewRect) -> tresult {
		// SAFETY: the view passes itself and a size it owns for the call.
		let (Some(view), Some(rect)) = (unsafe { ComRef::from_raw(view) }, unsafe { new_size.as_mut() }) else {
			return kInvalidArgument;
		};
		let (width, height) = size(rect);
		// A view resizing again from inside its own resize finds the window busy, and keeps its size.
		let Ok(mut window) = self.window.try_borrow_mut() else {
			return kResultFalse;
		};
		window.resize(width, height);
		drop(window);
		// SAFETY: the view is live, and VST3 has the host confirm the size through onSize.
		unsafe { view.onSize(rect) }
	}
}

/// The descriptors and timers a Linux view asked the host's loop to run.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct RunLoop {
	registry: super::events::Registry,
	handlers: Rc<RefCell<Handlers>>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct Handlers {
	fds: Vec<(std::os::fd::RawFd, ComPtr<Linux::IEventHandler>)>,
	timers: Vec<(u32, ComPtr<Linux::ITimerHandler>)>,
}

#[cfg(target_os = "linux")]
impl RunLoop {
	/// Run the handler the descriptor or timer belongs to.
	fn fire(&self, fired: super::events::Fired) {
		use super::events::Fired;
		use ::vst3::Steinberg::Linux::{IEventHandlerTrait, ITimerHandlerTrait};
		// Cloned out first: a handler may register or unregister as it runs.
		match fired {
			Fired::Fd(fd, _) => {
				let handler = self
					.handlers
					.borrow()
					.fds
					.iter()
					.find(|(watched, _)| *watched == fd)
					.map(|(_, handler)| handler.clone());
				if let Some(handler) = handler {
					// SAFETY: a live handler, on the main thread it registered from.
					unsafe { handler.onFDIsSet(fd) };
				}
			}
			Fired::Timer(id) => {
				let handler = self
					.handlers
					.borrow()
					.timers
					.iter()
					.find(|(timer, _)| *timer == id)
					.map(|(_, handler)| handler.clone());
				if let Some(handler) = handler {
					// SAFETY: as above.
					unsafe { handler.onTimer() };
				}
			}
		}
	}
}

#[cfg(target_os = "linux")]
impl Linux::IRunLoopTrait for Frame {
	unsafe fn registerEventHandler(&self, handler: *mut Linux::IEventHandler, fd: Linux::FileDescriptor) -> tresult {
		// SAFETY: the view passes a live handler, which we keep our own reference to.
		let Some(handler) = (unsafe { ComRef::from_raw(handler) }) else {
			return kInvalidArgument;
		};
		let interest = super::events::Interest {
			read: true,
			..Default::default()
		};
		if !self.run_loop.registry.watch(fd, interest) {
			return kResultFalse;
		}
		self.run_loop.handlers.borrow_mut().fds.push((fd, handler.to_com_ptr()));
		kResultOk
	}

	unsafe fn unregisterEventHandler(&self, handler: *mut Linux::IEventHandler) -> tresult {
		let mut handlers = self.run_loop.handlers.borrow_mut();
		let (gone, kept) = std::mem::take(&mut handlers.fds)
			.into_iter()
			.partition(|(_, registered)| registered.as_ptr() == handler);
		handlers.fds = kept;
		let gone: Vec<_> = gone;
		for (fd, _) in &gone {
			self.run_loop.registry.unwatch(*fd);
		}
		if gone.is_empty() { kInvalidArgument } else { kResultOk }
	}

	unsafe fn registerTimer(&self, handler: *mut Linux::ITimerHandler, milliseconds: Linux::TimerInterval) -> tresult {
		// SAFETY: the view passes a live handler, which we keep our own reference to.
		let Some(handler) = (unsafe { ComRef::from_raw(handler) }) else {
			return kInvalidArgument;
		};
		let id = self
			.run_loop
			.registry
			.timer(std::time::Duration::from_millis(milliseconds));
		self.run_loop
			.handlers
			.borrow_mut()
			.timers
			.push((id, handler.to_com_ptr()));
		kResultOk
	}

	unsafe fn unregisterTimer(&self, handler: *mut Linux::ITimerHandler) -> tresult {
		let mut handlers = self.run_loop.handlers.borrow_mut();
		let (gone, kept) = std::mem::take(&mut handlers.timers)
			.into_iter()
			.partition(|(_, registered)| registered.as_ptr() == handler);
		handlers.timers = kept;
		let gone: Vec<_> = gone;
		for (id, _) in &gone {
			self.run_loop.registry.cancel(*id);
		}
		if gone.is_empty() { kInvalidArgument } else { kResultOk }
	}
}

/// Takes the edit controller's edits to the processor.
struct Handler {
	work: Sender<Work>,
	notify: Notify,
}

impl Class for Handler {
	type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for Handler {
	unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
		kResultOk
	}

	unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
		// Gone only once the audio thread failed, which it reports.
		let _ = self.work.send(Work::Edit { id, value });
		kResultOk
	}

	unsafe fn endEdit(&self, _id: ParamID) -> tresult {
		kResultOk
	}

	/// The host never restarts a plugin: it keeps its configuration until the
	/// chain sets it again. A controller that changed many values at once (a
	/// preset, say) asks for them to be read back, which the processor needs too.
	unsafe fn restartComponent(&self, flags: int32) -> tresult {
		if flags & RestartFlags_::kParamValuesChanged as int32 != 0 {
			self.notify.send(Task::Parameters);
		}
		kResultOk
	}
}

/// A loaded, active module's audio side.
pub(super) struct Vst3Audio {
	channels: usize,
	inputs: Buses,
	outputs: Buses,
	/// Edits for the next block, the latest value of each parameter.
	edits: Vec<(ParamID, ParamValue)>,
	processing: Processing,
}

// SAFETY: after `open`, only the audio thread touches the processor and its
// buffers. VST3 runs `process` on a thread of the host's choosing, apart from
// the thread that set the plugin up and runs its editor.
unsafe impl Send for Vst3Audio {}

impl Vst3Audio {
	/// Run one block of `frames` through the processor, with any pending edits.
	fn run(&mut self, frames: usize) -> Result<(), String> {
		let changes = match self.edits.is_empty() {
			true => None,
			false => {
				let changes = ComWrapper::new(Changes::new(self.edits.drain(..)));
				Some(
					changes
						.to_com_ptr::<IParameterChanges>()
						.ok_or("the parameter changes have no IParameterChanges")?,
				)
			}
		};
		let mut data = ProcessData {
			processMode: ProcessModes_::kRealtime as _,
			symbolicSampleSize: SymbolicSampleSizes_::kSample32 as _,
			numSamples: frames as i32,
			numInputs: self.inputs.buses.len() as i32,
			numOutputs: self.outputs.buses.len() as i32,
			inputs: self.inputs.prepare(),
			outputs: self.outputs.prepare(),
			inputParameterChanges: changes.as_ref().map_or(ptr::null_mut(), ComPtr::as_ptr),
			outputParameterChanges: ptr::null_mut(),
			inputEvents: ptr::null_mut(),
			outputEvents: ptr::null_mut(),
			processContext: ptr::null_mut(),
		};
		// SAFETY: the processor is active and processing, every bus buffer
		// points at planes of at least `frames` samples (main inputs hold exactly
		// `frames`, everything else `max_frames`), and the changes outlive the
		// call, none of which anything touches until it returns.
		check(
			unsafe { self.processing.0.process(&mut data) },
			"IAudioProcessor::process",
		)
	}
}

impl Audio for Vst3Audio {
	type Stopped = ();

	fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), String> {
		let frames = input.len() / self.channels;
		deinterleave(input, self.channels, &mut self.inputs.buses[0]);
		for plane in self.inputs.buses[1..].iter_mut().flatten() {
			plane.fill(0.0);
		}
		self.run(frames)?;
		interleave(&self.outputs.buses[0], self.channels, output);
		Ok(())
	}

	fn edit(&mut self, id: u32, value: f64) {
		match self.edits.iter_mut().find(|(edited, _)| *edited == id) {
			Some(edit) => edit.1 = value,
			None => self.edits.push((id, value)),
		}
	}

	/// Hand pending edits over in a block of no samples, which VST3 defines as
	/// a parameter flush.
	fn flush(&mut self) -> Result<(), String> {
		if self.edits.is_empty() {
			return Ok(());
		}
		self.run(0)
	}

	/// Stops processing here, on the thread that processed.
	fn stop(self) {}
}

/// One block's parameter changes: each edited parameter's latest value, from its start.
struct Changes {
	queues: Vec<ComPtr<IParamValueQueue>>,
}

impl Changes {
	fn new(edits: impl Iterator<Item = (ParamID, ParamValue)>) -> Self {
		let queues = edits
			.filter_map(|(id, value)| ComWrapper::new(Point { id, value }).to_com_ptr::<IParamValueQueue>())
			.collect();
		Self { queues }
	}
}

impl Class for Changes {
	type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for Changes {
	unsafe fn getParameterCount(&self) -> int32 {
		self.queues.len() as int32
	}

	unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
		// Borrowed, as VST3 hands queues out: the changes keep them alive for the block.
		usize::try_from(index)
			.ok()
			.and_then(|index| self.queues.get(index))
			.map_or(ptr::null_mut(), ComPtr::as_ptr)
	}

	unsafe fn addParameterData(&self, _id: *const ParamID, _index: *mut int32) -> *mut IParamValueQueue {
		ptr::null_mut()
	}
}

/// One parameter's new value, from the start of the block.
struct Point {
	id: ParamID,
	value: ParamValue,
}

impl Class for Point {
	type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for Point {
	unsafe fn getParameterId(&self) -> ParamID {
		self.id
	}

	unsafe fn getPointCount(&self) -> int32 {
		1
	}

	unsafe fn getPoint(&self, index: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
		if index != 0 || offset.is_null() || value.is_null() {
			return kInvalidArgument;
		}
		// SAFETY: the processor passes two writable values.
		unsafe {
			*offset = 0;
			*value = self.value;
		}
		kResultOk
	}

	unsafe fn addPoint(&self, _offset: int32, _value: ParamValue, _index: *mut int32) -> tresult {
		kResultFalse
	}
}

/// The planar buffers of every audio bus in one direction; bus 0 is the main one.
struct Buses {
	buses: Vec<Vec<Vec<f32>>>,
	pointers: Vec<Vec<*mut f32>>,
	buffers: Vec<AudioBusBuffers>,
}

impl Buses {
	/// Negotiate the main buses to the source's width and allocate every bus.
	fn configure(
		component: &ComPtr<IComponent>,
		processor: &ComPtr<IAudioProcessor>,
		setup: &Setup,
	) -> Result<(Buses, Buses), String> {
		let main_bus = |direction: BusDirections, label: &str| -> Result<i32, String> {
			// SAFETY: `component` is live and initialized.
			let count = unsafe { component.getBusCount(MediaTypes_::kAudio as MediaType, direction as BusDirection) };
			let mut info = BusInfo {
				mediaType: 0,
				direction: 0,
				channelCount: 0,
				name: [0; 128],
				busType: 0,
				flags: 0,
			};
			// SAFETY: `component` is live, and `info` outlives the call.
			let result = unsafe {
				component.getBusInfo(
					MediaTypes_::kAudio as MediaType,
					direction as BusDirection,
					0,
					&mut info,
				)
			};
			if count < 1 || result != kResultOk || info.busType != BusTypes_::kMain as BusType {
				return Err(format!("the plugin has no main audio {label} bus"));
			}
			Ok(count)
		};
		let input_count = main_bus(BusDirections_::kInput, "input")?;
		let output_count = main_bus(BusDirections_::kOutput, "output")?;

		let arrangements = |direction: BusDirections, count: i32| -> Result<Vec<SpeakerArrangement>, String> {
			(0..count)
				.map(|index| {
					let mut arrangement = 0;
					// SAFETY: `processor` is live, and `arrangement` outlives the call.
					let result =
						unsafe { processor.getBusArrangement(direction as BusDirection, index, &mut arrangement) };
					check(result, "IAudioProcessor::getBusArrangement")?;
					Ok(arrangement)
				})
				.collect()
		};

		let want = arrangement(setup.channels);
		let mut ins = arrangements(BusDirections_::kInput, input_count)?;
		let mut outs = arrangements(BusDirections_::kOutput, output_count)?;
		ins[0] = want;
		outs[0] = want;
		// SAFETY: `processor` is live and inactive, and both arrays hold one arrangement per bus.
		// The result is not checked: a plugin refusing keeps its own arrangement,
		// which the read-back below reports and `check_channels` judges.
		unsafe { processor.setBusArrangements(ins.as_mut_ptr(), input_count, outs.as_mut_ptr(), output_count) };
		let ins = arrangements(BusDirections_::kInput, input_count)?;
		let outs = arrangements(BusDirections_::kOutput, output_count)?;

		for (label, main) in [("input", ins[0]), ("output", outs[0])] {
			let channels = main.count_ones();
			if channels == 0 {
				return Err(format!("the plugin's main {label} bus has no channels"));
			}
			check_channels(setup.channels, channels)?;
		}

		for direction in [BusDirections_::kInput, BusDirections_::kOutput] {
			// SAFETY: `component` is live and inactive, and bus 0 is the main bus.
			let result =
				unsafe { component.activateBus(MediaTypes_::kAudio as MediaType, direction as BusDirection, 0, 1) };
			check(result, "IComponent::activateBus")?;
		}

		let frames = setup.max_frames as usize;
		Ok((Buses::new(&ins, frames), Buses::new(&outs, frames)))
	}

	fn new(arrangements: &[SpeakerArrangement], frames: usize) -> Buses {
		let buses: Vec<Vec<Vec<f32>>> = arrangements
			.iter()
			.map(|arrangement| vec![vec![0.0; frames]; arrangement.count_ones() as usize])
			.collect();
		Buses {
			pointers: buses.iter().map(|planes| vec![ptr::null_mut(); planes.len()]).collect(),
			buffers: buses
				.iter()
				.map(|planes| AudioBusBuffers {
					numChannels: planes.len() as i32,
					silenceFlags: 0,
					__field0: AudioBusBuffers__type0 {
						channelBuffers32: ptr::null_mut(),
					},
				})
				.collect(),
			buses,
		}
	}

	/// Point every bus buffer at its planes, which may have moved since the last block.
	fn prepare(&mut self) -> *mut AudioBusBuffers {
		for ((planes, pointers), buffer) in self.buses.iter_mut().zip(&mut self.pointers).zip(&mut self.buffers) {
			for (pointer, plane) in pointers.iter_mut().zip(planes) {
				*pointer = plane.as_mut_ptr();
			}
			buffer.silenceFlags = 0;
			buffer.__field0.channelBuffers32 = pointers.as_mut_ptr();
		}
		self.buffers.as_mut_ptr()
	}
}

/// The arrangement for a channel count: mono, stereo, or the first `channels` speakers.
fn arrangement(channels: u32) -> SpeakerArrangement {
	match channels {
		1 => SpeakerArr::kMono,
		2 => SpeakerArr::kStereo,
		channels => u64::MAX >> (64 - channels.min(64)),
	}
}

/// Pick the audio module class named by `id`, or the first one.
fn find_class(factory: &ComPtr<IPluginFactory>, path: &Path, id: Option<&str>) -> Result<(TUID, String), String> {
	// SAFETY: `factory` is live.
	let count = unsafe { factory.countClasses() };
	let mut modules = Vec::new();
	for index in 0..count {
		let mut info = PClassInfo {
			cid: [0; 16],
			cardinality: 0,
			category: [0; 32],
			name: [0; 64],
		};
		// SAFETY: `factory` is live, and `info` outlives the call.
		check(
			unsafe { factory.getClassInfo(index, &mut info) },
			"IPluginFactory::getClassInfo",
		)?;
		if c_string(&info.category) == AUDIO_MODULE {
			modules.push((info.cid, c_string(&info.name)));
		}
	}
	let found = match id {
		Some(id) => modules.iter().find(|(cid, _)| cid_string(cid).eq_ignore_ascii_case(id)),
		None => modules.first(),
	};
	if let Some(found) = found {
		return Ok(found.clone());
	}
	let available: Vec<String> = modules
		.iter()
		.map(|(cid, name)| format!("{name} ({})", cid_string(cid)))
		.collect();
	let wanted = id.map_or_else(|| "an audio module".to_string(), |id| format!("the audio module {id}"));
	Err(format!(
		"{} has no {wanted}; available: {}",
		path.display(),
		if available.is_empty() {
			"none".to_string()
		} else {
			available.join(", ")
		}
	))
}

/// A class id as the 32 hex digits the VST3 SDK prints, which spell the four
/// 32-bit words it was declared with on every platform.
fn cid_string(cid: &TUID) -> String {
	// Windows stores the first three fields in COM's little-endian GUID layout.
	#[cfg(target_os = "windows")]
	const ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
	#[cfg(not(target_os = "windows"))]
	const ORDER: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
	ORDER
		.iter()
		.map(|&index| format!("{:02X}", cid[index].to_ne_bytes()[0]))
		.collect()
}

// `to_ne_bytes` reinterprets `c_char` as a byte whether it is `i8` (x86_64)
// or `u8` (aarch64), where an `as u8` cast trips `clippy::unnecessary_cast`.
fn c_string(chars: &[c_char]) -> String {
	let bytes: Vec<u8> = chars
		.iter()
		.take_while(|&&char| char != 0)
		.map(|&char| char.to_ne_bytes()[0])
		.collect();
	String::from_utf8_lossy(&bytes).into_owned()
}

fn check(result: tresult, call: &str) -> Result<(), String> {
	if result == kResultOk {
		Ok(())
	} else {
		Err(format!("{call} failed ({result})"))
	}
}

/// Create an instance of class `cid` as interface `I`.
fn create<I: Interface>(factory: &ComPtr<IPluginFactory>, cid: &TUID) -> Result<ComPtr<I>, String> {
	let mut object = ptr::null_mut();
	// SAFETY: `factory` is live, both ids are 16-byte TUIDs that outlive the
	// call, and on success `object` holds a reference to an `I`, which we own.
	unsafe {
		check(
			factory.createInstance(cid.as_ptr().cast(), I::IID.as_ptr().cast(), &mut object),
			"IPluginFactory::createInstance",
		)?;
		ComPtr::from_raw(object.cast::<I>()).ok_or_else(|| "IPluginFactory::createInstance returned null".to_string())
	}
}

/// An initialized component or controller, terminated on drop.
struct Initialized(ComPtr<IPluginBase>);

impl Initialized {
	fn new<I: Interface + ::vst3::com_scrape_types::Inherits<IPluginBase>>(object: &ComPtr<I>) -> Self {
		Self(object.clone().upcast())
	}
}

impl Drop for Initialized {
	fn drop(&mut self) {
		// SAFETY: the object was initialized, and everything using it in between has been torn down first.
		unsafe { self.0.terminate() };
	}
}

/// An active component, deactivated on drop.
struct Active(ComPtr<IComponent>);

impl Drop for Active {
	fn drop(&mut self) {
		// SAFETY: the component is live and active.
		unsafe { self.0.setActive(0) };
	}
}

/// A processing audio processor, stopped on drop.
struct Processing(ComPtr<IAudioProcessor>);

impl Drop for Processing {
	fn drop(&mut self) {
		// SAFETY: the processor is live and active.
		unsafe { self.0.setProcessing(0) };
	}
}

/// One direction of a connection between component and controller, disconnected on drop.
struct Link {
	from: ComPtr<IConnectionPoint>,
	to: ComPtr<IConnectionPoint>,
}

impl Link {
	fn connect(from: &ComPtr<IConnectionPoint>, to: &ComPtr<IConnectionPoint>) -> Result<Link, String> {
		// SAFETY: both connection points are live and initialized.
		check(unsafe { from.connect(to.as_ptr()) }, "IConnectionPoint::connect")?;
		Ok(Link {
			from: from.clone(),
			to: to.clone(),
		})
	}
}

impl Drop for Link {
	fn drop(&mut self) {
		// SAFETY: both connection points are live and connected.
		unsafe { self.from.disconnect(self.to.as_ptr()) };
	}
}

/// A separate edit controller, initialized and connected to the component.
struct Controller {
	edit: ComPtr<IEditController>,
	// Disconnected before the controller terminates.
	_links: Option<(Link, Link)>,
	_controller: Initialized,
}

impl Controller {
	/// The VST3 spec makes the controller optional: a component without a
	/// separate one (or that is its own) plays the same.
	fn open(
		factory: &ComPtr<IPluginFactory>,
		component: &ComPtr<IComponent>,
		context: &ComPtr<FUnknown>,
	) -> Result<Option<Controller>, String> {
		if component.cast::<IEditController>().is_some() {
			return Ok(None);
		}
		let mut cid: TUID = [0; 16];
		// SAFETY: `component` is live and initialized, and `cid` outlives the call.
		if unsafe { component.getControllerClassId(&mut cid) } != kResultOk || cid == [0; 16] {
			return Ok(None);
		}
		let controller: ComPtr<IEditController> =
			create(factory, &cid).map_err(|error| format!("creating the edit controller: {error}"))?;
		// SAFETY: `controller` is live and not yet initialized, and `context` outlives its use.
		check(
			unsafe { controller.initialize(context.as_ptr()) },
			"IEditController::initialize",
		)?;
		let initialized = Initialized::new(&controller);

		let links = match (
			component.cast::<IConnectionPoint>(),
			controller.cast::<IConnectionPoint>(),
		) {
			(Some(from), Some(to)) => Some((Link::connect(&from, &to)?, Link::connect(&to, &from)?)),
			_ => None,
		};
		Ok(Some(Controller {
			edit: controller,
			_links: links,
			_controller: initialized,
		}))
	}
}

/// The host's identity, which the component and controller receive on initialize.
struct HostApplication;

impl Class for HostApplication {
	type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApplication {
	unsafe fn getName(&self, name: *mut String128) -> tresult {
		if name.is_null() {
			return kInvalidArgument;
		}
		// SAFETY: a non-null `name` points at a writable String128.
		let name = unsafe { &mut *name };
		name.fill(0);
		for (dst, src) in name.iter_mut().zip("moq".encode_utf16()) {
			*dst = src as TChar;
		}
		kResultOk
	}

	unsafe fn createInstance(&self, _cid: *mut TUID, _iid: *mut TUID, obj: *mut *mut c_void) -> tresult {
		if !obj.is_null() {
			// SAFETY: a non-null `obj` points at a writable interface pointer.
			unsafe { *obj = ptr::null_mut() };
		}
		kNotImplemented
	}
}

/// An in-memory stream carrying a component's or controller's state.
#[derive(Default)]
struct Stream {
	data: RefCell<Vec<u8>>,
	position: Cell<usize>,
}

impl Stream {
	/// Hand `bytes` to `call` as a stream to read, and return what it answers.
	fn reading(bytes: &[u8], call: impl FnOnce(*mut IBStream) -> tresult) -> Result<tresult, String> {
		let stream = ComWrapper::new(Stream {
			data: RefCell::new(bytes.to_vec()),
			position: Cell::new(0),
		});
		let pointer = stream
			.to_com_ptr::<IBStream>()
			.ok_or("the state stream has no IBStream")?;
		Ok(call(pointer.as_ptr()))
	}

	/// What `call` writes into a stream, or `None` when it saves nothing.
	fn writing(call: impl FnOnce(*mut IBStream) -> tresult, name: &str) -> Result<Option<Vec<u8>>, String> {
		let stream = ComWrapper::new(Stream::default());
		let pointer = stream
			.to_com_ptr::<IBStream>()
			.ok_or("the state stream has no IBStream")?;
		let result = call(pointer.as_ptr());
		if result == kNotImplemented {
			return Ok(None);
		}
		check(result, name)?;
		drop(pointer);
		Ok(Some(stream.data.take()))
	}
}

impl Class for Stream {
	type Interfaces = (IBStream,);
}

impl IBStreamTrait for Stream {
	unsafe fn read(&self, buffer: *mut c_void, bytes: i32, read: *mut i32) -> tresult {
		let Ok(bytes) = usize::try_from(bytes) else {
			return kInvalidArgument;
		};
		let data = self.data.borrow();
		let start = self.position.get().min(data.len());
		let count = bytes.min(data.len() - start);
		if count > 0 {
			if buffer.is_null() {
				return kInvalidArgument;
			}
			// SAFETY: a non-null `buffer` holds at least `bytes` writable bytes, and `count <= bytes`.
			unsafe { ptr::copy_nonoverlapping(data[start..].as_ptr(), buffer.cast::<u8>(), count) };
		}
		self.position.set(start + count);
		if !read.is_null() {
			// SAFETY: a non-null `read` points at a writable int32.
			unsafe { *read = count as i32 };
		}
		kResultOk
	}

	unsafe fn write(&self, buffer: *mut c_void, bytes: i32, written: *mut i32) -> tresult {
		let Ok(count) = usize::try_from(bytes) else {
			return kInvalidArgument;
		};
		if count > 0 {
			if buffer.is_null() {
				return kInvalidArgument;
			}
			let mut data = self.data.borrow_mut();
			let start = self.position.get();
			let end = start + count;
			if data.len() < end {
				data.resize(end, 0);
			}
			// SAFETY: a non-null `buffer` holds `count` readable bytes, which cannot alias our own buffer.
			unsafe { ptr::copy_nonoverlapping(buffer.cast::<u8>(), data[start..end].as_mut_ptr(), count) };
			self.position.set(end);
		}
		if !written.is_null() {
			// SAFETY: a non-null `written` points at a writable int32.
			unsafe { *written = bytes };
		}
		kResultOk
	}

	unsafe fn seek(&self, offset: i64, mode: i32, result: *mut i64) -> tresult {
		let base = match mode as IBStream_::IStreamSeekMode {
			IBStream_::IStreamSeekMode_::kIBSeekSet => 0,
			IBStream_::IStreamSeekMode_::kIBSeekCur => self.position.get() as i64,
			IBStream_::IStreamSeekMode_::kIBSeekEnd => self.data.borrow().len() as i64,
			_ => return kInvalidArgument,
		};
		let Some(Ok(position)) = base.checked_add(offset).map(usize::try_from) else {
			return kInvalidArgument;
		};
		self.position.set(position);
		if !result.is_null() {
			// SAFETY: a non-null `result` points at a writable int64.
			unsafe { *result = position as i64 };
		}
		kResultOk
	}

	unsafe fn tell(&self, position: *mut i64) -> tresult {
		if position.is_null() {
			return kInvalidArgument;
		}
		// SAFETY: a non-null `position` points at a writable int64.
		unsafe { *position = self.position.get() as i64 };
		kResultOk
	}
}

type ExitFn = unsafe extern "system" fn() -> bool;
type FactoryFn = unsafe extern "system" fn() -> *mut IPluginFactory;

/// A loaded module whose entry point has run; exits and unloads on drop.
struct Module {
	exit: Option<ExitFn>,
	library: Library,
	#[cfg(target_os = "macos")]
	bundle: macos::Bundle,
}

impl Module {
	fn load(path: &Path) -> Result<Module, String> {
		let binary = binary(path)?;
		let load_error = |error: libloading::Error| format!("loading {}: {error}", binary.display());
		#[cfg(target_os = "linux")]
		{
			type EntryFn = unsafe extern "system" fn(*mut c_void) -> bool;
			// SAFETY: loading runs the module's initializers; a plugin is trusted to
			// the extent of running in this dedicated host process at all.
			let library = unsafe { libloading::os::unix::Library::new(&binary) }.map_err(load_error)?;
			let handle = library.into_raw();
			// SAFETY: `handle` came from `into_raw` just above and is reclaimed once.
			let library = Library::from(unsafe { libloading::os::unix::Library::from_raw(handle) });
			let mut module = Module { exit: None, library };
			let entry: EntryFn = *module.symbol(b"ModuleEntry\0")?;
			let exit: ExitFn = *module.symbol(b"ModuleExit\0")?;
			// SAFETY: the VST3 Linux ABI: ModuleEntry takes the dlopen handle, before any other call.
			if !unsafe { entry(handle) } {
				return Err("ModuleEntry failed".into());
			}
			module.exit = Some(exit);
			Ok(module)
		}
		#[cfg(target_os = "windows")]
		{
			type EntryFn = unsafe extern "system" fn() -> bool;
			// SAFETY: loading runs the module's initializers; a plugin is trusted to
			// the extent of running in this dedicated host process at all.
			let library = unsafe { Library::new(&binary) }.map_err(load_error)?;
			let mut module = Module { exit: None, library };
			// Both are optional on Windows.
			let entry: Option<EntryFn> = module.symbol(b"InitDll\0").ok().map(|symbol| *symbol);
			let exit: Option<ExitFn> = module.symbol(b"ExitDll\0").ok().map(|symbol| *symbol);
			// SAFETY: the VST3 Windows ABI: InitDll runs before any other call.
			if let Some(entry) = entry
				&& !unsafe { entry() }
			{
				return Err("InitDll failed".into());
			}
			module.exit = exit;
			Ok(module)
		}
		#[cfg(target_os = "macos")]
		{
			type EntryFn = unsafe extern "system" fn(*mut c_void) -> bool;
			let bundle = macos::Bundle::create(path)?;
			// SAFETY: loading runs the module's initializers; a plugin is trusted to
			// the extent of running in this dedicated host process at all.
			let library = unsafe { Library::new(&binary) }.map_err(load_error)?;
			let mut module = Module {
				exit: None,
				library,
				bundle,
			};
			let entry: EntryFn = *module
				.symbol(b"bundleEntry\0")
				.or_else(|_| module.symbol(b"BundleEntry\0"))?;
			let exit: ExitFn = *module
				.symbol(b"bundleExit\0")
				.or_else(|_| module.symbol(b"BundleExit\0"))?;
			// SAFETY: the VST3 macOS ABI: bundleEntry takes the module's CFBundleRef, before any other call.
			if !unsafe { entry(module.bundle.0) } {
				return Err("bundleEntry failed".into());
			}
			module.exit = Some(exit);
			Ok(module)
		}
		#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
		{
			let _ = (binary, load_error);
			Err("VST3 hosting is unsupported on this platform".into())
		}
	}

	/// Look up an exported function. `T` must be the symbol's real function type.
	#[cfg_attr(
		not(any(target_os = "linux", target_os = "windows", target_os = "macos")),
		expect(dead_code, reason = "no entry points to look up")
	)]
	fn symbol<T>(&self, name: &[u8]) -> Result<libloading::Symbol<'_, T>, String> {
		// SAFETY: every caller names a VST3 export and its ABI type.
		unsafe { self.library.get::<T>(name) }.map_err(|error| {
			let name = String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name)).into_owned();
			format!("the module does not export {name}: {error}")
		})
	}

	/// The module's class factory.
	fn factory(&self) -> Result<ComPtr<IPluginFactory>, String> {
		let get: FactoryFn = *self.symbol(b"GetPluginFactory\0")?;
		// SAFETY: the entry point has run, and GetPluginFactory returns a factory
		// with one reference for the caller, which the ComPtr takes over.
		unsafe { ComPtr::from_raw(get()) }.ok_or_else(|| "GetPluginFactory returned null".to_string())
	}
}

impl Drop for Module {
	fn drop(&mut self) {
		if let Some(exit) = self.exit {
			// SAFETY: the entry point succeeded, and every object from the module
			// has been released, since the module outlives them all.
			unsafe { exit() };
		}
	}
}

/// The binary inside a `.vst3` bundle directory, or `path` itself when it is a file.
fn binary(path: &Path) -> Result<PathBuf, String> {
	if !path.is_dir() {
		return Ok(path.to_owned());
	}
	let stem = path
		.file_stem()
		.ok_or_else(|| format!("{} has no bundle name", path.display()))?;
	let contents = path.join("Contents");
	#[cfg(target_os = "linux")]
	let binary = {
		let arch = match std::env::consts::ARCH {
			"x86" => "i386",
			arch => arch,
		};
		let mut name = stem.to_os_string();
		name.push(".so");
		contents.join(format!("{arch}-linux")).join(name)
	};
	#[cfg(target_os = "windows")]
	let binary = {
		let arch = match std::env::consts::ARCH {
			"aarch64" => "arm64",
			arch => arch,
		};
		let mut name = stem.to_os_string();
		name.push(".vst3");
		contents.join(format!("{arch}-win")).join(name)
	};
	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	let binary = contents.join("MacOS").join(stem);
	if !binary.is_file() {
		return Err(format!("{} has no binary at {}", path.display(), binary.display()));
	}
	Ok(binary)
}

#[cfg(target_os = "macos")]
mod macos {
	use std::ffi::c_void;
	use std::os::unix::ffi::OsStrExt;
	use std::path::Path;

	#[link(name = "CoreFoundation", kind = "framework")]
	unsafe extern "C" {
		fn CFURLCreateFromFileSystemRepresentation(
			allocator: *const c_void,
			buffer: *const u8,
			length: isize,
			is_directory: u8,
		) -> *const c_void;
		fn CFBundleCreate(allocator: *const c_void, url: *const c_void) -> *mut c_void;
		fn CFRelease(object: *const c_void);
	}

	/// An owned CFBundleRef.
	pub(super) struct Bundle(pub(super) *mut c_void);

	impl Bundle {
		/// The bundle at `path`, or the one containing it when `path` is its binary.
		pub(super) fn create(path: &Path) -> Result<Bundle, String> {
			// <bundle>/Contents/MacOS/<binary>
			let bundle = if path.is_dir() {
				path
			} else {
				path.ancestors().nth(3).unwrap_or(path)
			};
			let bytes = bundle.as_os_str().as_bytes();
			// SAFETY: `bytes` is valid for its length during the call, and a null allocator means the default.
			let url =
				unsafe { CFURLCreateFromFileSystemRepresentation(ptr_null(), bytes.as_ptr(), bytes.len() as isize, 1) };
			if url.is_null() {
				return Err(format!("{} is not a valid bundle path", bundle.display()));
			}
			// SAFETY: `url` is a live CFURL we own, released right after.
			let created = unsafe { CFBundleCreate(ptr_null(), url) };
			// SAFETY: we own `url` and no longer use it.
			unsafe { CFRelease(url) };
			if created.is_null() {
				return Err(format!("{} is not a bundle", bundle.display()));
			}
			Ok(Bundle(created))
		}
	}

	fn ptr_null() -> *const c_void {
		std::ptr::null()
	}

	impl Drop for Bundle {
		fn drop(&mut self) {
			// SAFETY: we own this reference from CFBundleCreate.
			unsafe { CFRelease(self.0) };
		}
	}
}

#[cfg(test)]
mod test;
