//! Hosts one VST3 audio module through the raw COM bindings.

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;

use ::vst3::Steinberg::Vst::*;
use ::vst3::Steinberg::*;
use ::vst3::{Class, ComPtr, ComWrapper, Interface};
use libloading::Library;

use super::{Instance, Opened, Setup, check_channels, deinterleave, interleave};

const AUDIO_MODULE: &str = "Audio Module Class";

pub(super) fn open(path: &Path, id: Option<&str>, setup: &Setup) -> Result<Opened, String> {
	// Locals drop in reverse order, so an early return unwinds exactly what was set up.
	let module = Module::load(path)?;
	let factory = module.factory()?;
	let (cid, name) = find_class(&factory, path, id)?;

	let host = ComWrapper::new(HostApplication);
	let context = host
		.to_com_ptr::<FUnknown>()
		.ok_or("the host application has no FUnknown")?;

	let component: ComPtr<IComponent> = create(&factory, &cid).map_err(|error| format!("creating {name}: {error}"))?;
	// SAFETY: `component` is live and not yet initialized, and `context` outlives the component's use of it.
	check(
		unsafe { component.initialize(context.as_ptr()) },
		"IComponent::initialize",
	)?;
	let initialized = Initialized::new(&component);
	let processor = component
		.cast::<IAudioProcessor>()
		.ok_or_else(|| format!("{name} has no IAudioProcessor"))?;

	let controller = Controller::open(&factory, &component, &context)?;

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
	let active = Active(component);

	// SAFETY: `processor` is live and active. Many plugins leave setProcessing unimplemented.
	let processing = unsafe { processor.setProcessing(1) };
	if processing != kResultOk && processing != kNotImplemented {
		return Err(format!("IAudioProcessor::setProcessing failed ({processing})"));
	}
	// SAFETY: `processor` is live and active, when VST3 reports latency.
	let latency = unsafe { processor.getLatencySamples() };
	let processing = Processing(processor);

	Ok(Opened {
		instance: Box::new(Plugin {
			channels: setup.channels as usize,
			inputs,
			outputs,
			processing,
			_active: active,
			_controller: controller,
			_component: initialized,
			_context: context,
			_host: host,
			_factory: factory,
			_module: module,
		}),
		name,
		latency,
	})
}

/// A loaded, active module. Fields drop in declaration order, which is the
/// VST3 teardown order: stop processing, deactivate, disconnect, terminate,
/// release, then exit and unload the module.
struct Plugin {
	channels: usize,
	inputs: Buses,
	outputs: Buses,
	processing: Processing,
	_active: Active,
	_controller: Option<Controller>,
	_component: Initialized,
	_context: ComPtr<FUnknown>,
	_host: ComWrapper<HostApplication>,
	_factory: ComPtr<IPluginFactory>,
	_module: Module,
}

impl Instance for Plugin {
	fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), String> {
		let frames = input.len() / self.channels;
		deinterleave(input, self.channels, &mut self.inputs.buses[0]);
		for plane in self.inputs.buses[1..].iter_mut().flatten() {
			plane.fill(0.0);
		}
		let mut data = ProcessData {
			processMode: ProcessModes_::kRealtime as _,
			symbolicSampleSize: SymbolicSampleSizes_::kSample32 as _,
			numSamples: frames as i32,
			numInputs: self.inputs.buses.len() as i32,
			numOutputs: self.outputs.buses.len() as i32,
			inputs: self.inputs.prepare(),
			outputs: self.outputs.prepare(),
			inputParameterChanges: ptr::null_mut(),
			outputParameterChanges: ptr::null_mut(),
			inputEvents: ptr::null_mut(),
			outputEvents: ptr::null_mut(),
			processContext: ptr::null_mut(),
		};
		// SAFETY: the processor is active and processing, and every bus buffer
		// points at planes of at least `frames` samples (main inputs hold exactly
		// `frames`, everything else `max_frames`), which nothing touches until the call returns.
		check(
			unsafe { self.processing.0.process(&mut data) },
			"IAudioProcessor::process",
		)?;
		interleave(&self.outputs.buses[0], self.channels, output);
		Ok(())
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

/// A separate edit controller, initialized, connected, and synced to the component's state.
struct Controller {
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
		Self::sync(component, &controller)?;
		Ok(Some(Controller {
			_links: links,
			_controller: initialized,
		}))
	}

	/// Hand the component's state to the controller.
	fn sync(component: &ComPtr<IComponent>, controller: &ComPtr<IEditController>) -> Result<(), String> {
		let stream = ComWrapper::new(Stream::default());
		let pointer = stream
			.to_com_ptr::<IBStream>()
			.ok_or("the state stream has no IBStream")?;
		// SAFETY: `component` is live, and `pointer` holds a reference to the stream for the call.
		let result = unsafe { component.getState(pointer.as_ptr()) };
		if result == kNotImplemented {
			return Ok(());
		}
		check(result, "IComponent::getState")?;
		stream.position.set(0);
		// SAFETY: `controller` is live and initialized, and `pointer` holds a reference to the stream for the call.
		let result = unsafe { controller.setComponentState(pointer.as_ptr()) };
		if result == kNotImplemented {
			return Ok(());
		}
		check(result, "IEditController::setComponentState")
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

/// An in-memory stream carrying the component's state to its controller.
#[derive(Default)]
struct Stream {
	data: RefCell<Vec<u8>>,
	position: Cell<usize>,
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
mod tests {
	use super::*;

	const PROCESSOR: &str = "6D6F714148616C6650726F6300000001";

	fn setup(channels: u32) -> Setup {
		Setup {
			sample_rate: 48_000,
			channels,
			max_frames: 256,
		}
	}

	fn halves(channels: u32) {
		let Opened { mut instance, name, .. } = open(&super::super::test_plugins(), None, &setup(channels)).unwrap();
		assert_eq!(name, "Half");
		// A full block, then a shorter one, through the same buffers.
		for frames in [256, 100] {
			let input: Vec<f32> = (0..frames * channels as usize)
				.map(|index| index as f32 / 1000.0)
				.collect();
			let mut output = vec![0.0; input.len()];
			instance.process(&input, &mut output).unwrap();
			let expected: Vec<f32> = input.iter().map(|sample| sample * 0.5).collect();
			assert_eq!(output, expected);
		}
	}

	#[test]
	fn halves_stereo() {
		halves(2);
	}

	#[test]
	fn halves_mono() {
		halves(1);
	}

	#[test]
	fn opens_by_id_in_any_case() {
		for id in [PROCESSOR.to_string(), PROCESSOR.to_lowercase()] {
			let opened = open(&super::super::test_plugins(), Some(&id), &setup(2)).unwrap();
			assert_eq!(opened.name, "Half");
		}
	}

	#[test]
	fn unknown_id_lists_classes() {
		let Err(error) = open(
			&super::super::test_plugins(),
			Some("00000000000000000000000000000000"),
			&setup(2),
		) else {
			panic!("an unknown id opened");
		};
		assert!(error.contains(&format!("Half ({PROCESSOR})")), "{error}");
	}

	#[test]
	fn stream_round_trips() {
		let stream = ComWrapper::new(Stream::default());
		let pointer = stream.to_com_ptr::<IBStream>().unwrap();
		let mut bytes = *b"state";
		let (mut written, mut read, mut position) = (0, 0, 0);
		let mut back = [0u8; 8];
		// SAFETY: every pointer is to a live local that outlives its call.
		unsafe {
			assert_eq!(pointer.write(bytes.as_mut_ptr().cast(), 5, &mut written), kResultOk);
			assert_eq!(
				pointer.seek(0, IBStream_::IStreamSeekMode_::kIBSeekSet as i32, &mut position),
				kResultOk
			);
			assert_eq!(pointer.read(back.as_mut_ptr().cast(), 8, &mut read), kResultOk);
		}
		assert_eq!((written, position, read), (5, 0, 5));
		assert_eq!(&back[..5], b"state");
	}
}
