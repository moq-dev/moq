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
	rms: power(26),
	peak: power(23),
};
const OPUS_SURROUND: Errors = Errors {
	rms: power(13),
	peak: power(8),
};
/// Media Foundation's AAC-LC parts from FFmpeg and symphonia, which agree with each
/// other, by up to 1% of full scale around transients.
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

/// The backends that decode plain AAC-LC mono or stereo.
const LC: &[(&str, Expect)] = &[
	("symphonia", Expect::Matches(SYMPHONIA)),
	("mediafoundation", Expect::Matches(MEDIA_FOUNDATION_LC)),
];
/// HE-AAC signaled in its config, which only Media Foundation decodes.
const HE: &[(&str, Expect)] = &[("mediafoundation", Expect::Matches(MEDIA_FOUNDATION_HE))];
/// HE-AAC signaled only in band.
const HE_IN_BAND: &[(&str, Expect)] = &[
	("symphonia", Expect::Core),
	("mediafoundation", Expect::Matches(MEDIA_FOUNDATION_HE)),
];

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

/// Every candidate this host compiles in that advertises `codec`.
fn candidates(codec: &hang::catalog::AudioCodec) -> impl Iterator<Item = &'static Candidate> {
	SOFTWARE
		.iter()
		.chain(PLATFORM)
		.filter(move |candidate| (candidate.supports)(codec))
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

/// Independent references pin frequency, level, speaker order, packet history, and pre-skip.
#[tokio::test(start_paused = true)]
async fn every_backend_matches_independent_reference() {
	for vector in VECTORS {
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

		for candidate in candidates(&config.codec) {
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
			let errors = match expect {
				Expect::Matches(errors) => errors,
				Expect::Core => {
					assert_eq!(
						decoder.sample_rate(),
						vector.rate / 2,
						"{} {}",
						vector.name,
						candidate.name
					);
					continue;
				}
			};
			assert_eq!(decoder.sample_rate(), vector.rate, "{} {}", vector.name, candidate.name);
			assert_eq!(
				decoder.layout().channels(),
				vector.channels,
				"{} {}",
				vector.name,
				candidate.name
			);
			let delay = decoder.delay() * vector.channels as usize;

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

			let pcm: Vec<f32> = outputs.into_iter().flat_map(|output| output.samples).collect();
			compare(vector, candidate.name, errors, &pcm[delay..]);
		}
	}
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
		let Some(expect) = PLATFORM
			.iter()
			.chain(SOFTWARE)
			.filter(|candidate| (candidate.supports)(&config.codec))
			.find_map(|candidate| vector.expect(candidate.name))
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
