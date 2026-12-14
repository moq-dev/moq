//! The CLAP entry: `dev.moq.test.half`, `dev.moq.test.hang`, `dev.moq.test.crash`,
//! `dev.moq.test.delay` (halves, [`DELAY`] frames late, printing to stdout as it
//! goes), and `dev.moq.test.stall` (never finishes activating), each with one
//! stereo input and output.

use std::ffi::CStr;

use clack_extensions::audio_ports::{
	AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts, PluginAudioPortsImpl,
};
use clack_extensions::latency::{PluginLatency, PluginLatencyImpl};
use clack_plugin::entry::prelude::*;
use clack_plugin::prelude::*;

const HALF: u8 = 0;
const HANG: u8 = 1;
const CRASH: u8 = 2;
const DELAY_KIND: u8 = 3;
const STALL: u8 = 4;

/// Frames `dev.moq.test.delay` delays its output by, and reports.
pub const DELAY: usize = 240;

pub struct TestEntry {
	factory: PluginFactoryWrapper<Factory>,
}

impl Entry for TestEntry {
	fn new(_bundle_path: Option<&CStr>) -> Result<Self, EntryLoadError> {
		let descriptors = ["half", "hang", "crash", "delay", "stall"]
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
	descriptors: [PluginDescriptor; 5],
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
			CRASH => instance::<CRASH>(host_info, descriptor),
			DELAY_KIND => instance::<DELAY_KIND>(host_info, descriptor),
			_ => instance::<STALL>(host_info, descriptor),
		})
	}
}

fn instance<'a, const KIND: u8>(host_info: HostInfo<'a>, descriptor: &'a PluginDescriptor) -> PluginInstance<'a> {
	PluginInstance::new::<Fixture<KIND>>(host_info, descriptor, |_| Ok(()), |_, _| Ok(MainThread { kind: KIND }))
}

struct Fixture<const KIND: u8>;

impl<const KIND: u8> Plugin for Fixture<KIND> {
	type AudioProcessor<'a> = Processor<KIND>;
	type Shared<'a> = ();
	type MainThread<'a> = MainThread;

	fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&()>) {
		builder.register::<PluginAudioPorts>();
		builder.register::<PluginLatency>();
	}
}

struct MainThread {
	kind: u8,
}

impl PluginMainThread<'_, ()> for MainThread {}

impl PluginLatencyImpl for MainThread {
	fn get(&self) -> u32 {
		match self.kind {
			DELAY_KIND => DELAY as u32,
			_ => 0,
		}
	}
}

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

struct Processor<const KIND: u8> {
	/// Each channel's last [`DELAY`] input samples, for `dev.moq.test.delay`.
	lines: [Vec<f32>; 2],
}

impl<'a, const KIND: u8> PluginAudioProcessor<'a, (), MainThread> for Processor<KIND> {
	fn activate(
		_host: HostAudioProcessorHandle<'a>,
		_main_thread: &MainThread,
		_shared: &'a (),
		_config: PluginAudioConfiguration,
	) -> Result<Self, PluginError> {
		match KIND {
			STALL => loop {
				std::thread::park();
			},
			DELAY_KIND => println!("dev.moq.test.delay: activating"),
			_ => {}
		}
		Ok(Self {
			lines: [vec![0.0; DELAY], vec![0.0; DELAY]],
		})
	}

	fn process(&mut self, _process: Process, mut audio: Audio, _events: Events) -> Result<ProcessStatus, PluginError> {
		match KIND {
			HANG => loop {
				std::thread::park();
			},
			CRASH => std::process::abort(),
			DELAY_KIND => {
				println!("dev.moq.test.delay: processing");
				return self.delay(audio);
			}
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

impl<const KIND: u8> Processor<KIND> {
	/// Halve the main port's stereo input into its output, [`DELAY`] frames late.
	fn delay(&mut self, mut audio: Audio) -> Result<ProcessStatus, PluginError> {
		let Some(mut port) = audio.port_pair(0) else {
			return Ok(ProcessStatus::Continue);
		};
		let Some(channels) = port.channels()?.into_f32() else {
			return Ok(ProcessStatus::Continue);
		};
		for (channel, line) in channels.into_iter().zip(&mut self.lines) {
			let ChannelPair::InputOutput(input, output) = channel else {
				continue;
			};
			line.extend(input.iter().map(|sample| sample * 0.5));
			let rest = line.split_off(input.len());
			output.copy_from_slice(&std::mem::replace(line, rest));
		}
		Ok(ProcessStatus::Continue)
	}
}
