//! Committed CMAF and MPEG-TS inputs decoded independently by FFmpeg's native decoders.
//!
//! `test_data/README.md` records generation, reference alignment, and measured tolerances.
//! This lives under `backend` so every compiled candidate joins without exporting a test API.

use std::time::Duration;

use super::{Backend, Candidate, PLATFORM, SOFTWARE};
use crate::{Error, decode};

#[derive(Clone, Copy)]
struct Errors {
	rms: f64,
	peak: f64,
}

/// How one backend's output relates to a vector's reference.
#[derive(Clone, Copy)]
struct Bound {
	errors: Errors,
	/// Frames this backend's output trails the reference by.
	lag: usize,
	/// Frames this backend returns past the reference's end: decoder latency it flushes,
	/// which FFmpeg never does.
	tail: usize,
	/// Leading frames of silence this backend pads where FFmpeg emits decoder warmup.
	silence: usize,
}

impl Bound {
	/// Sample-aligned with the reference from the first frame to the last.
	const fn exact(errors: Errors) -> Self {
		Self {
			errors,
			lag: 0,
			tail: 0,
			silence: 0,
		}
	}

	/// Pads `silence` frames, trails the reference by `lag` frames, and returns `tail`
	/// frames past its end.
	const fn shifted(errors: Errors, silence: usize, lag: usize, tail: usize) -> Self {
		Self {
			errors,
			lag,
			tail,
			silence,
		}
	}
}

// Each bound is the next binary power above the largest measured reference
// difference for its backend, including the consumer's preroll-trimmed result.
// See test_data/README.md.
const AAC: Errors = Errors {
	rms: 1.0 / (1u64 << 24) as f64,
	peak: 1.0 / (1u64 << 20) as f64,
};
const OPUS: Errors = Errors {
	rms: 1.0 / (1u64 << 25) as f64,
	peak: 1.0 / (1u64 << 23) as f64,
};
const SURROUND: Errors = Errors {
	rms: 1.0 / (1u64 << 13) as f64,
	peak: 1.0 / (1u64 << 8) as f64,
};

// AudioToolbox is an independent AAC-LC implementation, so it differs from FFmpeg's by
// more than symphonia's port does, though still about 40 dB below the signal. Its
// HE-AAC, Dolby, and MP3 decoders agree with FFmpeg's far more closely, and FLAC is
// lossless, so it must agree exactly. Measured on macOS 26 (Apple silicon).
const AUDIOTOOLBOX_AAC: Errors = Errors {
	rms: 1.0 / (1u64 << 9) as f64,
	peak: 1.0 / (1u64 << 6) as f64,
};
const AUDIOTOOLBOX_HE: Errors = Errors {
	rms: 1.0 / (1u64 << 22) as f64,
	peak: 1.0 / (1u64 << 18) as f64,
};
const AUDIOTOOLBOX_DOLBY: Errors = Errors {
	rms: 1.0 / (1u64 << 13) as f64,
	peak: 1.0 / (1u64 << 10) as f64,
};
const AUDIOTOOLBOX_MP3: Errors = Errors {
	rms: 1.0 / (1u64 << 16) as f64,
	peak: 1.0 / (1u64 << 15) as f64,
};
const AUDIOTOOLBOX_FLAC: Errors = Errors { rms: 0.0, peak: 0.0 };

const SYMPHONIA: &str = super::symphonia::NAME;
const LIBOPUS: &str = super::libopus::NAME;
const AUDIOTOOLBOX: &str = "audiotoolbox";

#[derive(Clone, Copy)]
enum Container {
	Cmaf(&'static [u8]),
	Ts(&'static [u8]),
	Flv(&'static [u8]),
}

struct Vector {
	name: &'static str,
	container: Container,
	reference: &'static [u8],
	rate: u32,
	channels: u32,
	/// Each backend that must decode this vector, and its bound. Any other compiled
	/// backend that advertises the codec must refuse the vector instead.
	bounds: &'static [(&'static str, Bound)],
}

const VECTORS: &[Vector] = &[
	Vector {
		name: "aac-speech",
		container: Container::Cmaf(include_bytes!("test_data/aac-speech.mp4")),
		reference: include_bytes!("test_data/aac-speech.f32"),
		rate: 44_100,
		channels: 1,
		bounds: &[
			(SYMPHONIA, Bound::exact(AAC)),
			(AUDIOTOOLBOX, Bound::exact(AUDIOTOOLBOX_AAC)),
		],
	},
	Vector {
		name: "aac-44100-stereo",
		container: Container::Cmaf(include_bytes!("test_data/aac-44100-stereo.mp4")),
		reference: include_bytes!("test_data/aac-44100-stereo.f32"),
		rate: 44_100,
		channels: 2,
		bounds: &[
			(SYMPHONIA, Bound::exact(AAC)),
			(AUDIOTOOLBOX, Bound::exact(AUDIOTOOLBOX_AAC)),
		],
	},
	Vector {
		name: "aac-48000-stereo",
		container: Container::Cmaf(include_bytes!("test_data/aac-48000-stereo.mp4")),
		reference: include_bytes!("test_data/aac-48000-stereo.f32"),
		rate: 48_000,
		channels: 2,
		bounds: &[
			(SYMPHONIA, Bound::exact(AAC)),
			(AUDIOTOOLBOX, Bound::exact(AUDIOTOOLBOX_AAC)),
		],
	},
	Vector {
		name: "opus-speech",
		container: Container::Cmaf(include_bytes!("test_data/opus-speech.mp4")),
		reference: include_bytes!("test_data/opus-speech.f32"),
		rate: 48_000,
		channels: 1,
		bounds: &[(LIBOPUS, Bound::exact(OPUS))],
	},
	Vector {
		name: "opus-surround",
		container: Container::Ts(include_bytes!("test_data/opus-surround.ts")),
		reference: include_bytes!("test_data/opus-surround.f32"),
		rate: 48_000,
		channels: 6,
		bounds: &[(LIBOPUS, Bound::exact(SURROUND))],
	},
	Vector {
		name: "aac-he",
		container: Container::Cmaf(include_bytes!("test_data/aac-he.mp4")),
		reference: include_bytes!("test_data/aac-he.f32"),
		rate: 48_000,
		channels: 2,
		bounds: &[(AUDIOTOOLBOX, Bound::shifted(AUDIOTOOLBOX_HE, 962, 0, 962))],
	},
	Vector {
		name: "aac-hev2",
		container: Container::Cmaf(include_bytes!("test_data/aac-hev2.mp4")),
		reference: include_bytes!("test_data/aac-hev2.f32"),
		rate: 48_000,
		channels: 2,
		bounds: &[(AUDIOTOOLBOX, Bound::shifted(AUDIOTOOLBOX_HE, 962, 0, 962))],
	},
	Vector {
		name: "aac-surround",
		container: Container::Cmaf(include_bytes!("test_data/aac-surround.mp4")),
		reference: include_bytes!("test_data/aac-surround.f32"),
		rate: 48_000,
		channels: 6,
		bounds: &[(AUDIOTOOLBOX, Bound::exact(AUDIOTOOLBOX_AAC))],
	},
	Vector {
		name: "ac3-surround",
		container: Container::Ts(include_bytes!("test_data/ac3-surround.ts")),
		reference: include_bytes!("test_data/ac3-surround.f32"),
		rate: 48_000,
		channels: 6,
		bounds: &[(AUDIOTOOLBOX, Bound::shifted(AUDIOTOOLBOX_DOLBY, 288, 32, 0))],
	},
	Vector {
		name: "eac3-surround",
		container: Container::Ts(include_bytes!("test_data/eac3-surround.ts")),
		reference: include_bytes!("test_data/eac3-surround.f32"),
		rate: 48_000,
		channels: 6,
		bounds: &[(AUDIOTOOLBOX, Bound::shifted(AUDIOTOOLBOX_DOLBY, 288, 32, 0))],
	},
	Vector {
		name: "mp3-stereo",
		container: Container::Flv(include_bytes!("test_data/mp3-stereo.flv")),
		reference: include_bytes!("test_data/mp3-stereo.f32"),
		rate: 44_100,
		channels: 2,
		bounds: &[(AUDIOTOOLBOX, Bound::shifted(AUDIOTOOLBOX_MP3, 529, 0, 529))],
	},
	Vector {
		name: "flac-stereo",
		container: Container::Cmaf(include_bytes!("test_data/flac-stereo.mp4")),
		reference: include_bytes!("test_data/flac-stereo.f32"),
		rate: 48_000,
		channels: 2,
		bounds: &[(AUDIOTOOLBOX, Bound::exact(AUDIOTOOLBOX_FLAC))],
	},
];

impl Container {
	/// How finely the container stamps packets: FLV counts whole milliseconds.
	fn resolution(self) -> Duration {
		match self {
			Self::Cmaf(_) | Self::Ts(_) => Duration::from_micros(1),
			Self::Flv(_) => Duration::from_millis(1),
		}
	}
}

/// Every compiled backend, software first.
fn compiled() -> impl Iterator<Item = &'static Candidate> {
	SOFTWARE.iter().chain(PLATFORM)
}

impl Vector {
	/// The bound for backend `name`, which must have one.
	fn bound(&self, name: &str) -> Bound {
		match self.bounds.iter().find(|(bounded, _)| *bounded == name) {
			Some((_, bound)) => *bound,
			None => panic!("{}: {name} decoded a vector with no measured bound", self.name),
		}
	}

	/// How many compiled backends must decode this vector.
	fn decoders(&self) -> usize {
		compiled()
			.filter(|candidate| self.bounds.iter().any(|(name, _)| *name == candidate.name))
			.count()
	}
}

fn samples(bytes: &[u8]) -> Vec<f32> {
	let (words, tail) = bytes.as_chunks::<4>();
	assert!(tail.is_empty());
	words.iter().map(|word| f32::from_le_bytes(*word)).collect()
}

fn compare(vector: &Vector, name: &str, bound: Bound, got: &[f32]) {
	let channels = vector.channels as usize;
	let reference = samples(vector.reference);
	let expected = reference.len() + bound.tail * channels;
	assert_eq!(got.len(), expected, "{} {name}: sample count", vector.name);
	let (silence, got) = got.split_at(bound.silence * channels);
	assert!(
		silence.iter().all(|&sample| sample == 0.0),
		"{} {name}: padded warmup is not silent",
		vector.name
	);
	// Compare where both hold decoded frames: past the reference's end lies only what this
	// backend flushed and FFmpeg dropped.
	let reference = &reference[(bound.silence - bound.lag) * channels..];
	let reference = &reference[..got.len().min(reference.len())];
	let got = &got[..reference.len()];
	let errors = bound.errors;
	let mut square = 0.0f64;
	let mut peak = 0.0f64;
	let mut signal = 0.0f64;
	for (&got, &want) in got.iter().zip(reference) {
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
		(square / got.len() as f64).sqrt(),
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
		Container::Flv(bytes) => {
			let mut importer = moq_mux::container::flv::Import::new(broadcast, catalog.reserve());
			importer.decode(bytes).unwrap();
			Box::new(importer.finish().unwrap())
		}
	};
	let snapshot = catalog.snapshot();
	let (name, config) = snapshot.audio.renditions.iter().next().expect("fixture audio");
	(source, consumer, name.clone(), config.clone())
}

/// Every encoded packet of a fixture's track.
async fn packets(
	broadcast: &moq_net::broadcast::Consumer,
	name: &str,
	config: &hang::catalog::AudioConfig,
) -> Vec<bytes::Bytes> {
	let track = broadcast.track(name).unwrap();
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
	let wire = moq_mux::catalog::hang::Wire::try_from(config).unwrap();
	let mut encoded = moq_mux::container::Consumer::new(track, wire);
	let mut packets = Vec::new();
	while let Some(read) = encoded.read().await.unwrap() {
		match read {
			moq_mux::container::Read::Frame { frame, .. } => packets.push(frame.payload),
			moq_mux::container::Read::End { .. } => {}
			other => panic!("fixture has only frames and ends: {other:?}"),
		}
	}
	packets
}

/// Each packet readies one output of the same length after a flush or a reset as from a
/// fresh decoder, so a backend that restarts its codec, as AudioToolbox does on either,
/// pads its warmup again rather than shifting the timeline.
#[tokio::test(start_paused = true)]
async fn restarts_ready_the_same_outputs() {
	for vector in VECTORS {
		let (_source, broadcast, name, config) = import(vector);
		let packets = packets(&broadcast, &name, &config).await;
		for candidate in compiled().filter(|candidate| vector.bounds.iter().any(|(name, _)| *name == candidate.name)) {
			let mut decoder = (candidate.open)(&config).unwrap();
			let pass = |decoder: &mut Box<dyn Backend>| -> Vec<usize> {
				packets
					.iter()
					.map(|packet| {
						decoder.decode(packet).unwrap();
						let output = decoder.receive().unwrap().expect("one output per packet");
						assert!(decoder.receive().unwrap().is_none(), "one output per packet");
						output.samples.len()
					})
					.collect()
			};
			let fresh = pass(&mut decoder);
			decoder.flush().unwrap();
			while decoder.receive().unwrap().is_some() {}
			assert_eq!(
				pass(&mut decoder),
				fresh,
				"{} {}: after flush",
				vector.name,
				candidate.name
			);
			decoder.reset().unwrap();
			assert_eq!(
				pass(&mut decoder),
				fresh,
				"{} {}: after reset",
				vector.name,
				candidate.name
			);
		}
	}
}

/// A reduced-block E-AC-3 packet is refused alone: the decoder takes the next packet as if
/// it never came, so `moq play` and OBS drop one packet instead of ending playback.
#[tokio::test(start_paused = true)]
async fn reduced_block_eac3_is_a_packet_error() {
	let vector = VECTORS.iter().find(|vector| vector.name == "eac3-surround").unwrap();
	let (_source, broadcast, name, config) = import(vector);
	let packets = packets(&broadcast, &name, &config).await;
	// numblkscod 0 (one block) in byte 4 of the first syncframe, which has bsid 16.
	let mut reduced = packets[0].to_vec();
	assert_eq!(reduced[5] >> 3, 16, "the fixture starts with an E-AC-3 syncframe");
	reduced[4] &= !0b0011_0000;
	for candidate in compiled().filter(|candidate| vector.bounds.iter().any(|(name, _)| *name == candidate.name)) {
		let mut decoder = (candidate.open)(&config).unwrap();
		assert!(
			matches!(decoder.decode(&reduced), Err(Error::Decode(_))),
			"{}",
			candidate.name
		);
		assert!(decoder.receive().unwrap().is_none(), "{}", candidate.name);
		decoder.decode(&packets[0]).unwrap();
		assert!(decoder.receive().unwrap().is_some(), "{}", candidate.name);
	}
}

/// Independent references pin frequency, level, speaker order, packet history, and pre-skip.
#[tokio::test(start_paused = true)]
async fn every_backend_matches_independent_reference() {
	for vector in VECTORS {
		let (_source, broadcast, name, config) = import(vector);
		let packets = packets(&broadcast, &name, &config).await;
		let mut tested = 0;
		for candidate in compiled() {
			if !(candidate.supports)(&config.codec) {
				continue;
			}
			let opened = (candidate.open)(&config);
			if !vector.bounds.iter().any(|(name, _)| *name == candidate.name) {
				// Decoding it unchecked would hide a wrong decode, such as HE-AAC played as its core.
				assert!(
					matches!(opened, Err(Error::Unsupported(_))),
					"{}: {} must refuse a vector it has no bound for",
					vector.name,
					candidate.name
				);
				continue;
			}
			let mut decoder: Box<dyn Backend> = opened.unwrap();
			assert_eq!(decoder.sample_rate(), vector.rate, "{} {}", vector.name, candidate.name);
			assert_eq!(
				decoder.layout().channels(),
				vector.channels,
				"{} {}",
				vector.name,
				candidate.name
			);
			let delay = decoder.delay() * vector.channels as usize;

			let mut pcm = Vec::new();
			for packet in &packets {
				decoder.decode(packet).unwrap();
				while let Some(output) = decoder.receive().unwrap() {
					pcm.extend(output.samples);
				}
			}
			decoder.flush().unwrap();
			while let Some(output) = decoder.receive().unwrap() {
				pcm.extend(output.samples);
			}
			compare(vector, decoder.name(), vector.bound(decoder.name()), &pcm[delay..]);
			tested += 1;
		}
		assert_eq!(
			tested,
			vector.decoders(),
			"{}: a bounded backend was not tested",
			vector.name
		);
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
		let opened = decode::Consumer::new(&broadcast, &config, name, options).await;
		if vector.decoders() == 0 {
			assert!(
				opened.is_err(),
				"{}: decoded with no bounded backend compiled",
				vector.name
			);
			continue;
		}
		let mut decoder = opened.unwrap();
		let mut bound = vector.bound(decoder.name());
		// The consumer ends output where the track's last packet does, clipping a flushed
		// tail that runs past it.
		bound.tail = 0;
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
					actual.abs_diff(elapsed) <= vector.container.resolution(),
					"{}: {:?} versus {:?}",
					vector.name,
					actual,
					elapsed
				);
				pcm.extend(samples(&frame.data));
			}
		}
		// Decoded from the track's first packet, so no warmup is trimmed.
		compare(vector, "consumer", bound, &pcm);
	}
}
