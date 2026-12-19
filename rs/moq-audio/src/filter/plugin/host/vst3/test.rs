use super::*;
use crate::filter::plugin::host::Harness;

const PROCESSOR: &str = "6D6F714148616C6650726F6300000001";

fn setup(channels: u32) -> Setup {
	Setup {
		sample_rate: 48_000,
		channels,
		max_frames: 256,
	}
}

/// Open a test plugin, failing with the host's message.
fn open_test(id: Option<&str>, channels: u32, state: Option<&State>) -> Result<Opened<Vst3>, String> {
	let harness = Harness::new();
	open(
		&super::super::test_plugins(),
		id,
		&setup(channels),
		state,
		&harness.context,
	)
}

/// Tear a test plugin down as the host does, audio side first: the plugin
/// side holds the library both run from.
fn close(plugin: Vst3, audio: Vst3Audio) {
	audio.stop();
	plugin.close(());
}

fn halves(channels: u32) {
	let Opened {
		plugin,
		mut audio,
		name,
		..
	} = open_test(None, channels, None).unwrap();
	assert_eq!(name, "Half");
	// A full block, then a shorter one, through the same buffers.
	for frames in [256, 100] {
		let input: Vec<f32> = (0..frames * channels as usize)
			.map(|index| index as f32 / 1000.0)
			.collect();
		let mut output = vec![0.0; input.len()];
		audio.process(&input, &mut output).unwrap();
		let expected: Vec<f32> = input.iter().map(|sample| sample * 0.5).collect();
		assert_eq!(output, expected);
	}
	close(plugin, audio);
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
		let opened = open_test(Some(&id), 2, None).unwrap();
		assert_eq!(opened.name, "Half");
	}
}

#[test]
fn unknown_id_lists_classes() {
	let Err(error) = open_test(Some("00000000000000000000000000000000"), 2, None) else {
		panic!("an unknown id opened");
	};
	assert!(error.contains(&format!("Half ({PROCESSOR})")), "{error}");
}

#[test]
fn state_loads_and_saves() {
	let Opened { mut plugin, audio, .. } = open_test(None, 2, None).unwrap();
	let saved = plugin.save().unwrap().expect("the plugin keeps settings");
	assert_eq!(
		saved.parts(),
		Parts::Vst3 {
			component: &0.5f32.to_le_bytes(),
			controller: b"moqc",
		}
	);
	close(plugin, audio);

	let quarter = State::vst3(&0.25f32.to_le_bytes(), b"moqc").unwrap();
	let Opened {
		mut plugin, mut audio, ..
	} = open_test(None, 2, Some(&quarter)).unwrap();
	let mut output = [0.0; 2];
	audio.process(&[1.0, -1.0], &mut output).unwrap();
	assert_eq!(output, [0.25, -0.25]);
	assert_eq!(plugin.save().unwrap(), Some(quarter));
	close(plugin, audio);
}

#[test]
fn edits_reach_the_processor() {
	let Opened {
		mut plugin, mut audio, ..
	} = open_test(None, 2, None).unwrap();
	audio.edit(0, 0.25);
	audio.flush().unwrap();
	let saved = plugin.save().unwrap().expect("the plugin keeps settings");
	let Parts::Vst3 { component, .. } = saved.parts() else {
		panic!("a VST3 plugin saved {saved:?}");
	};
	assert_eq!(component, 0.25f32.to_le_bytes());
	let mut output = [0.0; 2];
	audio.process(&[1.0, -1.0], &mut output).unwrap();
	assert_eq!(output, [0.25, -0.25]);
	close(plugin, audio);
}

/// A controller that changes its values at once, as a preset does, asks the
/// host to read them back, which hands them to the processor.
#[test]
fn changed_parameters_reach_the_processor() {
	let harness = Harness::new();
	let Opened {
		mut plugin, mut audio, ..
	} = open(&super::super::test_plugins(), None, &setup(2), None, &harness.context).unwrap();
	let edit = plugin.edit.clone().expect("an edit controller");
	// SAFETY: `edit` is live and initialized.
	assert_eq!(unsafe { edit.setParamNormalized(0, 0.25) }, kResultOk);
	let handler = plugin._handler.to_com_ptr::<IComponentHandler>().unwrap();
	// SAFETY: the handler is live.
	let restart = unsafe { handler.restartComponent(RestartFlags_::kParamValuesChanged as int32) };
	assert_eq!(restart, kResultOk);
	assert!(matches!(harness.tasks.try_recv(), Ok(Task::Parameters)));

	plugin.parameters();
	// What the audio thread does with each.
	for work in harness.work.try_iter() {
		if let Work::Edit { id, value } = work {
			audio.edit(id, value);
		}
	}
	audio.flush().unwrap();
	let saved = plugin.save().unwrap().expect("the plugin keeps settings");
	let Parts::Vst3 { component, .. } = saved.parts() else {
		panic!("a VST3 plugin saved {saved:?}");
	};
	assert_eq!(component, 0.25f32.to_le_bytes());
	// Our references go before the library they point into unloads.
	drop((edit, handler));
	close(plugin, audio);
}

/// A component that keeps no settings of its own saves an empty part, which
/// loads without asking it to take one.
#[test]
fn controller_only_state_loads() {
	let state = State::vst3(&[], b"moqc").unwrap();
	let Opened { mut plugin, audio, .. } = open_test(None, 2, Some(&state)).unwrap();
	let saved = plugin.save().unwrap().expect("the plugin keeps settings");
	// The component kept its defaults.
	assert_eq!(saved, State::vst3(&0.5f32.to_le_bytes(), b"moqc").unwrap());
	close(plugin, audio);
}

#[test]
fn refused_state_fails_to_open() {
	for (state, part) in [
		(
			State::vst3(&2.0f32.to_le_bytes(), b"moqc").unwrap(),
			"IComponent::setState",
		),
		(
			State::vst3(&0.25f32.to_le_bytes(), b"junk").unwrap(),
			"IEditController::setState",
		),
	] {
		let Err(error) = open_test(None, 2, Some(&state)) else {
			panic!("opened with {state:?}");
		};
		assert!(error.contains(part), "{error}");
	}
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
			pointer.seek(0, IBStream_::IStreamSeekMode_::kIBSeekSet as _, &mut position),
			kResultOk
		);
		assert_eq!(pointer.read(back.as_mut_ptr().cast(), 8, &mut read), kResultOk);
	}
	assert_eq!((written, position, read), (5, 0, 5));
	assert_eq!(&back[..5], b"state");
}

/// Saved controller settings refuse to load when no controller takes them,
/// rather than vanish, while component settings still load without one.
#[test]
fn controller_settings_need_a_controller_that_takes_them() {
	let Opened { plugin, audio, .. } = open_test(None, 2, None).unwrap();
	let state = State::vst3(&0.25f32.to_le_bytes(), b"moqc").unwrap();
	let error = load(&plugin.component, None, &state).unwrap_err();
	assert!(error.contains("no edit controller"), "{error}");
	let deaf = ComWrapper::new(Deaf).to_com_ptr::<IEditController>().unwrap();
	let error = load(&plugin.component, Some(&deaf), &state).unwrap_err();
	assert!(error.contains("IEditController::setState"), "{error}");
	let component_only = State::vst3(&0.25f32.to_le_bytes(), b"").unwrap();
	load(&plugin.component, None, &component_only).unwrap();
	close(plugin, audio);
}

/// An edit controller that implements no settings of its own.
struct Deaf;

impl Class for Deaf {
	type Interfaces = (IEditController,);
}

impl IPluginBaseTrait for Deaf {
	unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
		kResultOk
	}

	unsafe fn terminate(&self) -> tresult {
		kResultOk
	}
}

impl IEditControllerTrait for Deaf {
	unsafe fn setComponentState(&self, _state: *mut IBStream) -> tresult {
		kResultOk
	}

	unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
		kNotImplemented
	}

	unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
		kNotImplemented
	}

	unsafe fn getParameterCount(&self) -> i32 {
		0
	}

	unsafe fn getParameterInfo(&self, _index: i32, _info: *mut ParameterInfo) -> tresult {
		kInvalidArgument
	}

	unsafe fn getParamStringByValue(&self, _id: u32, _value: f64, _string: *mut String128) -> tresult {
		kNotImplemented
	}

	unsafe fn getParamValueByString(&self, _id: u32, _string: *mut TChar, _value: *mut f64) -> tresult {
		kNotImplemented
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
		kNotImplemented
	}

	unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
		kResultOk
	}

	unsafe fn createView(&self, _name: *const c_char) -> *mut IPlugView {
		ptr::null_mut()
	}
}
