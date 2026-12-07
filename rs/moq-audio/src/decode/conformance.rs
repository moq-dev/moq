//! Committed CMAF and MPEG-TS inputs decoded independently by FFmpeg's native AAC and Opus decoders.
//!
//! `test_data/README.md` records generation, reference alignment, and measured tolerances.
//! This lives under `backend` so every compiled candidate joins without exporting a test API.

use std::time::Duration;

use super::{Backend, Candidate, PLATFORM, SOFTWARE};
use crate::{Error, decode};

#[derive(Clone, Copy, Debug)]
struct Errors {
	rms: f64,
	peak: f64,
}

const fn power(bits: u32) -> f64 {
	1.0 / (1u64 << bits) as f64
}

// Each bound is the next binary power above the largest measured reference
// difference, including the consumer's preroll-trimmed result. See test_data/README.md.
const SYMPHONIA: Errors = Errors {
	rms: power(24),
	peak: power(20),
};
const OPUS: Errors = Errors {
	rms: power(25),
	peak: power(23),
};
const OPUS_SURROUND: Errors = Errors {
	rms: power(13),
	peak: power(8),
};
/// Media Foundation's AAC-LC parts from FFmpeg and symphonia, which agree with each
/// other, by up to 1% of full scale around transients (measured on mono and stereo
/// before those moved to symphonia alone).
const MEDIA_FOUNDATION_LC: Errors = Errors {
	rms: power(9),
	peak: power(6),
};
const MEDIA_FOUNDATION_HE: Errors = Errors {
	rms: power(18),
	peak: power(14),
};

/// How a backend handles a vector.
#[derive(Clone, Copy, Debug)]
enum Expect {
	/// Decodes it to within these bounds of the reference.
	Matches(Errors),
	/// Opens it and decodes only the AAC-LC core at half the rate: in-band SBR
	/// looks like plain LC to a config.
	Core,
}

/// Plain AAC-LC mono or stereo, which Media Foundation leaves to symphonia.
const LC: &[(&str, Expect)] = &[("symphonia", Expect::Matches(SYMPHONIA))];
/// HE-AAC signaled in its config, which only Media Foundation decodes.
const HE: &[(&str, Expect)] = &[("mediafoundation", Expect::Matches(MEDIA_FOUNDATION_HE))];
/// HE-AAC signaled only in band: its config looks like stereo AAC-LC, so symphonia
/// takes it on every platform and plays the core.
const HE_IN_BAND: &[(&str, Expect)] = &[("symphonia", Expect::Core)];

#[derive(Clone, Copy)]
enum Container {
	Cmaf(&'static [u8]),
	Ts(&'static [u8]),
}

struct Vector {
	name: &'static str,
	container: Container,
	reference: &'static [u8],
	rate: u32,
	channels: u32,
	/// Each backend that decodes this vector, and how close it must come. Every
	/// other compiled candidate for the codec must refuse it.
	backends: &'static [(&'static str, Expect)],
	/// A catalog description in place of the container's, signaling the same
	/// stream another way.
	description: Option<&'static [u8]>,
}

const VECTORS: &[Vector] = &[
	Vector {
		name: "aac-speech",
		container: Container::Cmaf(include_bytes!("test_data/aac-speech.mp4")),
		reference: include_bytes!("test_data/aac-speech.f32"),
		rate: 44_100,
		channels: 1,
		backends: LC,
		description: None,
	},
	Vector {
		name: "aac-44100-stereo",
		container: Container::Cmaf(include_bytes!("test_data/aac-44100-stereo.mp4")),
		reference: include_bytes!("test_data/aac-44100-stereo.f32"),
		rate: 44_100,
		channels: 2,
		backends: LC,
		description: None,
	},
	Vector {
		name: "aac-48000-stereo",
		container: Container::Cmaf(include_bytes!("test_data/aac-48000-stereo.mp4")),
		reference: include_bytes!("test_data/aac-48000-stereo.f32"),
		rate: 48_000,
		channels: 2,
		backends: LC,
		description: None,
	},
	Vector {
		name: "aac-surround",
		container: Container::Cmaf(include_bytes!("test_data/aac-surround.mp4")),
		reference: include_bytes!("test_data/aac-surround.f32"),
		rate: 48_000,
		channels: 6,
		backends: &[("mediafoundation", Expect::Matches(MEDIA_FOUNDATION_LC))],
		description: None,
	},
	// SBR signaled explicitly up front.
	Vector {
		name: "aac-he-v1",
		container: Container::Cmaf(include_bytes!("test_data/aac-he-v1.mp4")),
		reference: include_bytes!("test_data/aac-he-v1.f32"),
		rate: 48_000,
		channels: 2,
		backends: HE,
		description: None,
	},
	// The same packets with SBR signaled backward-compatibly, after the LC core.
	Vector {
		name: "aac-he-v1-compatible",
		container: Container::Cmaf(include_bytes!("test_data/aac-he-v1.mp4")),
		reference: include_bytes!("test_data/aac-he-v1.f32"),
		rate: 48_000,
		channels: 2,
		backends: HE,
		description: Some(&[0x13, 0x10, 0x56, 0xE5, 0x98]),
	},
	// SBR only in band, under ADTS headers that declare the LC core.
	Vector {
		name: "aac-he-v1-adts",
		container: Container::Ts(include_bytes!("test_data/aac-he-v1.ts")),
		reference: include_bytes!("test_data/aac-he-v1.f32"),
		rate: 48_000,
		channels: 2,
		backends: HE_IN_BAND,
		description: None,
	},
	Vector {
		name: "aac-he-v2",
		container: Container::Cmaf(include_bytes!("test_data/aac-he-v2.mp4")),
		reference: include_bytes!("test_data/aac-he-v2.f32"),
		rate: 48_000,
		channels: 2,
		backends: HE,
		description: None,
	},
	// The same packets with SBR and PS signaled backward-compatibly, after the mono LC core.
	Vector {
		name: "aac-he-v2-compatible",
		container: Container::Cmaf(include_bytes!("test_data/aac-he-v2.mp4")),
		reference: include_bytes!("test_data/aac-he-v2.f32"),
		rate: 48_000,
		channels: 2,
		backends: HE,
		description: Some(&[0x13, 0x08, 0x56, 0xE5, 0x9D, 0x48, 0x80]),
	},
	Vector {
		name: "aac-he-v2-adts",
		container: Container::Ts(include_bytes!("test_data/aac-he-v2.ts")),
		reference: include_bytes!("test_data/aac-he-v2.f32"),
		rate: 48_000,
		channels: 2,
		backends: HE_IN_BAND,
		description: None,
	},
	Vector {
		name: "opus-speech",
		container: Container::Cmaf(include_bytes!("test_data/opus-speech.mp4")),
		reference: include_bytes!("test_data/opus-speech.f32"),
		rate: 48_000,
		channels: 1,
		backends: &[("libopus", Expect::Matches(OPUS))],
		description: None,
	},
	Vector {
		name: "opus-surround",
		container: Container::Ts(include_bytes!("test_data/opus-surround.ts")),
		reference: include_bytes!("test_data/opus-surround.f32"),
		rate: 48_000,
		channels: 6,
		backends: &[("libopus", Expect::Matches(OPUS_SURROUND))],
		description: None,
	},
];

impl Vector {
	/// How `backend` handles this vector, or `None` when it must refuse it.
	fn expect(&self, backend: &str) -> Option<Expect> {
		self.backends
			.iter()
			.find(|(name, _)| *name == backend)
			.map(|(_, expect)| *expect)
	}
}

/// Every candidate this host compiles in that advertises `config`.
fn candidates(config: &hang::catalog::AudioConfig) -> impl Iterator<Item = &'static Candidate> {
	SOFTWARE
		.iter()
		.chain(PLATFORM)
		.filter(move |candidate| (candidate.supports)(config))
}

fn samples(bytes: &[u8]) -> Vec<f32> {
	let (words, tail) = bytes.as_chunks::<4>();
	assert!(tail.is_empty());
	words.iter().map(|word| f32::from_le_bytes(*word)).collect()
}

fn compare(vector: &Vector, name: &str, errors: Errors, got: &[f32]) {
	let reference = samples(vector.reference);
	assert_eq!(got.len(), reference.len(), "{} {name}: sample count", vector.name);
	let mut square = 0.0f64;
	let mut peak = 0.0f64;
	let mut signal = 0.0f64;
	for (&got, &want) in got.iter().zip(&reference) {
		assert!(got.is_finite(), "{} {name}: nonfinite sample", vector.name);
		let error = (got as f64 - want as f64).abs();
		square += error * error;
		peak = peak.max(error);
		signal += (want as f64).powi(2);
	}
	let rms = (square / got.len() as f64).sqrt();
	assert!(
		rms <= errors.rms,
		"{} {name}: RMS error {rms} exceeds {}",
		vector.name,
		errors.rms
	);
	assert!(
		peak <= errors.peak,
		"{} {name}: peak error {peak} exceeds {}",
		vector.name,
		errors.peak
	);
	eprintln!(
		"{} {name}: frames={} error_rms={} error_peak={} reference_rms={}",
		vector.name,
		got.len() / vector.channels as usize,
		rms,
		peak,
		(signal / got.len() as f64).sqrt()
	);
}

fn import(
	vector: &Vector,
) -> (
	Box<dyn std::any::Any>,
	moq_net::broadcast::Consumer,
	String,
	hang::catalog::AudioConfig,
) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	// The importer owns the finished tracks until both consumers have read them.
	let source: Box<dyn std::any::Any> = match vector.container {
		Container::Ts(bytes) => {
			let mut importer = moq_mux::container::ts::Import::new(broadcast, catalog.reserve());
			importer.decode(bytes).unwrap();
			Box::new(importer.finish().unwrap())
		}
		Container::Cmaf(bytes) => {
			let mut importer = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
			importer.decode(bytes).unwrap();
			Box::new(importer.finish().unwrap())
		}
	};
	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.audio.renditions.iter().next().expect("fixture audio");
	let mut config = config.clone();
	if let Some(description) = vector.description {
		config.description = Some(bytes::Bytes::from_static(description));
	}
	(source, consumer, name.clone(), config)
}

/// A vector's catalog rendition and every packet of its track, in order.
async fn packets(vector: &Vector) -> (hang::catalog::AudioConfig, Vec<bytes::Bytes>) {
	let (_source, broadcast, name, config) = import(vector);
	let track = broadcast.track(&name).unwrap();
	let track = track
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: Some(Duration::from_secs(1)),
					max: Some(Duration::from_secs(1)),
				},
			)]),
		)
		.await
		.unwrap();
	let wire = moq_mux::catalog::hang::Wire::try_from(&config).unwrap();
	let mut encoded = moq_mux::container::Consumer::new(track, wire);
	let mut packets = Vec::new();
	while let Some(read) = encoded.read().await.unwrap() {
		match read {
			moq_mux::container::Read::Frame { frame, .. } => packets.push(frame.payload),
			moq_mux::container::Read::End { .. } => {}
			other => panic!("fixture has only frames and ends: {other:?}"),
		}
	}
	(config, packets)
}

/// Independent references pin frequency, level, speaker order, packet history, and pre-skip.
#[tokio::test(start_paused = true)]
async fn every_backend_matches_independent_reference() {
	for vector in VECTORS {
		let (config, packets) = packets(vector).await;

		for (name, _) in vector.backends {
			let compiled = SOFTWARE
				.iter()
				.chain(PLATFORM)
				.find(|candidate| candidate.name == *name);
			assert!(
				compiled.is_none_or(|candidate| (candidate.supports)(&config)),
				"{} {name}: decodes the vector but does not advertise it",
				vector.name
			);
		}
		for candidate in candidates(&config) {
			let Some(expect) = vector.expect(candidate.name) else {
				let refused = (candidate.open)(&config).err();
				assert!(
					matches!(refused, Some(Error::Unsupported(_))),
					"{} {}: expected a refusal, got {refused:?}",
					vector.name,
					candidate.name
				);
				continue;
			};
			let mut decoder: Box<dyn Backend> = (candidate.open)(&config).unwrap();
			let (rate, channels) = match expect {
				Expect::Matches(_) => (vector.rate, vector.channels),
				// The core's rate and the channels its config declares.
				Expect::Core => (vector.rate / 2, config.channel_count),
			};
			assert_eq!(decoder.sample_rate(), rate, "{} {}", vector.name, candidate.name);
			assert_eq!(
				decoder.layout().channels(),
				channels,
				"{} {}",
				vector.name,
				candidate.name
			);
			let delay = decoder.delay() * channels as usize;

			// One output per packet, in order, though a pipelining codec readies one
			// only after later packets or the flush.
			let mut outputs = Vec::new();
			for packet in &packets {
				decoder.decode(packet).unwrap();
				outputs.extend(std::iter::from_fn(|| decoder.receive().unwrap()));
			}
			decoder.flush().unwrap();
			outputs.extend(std::iter::from_fn(|| decoder.receive().unwrap()));
			assert_eq!(
				outputs.len(),
				packets.len(),
				"{} {}: one output per packet",
				vector.name,
				candidate.name
			);

			let errors = match expect {
				Expect::Matches(errors) => errors,
				// No reference at the core rate, but every packet decodes to one AAC frame.
				Expect::Core => {
					assert!(
						outputs
							.iter()
							.all(|output| output.samples.len() == 1024 * channels as usize),
						"{} {}: one AAC-LC frame per packet",
						vector.name,
						candidate.name
					);
					continue;
				}
			};
			let pcm: Vec<f32> = outputs.into_iter().flat_map(|output| output.samples).collect();
			compare(vector, candidate.name, errors, &pcm[delay..]);
		}
	}
}

/// Media Foundation readies a stream's first packet only once the next packet or
/// a flush arrives. Every packet still comes out as one output, in order; a reset
/// drops what it holds.
#[cfg(target_os = "windows")]
#[tokio::test(start_paused = true)]
async fn mediafoundation_holds_the_first_packet() {
	let vector = VECTORS.iter().find(|vector| vector.name == "aac-he-v1").unwrap();
	let (config, packets) = packets(vector).await;
	let packets = &packets[..3];
	let mut decoder = decode::Decoder::new(&config, &decode::Config::default()).unwrap();
	assert_eq!(decoder.name(), "mediafoundation");
	assert_eq!(
		(decoder.sample_rate(), decoder.layout()),
		(vector.rate, crate::Layout::Stereo)
	);

	assert!(decoder.decode_all(&packets[0]).unwrap().is_empty());
	decoder.reset().unwrap();
	assert!(decoder.flush_all().unwrap().is_empty());

	let mut outputs = Vec::new();
	for packet in packets {
		outputs.extend(decoder.decode_all(packet).unwrap());
	}
	outputs.extend(decoder.flush_all().unwrap());
	assert_eq!(outputs.len(), packets.len());

	// New input after the flush.
	let mut outputs = decoder.decode_all(&packets[0]).unwrap();
	outputs.extend(decoder.flush_all().unwrap());
	assert_eq!(outputs.len(), 1);
}

/// The consumer stamps decoded samples, including codec delay and every CMAF sample boundary.
#[tokio::test(start_paused = true)]
async fn consumer_preserves_reference_samples_and_timeline() {
	for vector in VECTORS {
		let (_source, broadcast, name, config) = import(vector);
		let options = decode::Options {
			delay: decode::Delay {
				max: Some(Duration::from_secs(1)),
				..Default::default()
			},
			..Default::default()
		};
		// Auto takes the first candidate, platform before software, that opens the track.
		let Some((backend, expect)) = PLATFORM
			.iter()
			.chain(SOFTWARE)
			.filter(|candidate| (candidate.supports)(&config))
			.find_map(|candidate| Some((candidate.name, vector.expect(candidate.name)?)))
		else {
			let refused = decode::Consumer::new(&broadcast, &config, name, options).await.err();
			assert!(
				matches!(refused, Some(Error::UnsupportedConfig(_))),
				"{}: expected a refusal, got {:?}",
				vector.name,
				refused.map(|err| err.to_string())
			);
			continue;
		};

		let Expect::Matches(errors) = expect else {
			continue;
		};
		let mut decoder = decode::Consumer::new(&broadcast, &config, name, options).await.unwrap();
		assert_eq!(decoder.name(), backend, "{}", vector.name);
		let mut pcm = Vec::new();
		let mut first = None;
		while let Some(read) = decoder.read().await.unwrap() {
			assert!(
				!matches!(read, decode::Read::Gap { .. }),
				"{}: unexpected gap",
				vector.name
			);
			if let decode::Read::Frame(frame) = read {
				let start = *first.get_or_insert(frame.timestamp);
				let elapsed = Duration::from_secs_f64(pcm.len() as f64 / vector.channels as f64 / vector.rate as f64);
				let actual = Duration::try_from(frame.timestamp)
					.unwrap()
					.checked_sub(Duration::try_from(start).unwrap())
					.expect("monotonic PCM");
				assert!(
					actual.abs_diff(elapsed) <= Duration::from_micros(1),
					"{}: {:?} versus {:?}",
					vector.name,
					actual,
					elapsed
				);
				pcm.extend(samples(&frame.data));
			}
		}
		// Decoded from the track's first packet, so no warmup is trimmed.
		let name = format!("consumer ({})", decoder.name());
		compare(vector, &name, errors, &pcm);
	}
}
