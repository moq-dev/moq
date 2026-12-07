//! The CLAP entry: `dev.moq.test.half`, `dev.moq.test.hang`, and `dev.moq.test.crash`,
//! each with one stereo input and output.

use std::ffi::CStr;

use clack_extensions::audio_ports::{
	AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts, PluginAudioPortsImpl,
};
use clack_plugin::entry::prelude::*;
use clack_plugin::prelude::*;

const HALF: u8 = 0;
const HANG: u8 = 1;
const CRASH: u8 = 2;

pub struct TestEntry {
	factory: PluginFactoryWrapper<Factory>,
}

impl Entry for TestEntry {
	fn new(_bundle_path: Option<&CStr>) -> Result<Self, EntryLoadError> {
		let descriptors = ["half", "hang", "crash"]
			.map(|kind| PluginDescriptor::new(&format!("dev.moq.test.{kind}"), &format!("Test {kind}")));
		Ok(Self {
			factory: PluginFactoryWrapper::new(Factory { descriptors }),
		})
	}

	fn declare_factories<'a>(&'a self, builder: &mut EntryFactories<'a>) {
		builder.register_factory(&self.factory);
	}
}

clack_export_entry!(TestEntry);

struct Factory {
	/// Indexed by the plugin's kind.
	descriptors: [PluginDescriptor; 3],
}

impl PluginFactoryImpl for Factory {
	fn plugin_count(&self) -> u32 {
		self.descriptors.len() as u32
	}

	fn plugin_descriptor(&self, index: u32) -> Option<&PluginDescriptor> {
		self.descriptors.get(index as usize)
	}

	fn create_plugin<'a>(&'a self, host_info: HostInfo<'a>, plugin_id: &CStr) -> Option<PluginInstance<'a>> {
		let kind = self
			.descriptors
			.iter()
			.position(|descriptor| descriptor.id() == Some(plugin_id))?;
		let descriptor = &self.descriptors[kind];
		Some(match kind as u8 {
			HALF => instance::<HALF>(host_info, descriptor),
			HANG => instance::<HANG>(host_info, descriptor),
			_ => instance::<CRASH>(host_info, descriptor),
		})
	}
}

fn instance<'a, const KIND: u8>(host_info: HostInfo<'a>, descriptor: &'a PluginDescriptor) -> PluginInstance<'a> {
	PluginInstance::new::<Fixture<KIND>>(host_info, descriptor, |_| Ok(()), |_, _| Ok(MainThread))
}

struct Fixture<const KIND: u8>;

impl<const KIND: u8> Plugin for Fixture<KIND> {
	type AudioProcessor<'a> = Processor<KIND>;
	type Shared<'a> = ();
	type MainThread<'a> = MainThread;

	fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&()>) {
		builder.register::<PluginAudioPorts>();
	}
}

struct MainThread;

impl PluginMainThread<'_, ()> for MainThread {}

impl PluginAudioPortsImpl for MainThread {
	fn count(&self, _is_input: bool) -> u32 {
		1
	}

	fn get(&self, index: u32, _is_input: bool, writer: &mut AudioPortInfoWriter) {
		if index == 0 {
			writer.set(&AudioPortInfo {
				id: ClapId::new(0),
				name: b"main",
				channel_count: 2,
				flags: AudioPortFlags::IS_MAIN,
				port_type: Some(AudioPortType::STEREO),
				in_place_pair: None,
			});
		}
	}
}

struct Processor<const KIND: u8>;

impl<'a, const KIND: u8> PluginAudioProcessor<'a, (), MainThread> for Processor<KIND> {
	fn activate(
		_host: HostAudioProcessorHandle<'a>,
		_main_thread: &MainThread,
		_shared: &'a (),
		_config: PluginAudioConfiguration,
	) -> Result<Self, PluginError> {
		Ok(Self)
	}

	fn process(&mut self, _process: Process, mut audio: Audio, _events: Events) -> Result<ProcessStatus, PluginError> {
		match KIND {
			HANG => loop {
				std::thread::park();
			},
			CRASH => std::process::abort(),
			_ => {}
		}
		for mut port in &mut audio {
			let Some(channels) = port.channels()?.into_f32() else {
				continue;
			};
			for channel in channels {
				match channel {
					ChannelPair::InputOutput(input, output) => {
						for (input, output) in input.iter().zip(output) {
							*output = input * 0.5;
						}
					}
					ChannelPair::InPlace(samples) => samples.iter_mut().for_each(|sample| *sample *= 0.5),
					ChannelPair::OutputOnly(samples) => samples.fill(0.0),
					ChannelPair::InputOnly(_) => {}
				}
			}
		}
		Ok(ProcessStatus::Continue)
	}
}
