//! A VST3 module with one processor that scales its input by a gain, 0.5 until
//! changed, plus its controller, whose editor sets the gain to [`EDITED`] once
//! attached, as a user would.
//!
//! The processor accepts a mono or stereo main bus. Its state is the 4-byte
//! gain, which the controller insists on reading back through
//! `setComponentState`, so a host whose state stream is broken fails to open
//! it. The controller's own state is a 4-byte tag, and each refuses anything else.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, c_char, c_void};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{ptr, slice};

use ::vst3::Steinberg::Vst::*;
use ::vst3::Steinberg::*;
use ::vst3::{Class, ComPtr, ComRef, ComWrapper, uid};

use super::clap::EDITED;

const NAME: &str = "Half";

/// The gain parameter's id.
const GAIN: ParamID = 0;

/// The gain until something changes it.
const DEFAULT_GAIN: f32 = 0.5;

/// The controller's whole state.
const CONTROLLER_STATE: &[u8] = b"moqc";

/// Read all of `stream`.
///
/// # Safety
///
/// `stream` is a live stream.
unsafe fn read_all(stream: *mut IBStream) -> Option<Vec<u8>> {
	let mut bytes = Vec::new();
	let mut chunk = [0u8; 64];
	loop {
		let mut read = 0;
		// SAFETY: the caller passes a live stream, and `chunk` outlives the call.
		let result =
			unsafe { ((*(*stream).vtbl).read)(stream, chunk.as_mut_ptr().cast(), chunk.len() as i32, &mut read) };
		if result != kResultOk || read < 0 {
			return None;
		}
		if read == 0 {
			return Some(bytes);
		}
		bytes.extend_from_slice(&chunk[..read as usize]);
	}
}

/// Write all of `bytes` to `stream`.
///
/// # Safety
///
/// `stream` is a live stream.
unsafe fn write_all(stream: *mut IBStream, bytes: &[u8]) -> tresult {
	let mut written = 0;
	// SAFETY: the caller passes a live stream, and the stream only reads `bytes`.
	let result = unsafe {
		((*(*stream).vtbl).write)(
			stream,
			bytes.as_ptr().cast_mut().cast(),
			bytes.len() as i32,
			&mut written,
		)
	};
	match result == kResultOk && written == bytes.len() as i32 {
		true => kResultOk,
		false => kResultFalse,
	}
}

/// Read a gain, refusing anything but one in range.
///
/// # Safety
///
/// `stream` is a live stream.
unsafe fn read_gain(stream: *mut IBStream) -> Option<f32> {
	// SAFETY: the caller passes a live stream.
	let bytes = unsafe { read_all(stream) }?;
	let gain = f32::from_le_bytes(bytes.try_into().ok()?);
	(0.0..=1.0).contains(&gain).then_some(gain)
}

fn copy_cstring(src: &str, dst: &mut [c_char]) {
	let len = src.len().min(dst.len() - 1);
	for (dst, src) in dst.iter_mut().zip(&src.as_bytes()[..len]) {
		*dst = *src as c_char;
	}
	dst[len] = 0;
}

fn copy_wstring(src: &str, dst: &mut [TChar]) {
	let mut len = 0;
	let room = dst.len() - 1;
	for (dst, src) in dst.iter_mut().take(room).zip(src.encode_utf16()) {
		*dst = src as TChar;
		len += 1;
	}
	dst[len] = 0;
}

fn arrangement(channels: i32) -> SpeakerArrangement {
	if channels == 1 {
		SpeakerArr::kMono
	} else {
		SpeakerArr::kStereo
	}
}

struct Processor {
	channels: Cell<i32>,
	/// The gain's bits, which the audio thread applies and the main thread saves.
	gain: AtomicU32,
}

impl Class for Processor {
	type Interfaces = (IComponent, IAudioProcessor, IConnectionPoint);
}

impl Processor {
	const CID: TUID = uid(0x6D6F7141, 0x48616C66, 0x50726F63, 0x00000001);
}

impl IPluginBaseTrait for Processor {
	unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
		kResultOk
	}

	unsafe fn terminate(&self) -> tresult {
		kResultOk
	}
}

impl IComponentTrait for Processor {
	unsafe fn getControllerClassId(&self, class_id: *mut TUID) -> tresult {
		// SAFETY: the host passes a writable TUID.
		unsafe { *class_id = Controller::CID };
		kResultOk
	}

	unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
		kResultOk
	}

	unsafe fn getBusCount(&self, media_type: MediaType, _dir: BusDirection) -> i32 {
		(media_type == MediaTypes_::kAudio as MediaType) as i32
	}

	unsafe fn getBusInfo(&self, media_type: MediaType, dir: BusDirection, index: i32, bus: *mut BusInfo) -> tresult {
		if media_type != MediaTypes_::kAudio as MediaType || index != 0 {
			return kInvalidArgument;
		}
		// SAFETY: the host passes a writable BusInfo.
		let bus = unsafe { &mut *bus };
		bus.mediaType = media_type;
		bus.direction = dir;
		bus.channelCount = self.channels.get();
		copy_wstring("Main", &mut bus.name);
		bus.busType = BusTypes_::kMain as BusType;
		bus.flags = BusInfo_::BusFlags_::kDefaultActive as uint32;
		kResultOk
	}

	unsafe fn getRoutingInfo(&self, _in_info: *mut RoutingInfo, _out_info: *mut RoutingInfo) -> tresult {
		kNotImplemented
	}

	unsafe fn activateBus(&self, _media_type: MediaType, _dir: BusDirection, _index: i32, _state: TBool) -> tresult {
		kResultOk
	}

	unsafe fn setActive(&self, _state: TBool) -> tresult {
		kResultOk
	}

	unsafe fn setState(&self, state: *mut IBStream) -> tresult {
		// SAFETY: the host passes a live stream.
		let Some(gain) = (unsafe { read_gain(state) }) else {
			return kResultFalse;
		};
		self.gain.store(gain.to_bits(), Ordering::Release);
		kResultOk
	}

	unsafe fn getState(&self, state: *mut IBStream) -> tresult {
		let gain = f32::from_bits(self.gain.load(Ordering::Acquire));
		// SAFETY: the host passes a live stream.
		unsafe { write_all(state, &gain.to_le_bytes()) }
	}
}

impl IAudioProcessorTrait for Processor {
	unsafe fn setBusArrangements(
		&self,
		inputs: *mut SpeakerArrangement,
		num_ins: i32,
		outputs: *mut SpeakerArrangement,
		num_outs: i32,
	) -> tresult {
		if num_ins != 1 || num_outs != 1 {
			return kResultFalse;
		}
		// SAFETY: the host passes one arrangement per bus, and there is one of each.
		let (input, output) = unsafe { (*inputs, *outputs) };
		if input != output {
			return kResultFalse;
		}
		match input {
			SpeakerArr::kMono => self.channels.set(1),
			SpeakerArr::kStereo => self.channels.set(2),
			_ => return kResultFalse,
		}
		kResultTrue
	}

	unsafe fn getBusArrangement(&self, _dir: BusDirection, index: i32, arr: *mut SpeakerArrangement) -> tresult {
		if index != 0 {
			return kInvalidArgument;
		}
		// SAFETY: the host passes a writable arrangement.
		unsafe { *arr = arrangement(self.channels.get()) };
		kResultOk
	}

	unsafe fn canProcessSampleSize(&self, size: i32) -> tresult {
		if size == SymbolicSampleSizes_::kSample32 as _ {
			kResultOk
		} else {
			kResultFalse
		}
	}

	unsafe fn getLatencySamples(&self) -> u32 {
		0
	}

	unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
		kResultOk
	}

	unsafe fn setProcessing(&self, _state: TBool) -> tresult {
		kResultOk
	}

	unsafe fn process(&self, data: *mut ProcessData) -> tresult {
		// SAFETY: the host passes valid process data for the duration of the call.
		let data = unsafe { &*data };
		if data.numInputs != 1 || data.numOutputs != 1 {
			return kInvalidArgument;
		}
		// SAFETY: the host's parameter changes, if any, are live for the call.
		if let Some(changes) = unsafe { ComRef::from_raw(data.inputParameterChanges) } {
			// SAFETY: as above, with each queue live for the call too.
			unsafe { self.change(changes) };
		}
		let gain = f32::from_bits(self.gain.load(Ordering::Acquire));
		let frames = data.numSamples as usize;
		// SAFETY: there is one bus each way, whose channelBuffers32 hold
		// `numChannels` pointers to `numSamples` samples, because the host set up kSample32.
		unsafe {
			let (input, output) = (&*data.inputs, &*data.outputs);
			let channels = input.numChannels.min(output.numChannels) as usize;
			let inputs = slice::from_raw_parts(input.__field0.channelBuffers32, channels);
			let outputs = slice::from_raw_parts(output.__field0.channelBuffers32, channels);
			for (&input, &output) in inputs.iter().zip(outputs) {
				let input = slice::from_raw_parts(input, frames);
				let output = slice::from_raw_parts_mut(output, frames);
				for (output, input) in output.iter_mut().zip(input) {
					*output = input * gain;
				}
			}
		}
		kResultOk
	}

	unsafe fn getTailSamples(&self) -> u32 {
		0
	}
}

impl Processor {
	/// Take the gain's last change in this block.
	///
	/// # Safety
	///
	/// `changes` and its queues are live.
	unsafe fn change(&self, changes: ComRef<'_, IParameterChanges>) {
		// SAFETY: the caller passes live changes, whose queues live as long.
		unsafe {
			for index in 0..changes.getParameterCount() {
				let Some(queue) = ComRef::from_raw(changes.getParameterData(index)) else {
					continue;
				};
				let points = queue.getPointCount();
				if queue.getParameterId() != GAIN || points == 0 {
					continue;
				}
				let (mut offset, mut value) = (0, 0.0);
				if queue.getPoint(points - 1, &mut offset, &mut value) == kResultOk {
					self.gain.store((value as f32).to_bits(), Ordering::Release);
				}
			}
		}
	}
}

impl IConnectionPointTrait for Processor {
	unsafe fn connect(&self, other: *mut IConnectionPoint) -> tresult {
		if other.is_null() { kInvalidArgument } else { kResultOk }
	}

	unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
		kResultOk
	}

	unsafe fn notify(&self, _message: *mut IMessage) -> tresult {
		kResultOk
	}
}

struct Controller {
	edits: Rc<Edits>,
}

/// What the controller and its editor share.
struct Edits {
	/// The gain, normalized, as the controller last heard.
	gain: Cell<f64>,
	handler: RefCell<Option<ComPtr<IComponentHandler>>>,
}

impl Class for Controller {
	type Interfaces = (IEditController, IConnectionPoint);
}

impl Controller {
	const CID: TUID = uid(0x6D6F7141, 0x48616C66, 0x436F6E74, 0x00000001);
}

impl IPluginBaseTrait for Controller {
	unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
		kResultOk
	}

	unsafe fn terminate(&self) -> tresult {
		kResultOk
	}
}

impl IEditControllerTrait for Controller {
	unsafe fn setComponentState(&self, state: *mut IBStream) -> tresult {
		// SAFETY: the host passes a live stream.
		let Some(gain) = (unsafe { read_gain(state) }) else {
			return kResultFalse;
		};
		self.edits.gain.set(gain.into());
		kResultOk
	}

	unsafe fn setState(&self, state: *mut IBStream) -> tresult {
		// SAFETY: the host passes a live stream.
		match unsafe { read_all(state) }.as_deref() == Some(CONTROLLER_STATE) {
			true => kResultOk,
			false => kResultFalse,
		}
	}

	unsafe fn getState(&self, state: *mut IBStream) -> tresult {
		// SAFETY: the host passes a live stream.
		unsafe { write_all(state, CONTROLLER_STATE) }
	}

	unsafe fn getParameterCount(&self) -> i32 {
		1
	}

	unsafe fn getParameterInfo(&self, index: i32, info: *mut ParameterInfo) -> tresult {
		if index != 0 {
			return kInvalidArgument;
		}
		// SAFETY: the host passes a writable ParameterInfo.
		let info = unsafe { &mut *info };
		info.id = GAIN;
		copy_wstring("Gain", &mut info.title);
		copy_wstring("Gain", &mut info.shortTitle);
		copy_wstring("", &mut info.units);
		info.stepCount = 0;
		info.defaultNormalizedValue = DEFAULT_GAIN.into();
		info.unitId = 0;
		info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate;
		kResultOk
	}

	unsafe fn getParamStringByValue(&self, _id: u32, _value: f64, _string: *mut String128) -> tresult {
		kInvalidArgument
	}

	unsafe fn getParamValueByString(&self, _id: u32, _string: *mut TChar, _value: *mut f64) -> tresult {
		kInvalidArgument
	}

	unsafe fn normalizedParamToPlain(&self, _id: u32, value: f64) -> f64 {
		value
	}

	unsafe fn plainParamToNormalized(&self, _id: u32, value: f64) -> f64 {
		value
	}

	unsafe fn getParamNormalized(&self, id: u32) -> f64 {
		match id {
			GAIN => self.edits.gain.get(),
			_ => 0.0,
		}
	}

	unsafe fn setParamNormalized(&self, id: u32, value: f64) -> tresult {
		if id != GAIN {
			return kInvalidArgument;
		}
		self.edits.gain.set(value);
		kResultOk
	}

	unsafe fn setComponentHandler(&self, handler: *mut IComponentHandler) -> tresult {
		// SAFETY: the host passes a live handler or null, and the controller keeps its own reference.
		*self.edits.handler.borrow_mut() = unsafe { ComRef::from_raw(handler) }.map(|handler| handler.to_com_ptr());
		kResultOk
	}

	unsafe fn createView(&self, name: *const c_char) -> *mut IPlugView {
		// SAFETY: the host passes a nul-terminated view name.
		if name.is_null() || unsafe { CStr::from_ptr(name) } != c"editor" {
			return ptr::null_mut();
		}
		ComWrapper::new(View {
			edits: self.edits.clone(),
		})
		.to_com_ptr::<IPlugView>()
		.map_or(ptr::null_mut(), ComPtr::into_raw)
	}
}

/// The controller's editor, which shows nothing.
struct View {
	edits: Rc<Edits>,
}

impl Class for View {
	type Interfaces = (IPlugView,);
}

impl IPlugViewTrait for View {
	unsafe fn isPlatformTypeSupported(&self, kind: FIDString) -> tresult {
		// SAFETY: the host passes a nul-terminated platform type.
		let kind = unsafe { CStr::from_ptr(kind) };
		// SAFETY: the SDK's platform types are nul-terminated.
		let supported = [kPlatformTypeHWND, kPlatformTypeNSView, kPlatformTypeX11EmbedWindowID]
			.into_iter()
			.any(|platform| unsafe { CStr::from_ptr(platform) } == kind);
		match supported {
			true => kResultTrue,
			false => kResultFalse,
		}
	}

	/// Set the gain, as a user would.
	unsafe fn attached(&self, parent: *mut c_void, _kind: FIDString) -> tresult {
		if parent.is_null() {
			return kInvalidArgument;
		}
		let value = EDITED.into();
		self.edits.gain.set(value);
		if let Some(handler) = &*self.edits.handler.borrow() {
			// SAFETY: the handler is live while the controller holds it.
			unsafe {
				handler.beginEdit(GAIN);
				handler.performEdit(GAIN, value);
				handler.endEdit(GAIN);
			}
		}
		kResultOk
	}

	unsafe fn removed(&self) -> tresult {
		kResultOk
	}

	unsafe fn onWheel(&self, _distance: f32) -> tresult {
		kResultFalse
	}

	unsafe fn onKeyDown(&self, _key: char16, _code: int16, _modifiers: int16) -> tresult {
		kResultFalse
	}

	unsafe fn onKeyUp(&self, _key: char16, _code: int16, _modifiers: int16) -> tresult {
		kResultFalse
	}

	unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
		// SAFETY: the host passes a writable rectangle.
		unsafe {
			*size = ViewRect {
				left: 0,
				top: 0,
				right: 320,
				bottom: 160,
			}
		};
		kResultOk
	}

	unsafe fn onSize(&self, _size: *mut ViewRect) -> tresult {
		kResultOk
	}

	unsafe fn onFocus(&self, _state: TBool) -> tresult {
		kResultOk
	}

	unsafe fn setFrame(&self, _frame: *mut IPlugFrame) -> tresult {
		kResultOk
	}

	unsafe fn canResize(&self) -> tresult {
		kResultFalse
	}

	unsafe fn checkSizeConstraint(&self, _rect: *mut ViewRect) -> tresult {
		kResultOk
	}
}

impl IConnectionPointTrait for Controller {
	unsafe fn connect(&self, other: *mut IConnectionPoint) -> tresult {
		if other.is_null() { kInvalidArgument } else { kResultOk }
	}

	unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
		kResultOk
	}

	unsafe fn notify(&self, _message: *mut IMessage) -> tresult {
		kResultOk
	}
}

struct Factory;

impl Class for Factory {
	type Interfaces = (IPluginFactory,);
}

impl IPluginFactoryTrait for Factory {
	unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
		// SAFETY: the host passes a writable PFactoryInfo.
		let info = unsafe { &mut *info };
		copy_cstring("moq", &mut info.vendor);
		copy_cstring("", &mut info.url);
		copy_cstring("", &mut info.email);
		info.flags = PFactoryInfo_::FactoryFlags_::kUnicode as int32;
		kResultOk
	}

	unsafe fn countClasses(&self) -> i32 {
		2
	}

	unsafe fn getClassInfo(&self, index: i32, info: *mut PClassInfo) -> tresult {
		let (cid, category) = match index {
			0 => (Processor::CID, "Audio Module Class"),
			1 => (Controller::CID, "Component Controller Class"),
			_ => return kInvalidArgument,
		};
		// SAFETY: the host passes a writable PClassInfo.
		let info = unsafe { &mut *info };
		info.cid = cid;
		info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
		copy_cstring(category, &mut info.category);
		copy_cstring(NAME, &mut info.name);
		kResultOk
	}

	unsafe fn createInstance(&self, cid: FIDString, iid: FIDString, obj: *mut *mut c_void) -> tresult {
		// SAFETY: class and interface ids are 16-byte TUIDs.
		let cid = unsafe { *cid.cast::<TUID>() };
		let instance = match cid {
			Processor::CID => ComWrapper::new(Processor {
				channels: Cell::new(2),
				gain: AtomicU32::new(DEFAULT_GAIN.to_bits()),
			})
			.to_com_ptr::<FUnknown>(),
			Controller::CID => ComWrapper::new(Controller {
				edits: Rc::new(Edits {
					gain: Cell::new(DEFAULT_GAIN.into()),
					handler: RefCell::default(),
				}),
			})
			.to_com_ptr::<FUnknown>(),
			_ => return kInvalidArgument,
		};
		let Some(instance) = instance else {
			return kNoInterface;
		};
		let ptr = instance.as_ptr();
		// SAFETY: `ptr` is live while `instance` holds its reference, and
		// queryInterface adds the caller's own before `instance` drops.
		unsafe { ((*(*ptr).vtbl).queryInterface)(ptr, iid.cast(), obj) }
	}
}

/// The module's class factory, with one reference for the caller.
#[unsafe(no_mangle)]
extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
	ComWrapper::new(Factory)
		.to_com_ptr::<IPluginFactory>()
		.map_or(ptr::null_mut(), |factory| factory.into_raw())
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleEntry(_handle: *mut c_void) -> bool {
	true
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleExit() -> bool {
	true
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn InitDll() -> bool {
	true
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn ExitDll() -> bool {
	true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn BundleEntry(_bundle: *mut c_void) -> bool {
	true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn BundleExit() -> bool {
	true
}
