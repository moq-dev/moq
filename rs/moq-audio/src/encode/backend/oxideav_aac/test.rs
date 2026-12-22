use std::f32::consts::TAU;

use super::*;
use crate::decode;
use crate::encode::{Codec, Encoder, Input};

const RATE: u32 = 48_000;

fn config(rate: u32, layout: Layout, bitrate: Option<u64>) -> Config {
	Config {
		bitrate: bitrate.map(moq_net::bandwidth::Rate::from_bps),
		..Config::from_input(Codec::Aac, &Input::new(rate, layout))
	}
}

/// Encode all of `pcm`, tail included, checking the padding the front end reports.
fn encode(config: &Config, pcm: &[f32]) -> (hang::catalog::AudioConfig, Vec<Bytes>) {
	let mut encoder = Encoder::new(config).unwrap();
	assert_eq!((encoder.name(), encoder.delay()), (NAME, 1024));
	let catalog = encoder.catalog();
	let channels = config.layout.channels() as usize;
	let mut packets = Vec::new();
	let mut frames = pcm.chunks_exact(1024 * channels);
	for frame in &mut frames {
		packets.extend(encoder.encode_all(frame).unwrap());
	}
	let finish = encoder.finish(frames.remainder()).unwrap();
	let padding = finish.discard_padding();
	packets.extend(finish.into_packets());
	assert_eq!(packets.len() * 1024 - 1024 - padding, pcm.len() / channels);
	(catalog, packets.into_iter().map(|packet| packet.payload).collect())
}

/// Decode with the first software backend, which is symphonia for mono and stereo: a decoder
/// that shares nothing with the encoder. The encoder's priming is trimmed.
fn decode(catalog: &hang::catalog::AudioConfig, packets: &[Bytes], name: &str) -> Vec<f32> {
	let mut decoder = decode::Decoder::new(catalog, &decode::Config::default()).unwrap();
	assert_eq!(decoder.name(), name);
	let mut pcm: Vec<f32> = packets
		.iter()
		.flat_map(|packet| decoder.decode_all(packet).unwrap())
		.flat_map(|output| output.samples)
		.collect();
	pcm.drain(..1024 * catalog.channel_count as usize);
	pcm
}

/// Signal over error, in decibels.
fn snr(want: &[f32], got: &[f32]) -> f64 {
	assert!(got.len() >= want.len());
	let (signal, noise) = want.iter().zip(got).fold((0.0, 0.0), |(signal, noise), (&want, &got)| {
		let (want, got) = (f64::from(want), f64::from(got));
		(signal + want * want, noise + (want - got) * (want - got))
	});
	10.0 * (signal / noise).log10()
}

/// Energy of `hz` in one channel of interleaved `pcm`.
fn power(pcm: &[f32], channels: usize, channel: usize, hz: f32) -> f32 {
	let (mut re, mut im) = (0.0, 0.0);
	for (n, frame) in pcm.chunks_exact(channels).enumerate() {
		let (sin, cos) = (TAU * hz * n as f32 / RATE as f32).sin_cos();
		re += frame[channel] * cos;
		im += frame[channel] * sin;
	}
	re * re + im * im
}

/// Decaying harmonic notes, a new chord each quarter second, panned across the channels.
fn music(channels: usize, seconds: f32) -> Vec<f32> {
	const NOTES: [f32; 6] = [220.0, 277.18, 329.63, 440.0, 554.37, 659.26];
	let frames = (seconds * RATE as f32) as usize;
	(0..frames)
		.flat_map(|n| {
			let time = n as f32 / RATE as f32;
			let (step, since) = ((time * 4.0) as usize, time % 0.25);
			(0..channels).map(move |channel| {
				(0..3)
					.map(|voice| {
						let hz = NOTES[(step + voice * 2) % NOTES.len()];
						let pan = if (voice + channel) % 2 == 0 { 0.12 } else { 0.05 };
						(1..=8)
							.map(|harmonic| (TAU * hz * harmonic as f32 * time).sin() / harmonic as f32)
							.sum::<f32>() * pan * (-6.0 * since).exp()
					})
					.sum()
			})
		})
		.collect()
}

/// The NASA speech of the decode vectors, at 44.1 kHz.
fn speech() -> Vec<f32> {
	include_bytes!("../../../decode/test_data/aac-speech.f32")
		.as_chunks::<4>()
		.0
		.iter()
		.map(|bytes| f32::from_le_bytes(*bytes))
		.collect()
}

/// Round trips keep the waveform, within the bitrate asked for, as a decoder that shares no code
/// with the encoder hears it. Each floor is a few decibels under what x86-64 Linux measures.
#[test]
fn round_trips_through_an_independent_decoder() {
	let (speech, mono, stereo) = (speech(), music(1, 2.0), music(2, 2.0));
	for (name, pcm, rate, layout, bitrate, floor) in [
		("speech", &speech, 44_100, Layout::Mono, 64_000, 29.0),
		("music", &mono, RATE, Layout::Mono, 64_000, 27.0),
		("music", &stereo, RATE, Layout::Stereo, 64_000, 18.0),
		("music", &stereo, RATE, Layout::Stereo, 96_000, 22.0),
		("music", &stereo, RATE, Layout::Stereo, 128_000, 28.0),
		("music", &stereo, RATE, Layout::Stereo, 192_000, 33.0),
	] {
		let (catalog, packets) = encode(&config(rate, layout, Some(bitrate)), pcm);
		assert_eq!(catalog.bitrate, Some(bitrate));
		let bytes: usize = packets.iter().map(Bytes::len).sum();
		let spent = bytes as f64 * 8.0 * f64::from(rate) / (packets.len() as f64 * 1024.0);
		let snr = snr(pcm, &decode(&catalog, &packets, "symphonia"));
		eprintln!("{name} {layout:?} {bitrate}: {spent:.0} bps, {snr:.1} dB");
		assert!(
			spent <= bitrate as f64,
			"{name} {layout:?} {bitrate}: spent {spent} bps"
		);
		assert!(snr > floor, "{name} {layout:?} {bitrate}: {snr} dB");
	}
}

/// Every layout's channels come back in their own places, each carrying its own tone.
#[test]
fn layouts_keep_their_speakers() {
	for layout in [
		Layout::Mono,
		Layout::Stereo,
		Layout::ThreePointZero,
		Layout::FourPointZero,
		Layout::FivePointZero,
		Layout::FivePointOne,
		Layout::SevenPointOne,
	] {
		let channels = layout.channels() as usize;
		// The LFE codes only the lowest lines, so its tone is the lowest.
		let lfe = matches!(layout, Layout::FivePointOne | Layout::SevenPointOne);
		let hz = |channel: usize| match channel {
			3 if lfe => 80.0,
			channel => 300.0 + 250.0 * channel as f32,
		};
		let pcm: Vec<f32> = (0..RATE as usize / 4)
			.flat_map(|n| (0..channels).map(move |channel| 0.3 * (TAU * hz(channel) * n as f32 / RATE as f32).sin()))
			.collect();
		let (catalog, packets) = encode(&config(RATE, layout, None), &pcm);
		let name = if channels <= 2 { "symphonia" } else { "oxideav-aac" };
		let got = decode(&catalog, &packets, name);
		let decoder = decode::Decoder::new(&catalog, &decode::Config::default()).unwrap();
		assert_eq!(decoder.layout(), layout);
		for channel in 0..channels {
			let own = power(&got, channels, channel, hz(channel));
			for other in (0..channels).filter(|&other| other != channel) {
				let leak = power(&got, channels, channel, hz(other));
				assert!(
					own > 1000.0 * leak,
					"{layout:?}: channel {channel} carries {other}'s tone"
				);
			}
		}
	}
}

/// A flush ends the stream and a reset forgets it, so the next frame codes as the first did.
#[test]
fn restarts_code_like_a_fresh_encoder() {
	let pcm = music(2, 0.25);
	let mut encoder = Encoder::new(&config(RATE, Layout::Stereo, None)).unwrap();
	let pass = |encoder: &mut Encoder| -> Vec<Bytes> {
		pcm.as_chunks::<2048>()
			.0
			.iter()
			.flat_map(|frame| encoder.encode_all(frame).unwrap())
			.map(|packet| packet.payload)
			.collect()
	};
	let fresh = pass(&mut encoder);
	assert_eq!(fresh.len(), pcm.len() / 2048, "one packet per frame, none held");
	assert!(encoder.flush_all().unwrap().is_empty());
	assert_eq!(pass(&mut encoder), fresh);
	encoder.encode(&pcm[..2048]).unwrap();
	encoder.reset();
	assert!(encoder.receive().unwrap().is_none());
	assert_eq!(pass(&mut encoder), fresh);
}

/// A live retune changes what later frames spend, and survives a reset.
#[test]
fn bitrate_changes_live() {
	let pcm = music(2, 0.5);
	let mut encoder = Encoder::new(&config(RATE, Layout::Stereo, Some(192_000))).unwrap();
	let spend = |encoder: &mut Encoder| -> usize {
		pcm.as_chunks::<2048>()
			.0
			.iter()
			.flat_map(|frame| encoder.encode_all(frame).unwrap())
			.map(|packet| packet.payload.len())
			.sum()
	};
	let high = spend(&mut encoder);
	encoder.set_bitrate(moq_net::bandwidth::Rate::from_bps(64_000)).unwrap();
	assert_eq!(encoder.bitrate().as_bps(), 64_000);
	assert!(spend(&mut encoder) * 2 < high);
	encoder.reset();
	assert!(spend(&mut encoder) * 2 < high);

	// Past what a decoder must buffer, the encoder runs at, and reports, the most it may spend.
	encoder
		.set_bitrate(moq_net::bandwidth::Rate::from_bps(10_000_000))
		.unwrap();
	assert_eq!(encoder.bitrate().as_bps(), 576_000);
	assert!(encoder.set_bitrate(moq_net::bandwidth::Rate::from_bps(0)).is_err());
	assert_eq!(encoder.bitrate().as_bps(), 576_000);
}

/// Signals at the edges of the format encode, and anything but a number is refused.
#[test]
fn survives_extreme_input() {
	let mut state = 0x9e37_79b9_u32;
	let mut noise = || {
		state ^= state << 13;
		state ^= state >> 17;
		state ^= state << 5;
		state as f32 / u32::MAX as f32 * 2.0 - 1.0
	};
	let noise: Vec<f32> = (0..2048 * 4).map(|_| noise()).collect();
	let square: Vec<f32> = (0..2048 * 4)
		.map(|n| if n / 74 % 2 == 0 { 1.0 } else { -1.0 })
		.collect();
	let mut impulse = vec![0.0; 2048 * 4];
	impulse[3000] = 1.0;
	for bitrate in [8_000, 128_000, 576_000] {
		for (name, pcm) in [
			("noise", &noise),
			("square", &square),
			("impulse", &impulse),
			("silence", &vec![0.0; 2048 * 4]),
			("loud", &noise.iter().map(|sample| sample * 4.0).collect()),
		] {
			let (catalog, packets) = encode(&config(RATE, Layout::Stereo, Some(bitrate)), pcm);
			let largest = packets.iter().map(Bytes::len).max().unwrap();
			assert!(largest <= 2 * 768, "{name} {bitrate}: {largest}-byte packet");
			assert!(
				decode(&catalog, &packets, "symphonia")
					.iter()
					.all(|sample| sample.is_finite())
			);
		}
	}

	let mut encoder = Encoder::new(&config(RATE, Layout::Stereo, None)).unwrap();
	for bad in [f32::NAN, f32::INFINITY, 1e30] {
		let bad: Vec<f32> = noise[..2048].iter().map(|sample| sample * bad).collect();
		assert!(encoder.encode(&bad).is_err());
		assert!(encoder.receive().unwrap().is_none());
		assert_eq!(encoder.encode_all(&noise[..2048]).unwrap().len(), 1);
	}
}

/// The standard rates open; others have no scalefactor bands and are refused with a reason.
#[test]
fn takes_the_standard_rates() {
	for rate in [
		8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000, 88_200, 96_000,
	] {
		let mut encoder = Encoder::new(&config(rate, Layout::Mono, None)).unwrap_or_else(|err| panic!("{rate}: {err}"));
		assert_eq!(encoder.encode_all(&[0.1; 1024]).unwrap().len(), 1, "{rate}");
	}
	let err = Encoder::new(&config(50_000, Layout::Mono, None)).err().unwrap();
	assert!(err.to_string().contains("50000 Hz"), "{err}");
}
