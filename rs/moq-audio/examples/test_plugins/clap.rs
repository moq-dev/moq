//! The CLAP entry: `dev.moq.test.half`, `dev.moq.test.hang`, `dev.moq.test.crash`,
//! `dev.moq.test.delay` (halves, [`DELAY`] frames late, printing to stdout as it
//! goes), `dev.moq.test.stall` (never finishes activating), `dev.moq.test.embed`,
//! and `dev.moq.test.close`, each with one stereo input and output.
//!
//! `half`, `embed`, and `close` scale by a gain parameter, 0.5 until changed,
//! and save it as their state, followed by whatever padding the state they
//! loaded had, which lets a test make a state as large as it likes. `stall`
//! takes the same state, so a test can change it while the plugin loads. Each
//! of the first three has an editor that sets the gain to [`EDITED`] as it shows, as a user would: `half`'s floats in a window of its
//! own, which it never actually opens, so it runs headless, `embed`'s sits in
//! the host's window, and `close`'s floats like `half`'s but then closes
//! itself. `crash` has a floating editor too, which crashes as it shows, and
//! `hang`'s never finishes showing.

use std::ffi::CStr;
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use clack_extensions::audio_ports::{
	AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts, PluginAudioPortsImpl,
};
use clack_extensions::gui::{GuiConfiguration, GuiSize, HostGui, PluginGui, PluginGuiImpl, Window};
use clack_extensions::latency::{PluginLatency, PluginLatencyImpl};
use clack_extensions::params::{
	HostParams, ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, PluginAudioProcessorParams,
	PluginMainThreadParams, PluginParams,
};
use clack_extensions::state::{PluginState, PluginStateImpl};
use clack_plugin::entry::prelude::*;
use clack_plugin::events::Pckn;
use clack_plugin::events::event_types::{ParamGestureBeginEvent, ParamGestureEndEvent, ParamValueEvent};
use clack_plugin::prelude::*;
use clack_plugin::stream::{InputStream, OutputStream};
use clack_plugin::utils::Cookie;

const HALF: u8 = 0;
const HANG: u8 = 1;
const CRASH: u8 = 2;
const DELAY_KIND: u8 = 3;
const STALL: u8 = 4;
const EMBED: u8 = 5;
const CLOSE: u8 = 6;

/// Frames `dev.moq.test.delay` delays its output by, and reports.
pub const DELAY: usize = 240;

/// The gain parameter's id.
const GAIN: ClapId = ClapId::new(0);

/// The gain until something changes it.
const DEFAULT_GAIN: f32 = 0.5;

/// The gain an editor sets as it shows.
pub const EDITED: f32 = 0.25;

pub struct TestEntry {
	factory: PluginFactoryWrapper<Factory>,
}

impl Entry for TestEntry {
	fn new(_bundle_path: Option<&CStr>) -> Result<Self, EntryLoadError> {
		let descriptors = ["half", "hang", "crash", "delay", "stall", "embed", "close"]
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
	descriptors: [PluginDescriptor; 7],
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
			STALL => instance::<STALL>(host_info, descriptor),
			EMBED => instance::<EMBED>(host_info, descriptor),
			_ => instance::<CLOSE>(host_info, descriptor),
		})
	}
}

fn instance<'a, const KIND: u8>(host_info: HostInfo<'a>, descriptor: &'a PluginDescriptor) -> PluginInstance<'a> {
	PluginInstance::new::<Fixture<KIND>>(
		host_info,
		descriptor,
		|_| {
			Ok(Shared {
				gain: AtomicU32::new(DEFAULT_GAIN.to_bits()),
				edited: AtomicBool::new(false),
				padding: Mutex::default(),
			})
		},
		|host, shared| {
			Ok(MainThread {
				kind: KIND,
				host,
				shared,
			})
		},
	)
}

/// Whether a plugin of this kind has the gain parameter and its state.
const fn tunable(kind: u8) -> bool {
	matches!(kind, HALF | EMBED | CLOSE | STALL)
}

/// Whether a plugin of this kind has an editor.
const fn editor(kind: u8) -> bool {
	matches!(kind, HALF | EMBED | CLOSE | CRASH | HANG)
}

struct Shared {
	gain: AtomicU32,
	/// The editor changed the gain, which the host has not heard of yet.
	edited: AtomicBool,
	/// What followed the gain in the loaded state, saved again after it.
	padding: Mutex<Vec<u8>>,
}

impl PluginShared<'_> for Shared {}

impl Shared {
	fn gain(&self) -> f32 {
		f32::from_bits(self.gain.load(Ordering::Acquire))
	}

	fn set_gain(&self, gain: f32) {
		self.gain.store(gain.to_bits(), Ordering::Release);
	}

	/// Take the host's changes to the gain, and tell it of the editor's, as one gesture.
	fn exchange(&self, input: &InputEvents, output: &mut OutputEvents) {
		for event in input {
			if let Some(value) = event.as_event::<ParamValueEvent>()
				&& value.param_id() == Some(GAIN)
			{
				self.set_gain(value.value() as f32);
			}
		}
		if self.edited.swap(false, Ordering::AcqRel) {
			let _ = output.try_push(ParamGestureBeginEvent::new(0, GAIN));
			let _ = output.try_push(ParamValueEvent::new(0, GAIN, Pckn::match_all(), self.gain().into()));
			let _ = output.try_push(ParamGestureEndEvent::new(0, GAIN));
		}
	}
}

struct Fixture<const KIND: u8>;

impl<const KIND: u8> Plugin for Fixture<KIND> {
	type AudioProcessor<'a> = Processor<'a, KIND>;
	type Shared<'a> = Shared;
	type MainThread<'a> = MainThread<'a>;

	fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&Shared>) {
		builder.register::<PluginAudioPorts>();
		builder.register::<PluginLatency>();
		if tunable(KIND) {
			builder.register::<PluginParams>();
			builder.register::<PluginState>();
		}
		if editor(KIND) {
			builder.register::<PluginGui>();
		}
	}
}

struct MainThread<'a> {
	kind: u8,
	host: HostMainThreadHandle<'a>,
	shared: &'a Shared,
}

impl<'a> PluginMainThread<'a, Shared> for MainThread<'a> {}

impl PluginLatencyImpl for MainThread<'_> {
	fn get(&self) -> u32 {
		match self.kind {
			DELAY_KIND => DELAY as u32,
			_ => 0,
		}
	}
}

impl PluginAudioPortsImpl for MainThread<'_> {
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

impl PluginMainThreadParams for MainThread<'_> {
	fn count(&self) -> u32 {
		1
	}

	fn get_info(&self, index: u32, info: &mut ParamInfoWriter) {
		if index == 0 {
			info.set(&ParamInfo {
				id: GAIN,
				flags: ParamInfoFlags::IS_AUTOMATABLE,
				cookie: Cookie::default(),
				name: b"Gain",
				module: b"",
				min_value: 0.0,
				max_value: 1.0,
				default_value: DEFAULT_GAIN.into(),
			});
		}
	}

	fn get_value(&self, id: ClapId) -> Option<f64> {
		(id == GAIN).then(|| self.shared.gain().into())
	}

	fn value_to_text(&self, _id: ClapId, value: f64, writer: &mut ParamDisplayWriter) -> std::fmt::Result {
		write!(writer, "{value}")
	}

	fn text_to_value(&self, _id: ClapId, text: &CStr) -> Option<f64> {
		text.to_str().ok()?.parse().ok()
	}

	fn flush(&self, input: &InputEvents, output: &mut OutputEvents) {
		self.shared.exchange(input, output);
	}
}

impl PluginStateImpl for MainThread<'_> {
	fn save(&self, output: &mut OutputStream) -> Result<(), PluginError> {
		output.write_all(&self.shared.gain().to_le_bytes())?;
		output.write_all(&self.shared.padding.lock().expect("not poisoned"))?;
		Ok(())
	}

	/// Refuse anything but a gain in range, then padding.
	fn load(&self, input: &mut InputStream) -> Result<(), PluginError> {
		let mut bytes = Vec::new();
		input.read_to_end(&mut bytes)?;
		let (gain, padding) = bytes
			.split_first_chunk::<4>()
			.ok_or(PluginError::Message("the state has no gain"))?;
		let gain = f32::from_le_bytes(*gain);
		if !(0.0..=1.0).contains(&gain) {
			return Err(PluginError::Message("the gain is out of range"));
		}
		self.shared.set_gain(gain);
		*self.shared.padding.lock().expect("not poisoned") = padding.to_vec();
		Ok(())
	}
}

impl PluginGuiImpl for MainThread<'_> {
	fn is_api_supported(&self, configuration: GuiConfiguration) -> bool {
		configuration.is_floating == (self.kind != EMBED)
	}

	fn get_preferred_api(&self) -> Option<GuiConfiguration<'_>> {
		None
	}

	fn create(&self, configuration: GuiConfiguration) -> Result<(), PluginError> {
		match self.is_api_supported(configuration) {
			true => Ok(()),
			false => Err(PluginError::Message("unsupported editor")),
		}
	}

	fn destroy(&self) {}

	fn set_scale(&self, _scale: f64) -> Result<(), PluginError> {
		Ok(())
	}

	fn get_size(&self) -> Option<GuiSize> {
		Some(GuiSize {
			width: 320,
			height: 160,
		})
	}

	fn set_size(&self, _size: GuiSize) -> Result<(), PluginError> {
		Ok(())
	}

	fn set_parent(&self, _window: Window) -> Result<(), PluginError> {
		match self.kind {
			EMBED => Ok(()),
			_ => Err(PluginError::Message("the editor floats")),
		}
	}

	fn set_transient(&self, _window: Window) -> Result<(), PluginError> {
		Ok(())
	}

	/// Set the gain, as a user would.
	fn show(&self) -> Result<(), PluginError> {
		if self.kind == CRASH {
			std::process::abort();
		}
		if self.kind == HANG {
			loop {
				std::thread::park();
			}
		}
		self.shared.set_gain(EDITED);
		self.shared.edited.store(true, Ordering::Release);
		if let Some(params) = self.host.get_extension::<HostParams>() {
			params.request_flush(&self.host);
		}
		if self.kind == CLOSE
			&& let Some(gui) = self.host.get_extension::<HostGui>()
		{
			gui.closed(&self.host, false);
		}
		Ok(())
	}

	fn hide(&self) -> Result<(), PluginError> {
		Ok(())
	}
}

struct Processor<'a, const KIND: u8> {
	/// Each channel's last [`DELAY`] input samples, for `dev.moq.test.delay`.
	lines: [Vec<f32>; 2],
	shared: &'a Shared,
}

impl<'a, const KIND: u8> PluginAudioProcessor<'a, Shared, MainThread<'a>> for Processor<'a, KIND> {
	fn activate(
		_host: HostAudioProcessorHandle<'a>,
		_main_thread: &MainThread<'a>,
		shared: &'a Shared,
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
			shared,
		})
	}

	fn process(&mut self, _process: Process, mut audio: Audio, events: Events) -> Result<ProcessStatus, PluginError> {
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
		self.shared.exchange(events.input, events.output);
		let gain = self.shared.gain();
		for mut port in &mut audio {
			let Some(channels) = port.channels()?.into_f32() else {
				continue;
			};
			for channel in channels {
				match channel {
					ChannelPair::InputOutput(input, output) => {
						for (input, output) in input.iter().zip(output) {
							*output = input * gain;
						}
					}
					ChannelPair::InPlace(samples) => samples.iter_mut().for_each(|sample| *sample *= gain),
					ChannelPair::OutputOnly(samples) => samples.fill(0.0),
					ChannelPair::InputOnly(_) => {}
				}
			}
		}
		Ok(ProcessStatus::Continue)
	}
}

impl<const KIND: u8> PluginAudioProcessorParams for Processor<'_, KIND> {
	fn flush(&mut self, input: &InputEvents, output: &mut OutputEvents) {
		self.shared.exchange(input, output);
	}
}

impl<const KIND: u8> Processor<'_, KIND> {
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
