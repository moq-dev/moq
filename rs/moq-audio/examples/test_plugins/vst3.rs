//! A VST3 module with one processor that halves its input, plus its controller.
//!
//! The processor accepts a mono or stereo main bus. Its state is a 4-byte gain
//! that the controller insists on reading back through `setComponentState`, so
//! a host whose state stream is broken fails to open it.

use std::cell::Cell;
use std::ffi::{c_char, c_void};
use std::{ptr, slice};

use ::vst3::Steinberg::Vst::*;
use ::vst3::Steinberg::*;
use ::vst3::{Class, ComWrapper, uid};

const NAME: &str = "Half";
const GAIN: f32 = 0.5;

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

	unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
		kResultOk
	}

	unsafe fn getState(&self, state: *mut IBStream) -> tresult {
		let mut bytes = GAIN.to_le_bytes();
		let mut written = 0;
		// SAFETY: the host passes a live stream, and `bytes` outlives the call.
		let result =
			unsafe { ((*(*state).vtbl).write)(state, bytes.as_mut_ptr().cast(), bytes.len() as i32, &mut written) };
		if result != kResultOk || written != bytes.len() as i32 {
			return kResultFalse;
		}
		kResultOk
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
					*output = input * GAIN;
				}
			}
		}
		kResultOk
	}

	unsafe fn getTailSamples(&self) -> u32 {
		0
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

struct Controller;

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
		let mut bytes = [0u8; 4];
		let mut read = 0;
		// SAFETY: the host passes a live stream, and `bytes` outlives the call.
		let result =
			unsafe { ((*(*state).vtbl).read)(state, bytes.as_mut_ptr().cast(), bytes.len() as i32, &mut read) };
		if result != kResultOk || read != bytes.len() as i32 || f32::from_le_bytes(bytes) != GAIN {
			return kResultFalse;
		}
		kResultOk
	}

	unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
		kResultOk
	}

	unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
		kResultOk
	}

	unsafe fn getParameterCount(&self) -> i32 {
		0
	}

	unsafe fn getParameterInfo(&self, _index: i32, _info: *mut ParameterInfo) -> tresult {
		kInvalidArgument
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

	unsafe fn getParamNormalized(&self, _id: u32) -> f64 {
		0.0
	}

	unsafe fn setParamNormalized(&self, _id: u32, _value: f64) -> tresult {
		kInvalidArgument
	}

	unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
		kResultOk
	}

	unsafe fn createView(&self, _name: *const c_char) -> *mut IPlugView {
		ptr::null_mut()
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
			Processor::CID => ComWrapper::new(Processor { channels: Cell::new(2) }).to_com_ptr::<FUnknown>(),
			Controller::CID => ComWrapper::new(Controller).to_com_ptr::<FUnknown>(),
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
