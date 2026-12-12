//! Hosting a CLAP plugin through clack.

use std::ffi::CString;
use std::path::Path;

use clack_extensions::audio_ports::{AudioPortInfoBuffer, PluginAudioPorts};
use clack_extensions::latency::PluginLatency;
use clack_host::prelude::*;

use super::{Instance, Opened, Setup, check_channels, deinterleave, interleave};

/// The host side of the plugin's callbacks.
struct Handlers;

/// Ignores every request: the host processes each block the chain sends as it
/// arrives and never restarts or schedules main-thread work, so there is nothing
/// a plugin could ask for that would change what it does.
struct Shared;

impl SharedHandler<'_> for Shared {
	fn request_restart(&self) {}
	fn request_process(&self) {}
	fn request_callback(&self) {}
}

impl HostHandlers for Handlers {
	type Shared<'a> = Shared;
	type MainThread<'a> = ();
	type AudioProcessor<'a> = ();
}

/// Planar buffers for every port in one direction, one plane per channel.
type Ports = Vec<Vec<Vec<f32>>>;

pub(super) fn open(path: &Path, id: Option<&str>, setup: &Setup) -> Result<Opened, String> {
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
	let mut instance = PluginInstance::<Handlers>::new(|_| Shared, |_| (), &entry, &plugin_id, &info)
		.map_err(|error| format!("instantiating {name}: {error}"))?;

	let (inputs, outputs) = ports(&mut instance, setup).map_err(|error| format!("{name}: {error}"))?;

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

	let clap = Clap {
		channels: setup.channels as usize,
		input_ports: AudioPorts::with_capacity(inputs.iter().map(Vec::len).sum(), inputs.len()),
		output_ports: AudioPorts::with_capacity(outputs.iter().map(Vec::len).sum(), outputs.len()),
		inputs,
		outputs,
		processor: Some(processor),
		instance,
	};
	Ok(Opened {
		instance: Box::new(clap),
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

/// An active, processing CLAP plugin.
struct Clap {
	/// The source's interleaved channel count.
	channels: usize,
	/// The planar buffers for each port; port 0 is the main one, and the rest
	/// (side chains, auxiliary outputs) carry silence in and are dropped out.
	inputs: Ports,
	outputs: Ports,
	input_ports: AudioPorts,
	output_ports: AudioPorts,
	/// Always `Some` until [`Drop`] takes it to deactivate the plugin.
	processor: Option<StartedPluginAudioProcessor<Handlers>>,
	instance: PluginInstance<Handlers>,
}

impl Instance for Clap {
	fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), String> {
		let processor = self.processor.as_mut().ok_or("the plugin is no longer active")?;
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
		processor
			.process(
				&audio_inputs,
				&mut audio_outputs,
				&InputEvents::empty(),
				&mut OutputEvents::void(),
				None,
				None,
			)
			.map_err(|error| format!("processing: {error}"))?;

		interleave(&self.outputs[0], self.channels, output);
		Ok(())
	}
}

impl Drop for Clap {
	fn drop(&mut self) {
		// clack leaks an instance whose processor is still alive, so stop and
		// deactivate here, before the instance itself is destroyed.
		if let Some(processor) = self.processor.take() {
			self.instance.deactivate(processor.stop_processing());
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn setup(channels: u32) -> Setup {
		Setup {
			sample_rate: 48_000,
			channels,
			max_frames: 64,
		}
	}

	#[test]
	fn half_halves_stereo_and_mono() {
		let path = super::super::test_plugins();

		let Opened { mut instance, name, .. } = open(&path, Some("dev.moq.test.half"), &setup(2)).unwrap();
		assert!(!name.is_empty());
		let input = [0.5, -1.0, 0.25, 1.0, 0.0, 0.75];
		let mut output = [9.0; 6];
		instance.process(&input, &mut output).unwrap();
		assert_eq!(output, input.map(|sample| sample * 0.5));

		// A mono source feeds both sides of the stereo plugin and averages back.
		let Opened { mut instance, .. } = open(&path, Some("dev.moq.test.half"), &setup(1)).unwrap();
		let input = [0.5, -1.0, 0.25];
		let mut output = [9.0; 3];
		instance.process(&input, &mut output).unwrap();
		assert_eq!(output, input.map(|sample| sample * 0.5));
	}

	#[test]
	fn unknown_id_lists_the_ids() {
		let path = super::super::test_plugins();
		let Err(error) = open(&path, Some("dev.moq.test.missing"), &setup(2)) else {
			panic!("opened a plugin that does not exist");
		};
		assert!(error.contains("dev.moq.test.half"), "{error}");
		assert!(error.contains("dev.moq.test.crash"), "{error}");
	}

	#[test]
	fn no_id_picks_the_first() {
		let path = super::super::test_plugins();
		let Opened { mut instance, .. } = open(&path, None, &setup(2)).unwrap();
		let mut output = [0.0; 2];
		instance.process(&[1.0, -1.0], &mut output).unwrap();
		assert_eq!(output, [0.5, -0.5]);
	}
}
