//! Pluggable audio encoder backends.
//!
//! The mirror of the decode backends. [`Backend`] is the seam between the codec
//! and the [`Encoder`](super::Encoder) front end, which owns what every backend
//! of a codec shares: validating [`Config`](super::Config) against the
//! codec, framing the input, draining the startup delay at the end, and the
//! catalog entry, whose description is synthesized from the config rather than
//! read back from the backend.
//!
//! [`open`] tries the platform encoders before the software ones, skipping any
//! that does not emit the codec, and refuses when none opens. Which backend
//! encodes a codec stays the library's choice. The platform tier is AudioToolbox
//! on macOS and iOS and Media Foundation's AAC encoder on Windows. The software
//! tier is libopus for Opus, a passthrough for PCM, and oxideav-aac for AAC on hosts
//! with no platform encoder.

use super::Encoded;
use super::encoder::{Backend as Choice, Codec, Config};
use crate::Error;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod audiotoolbox;
mod libopus;
#[cfg(target_os = "windows")]
mod mediafoundation;
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows")))]
mod oxideav_aac;
mod pcm;

#[cfg(test)]
pub(crate) mod stub;

/// An opened encoder: frames of interleaved `f32` PCM in, packets out.
///
/// Input arrives at the config's rate, in the crate's canonical channel order
/// for the config's layout; a codec with another native order reorders it here.
///
/// Every frame becomes exactly one packet, in submission order, but a codec that
/// pipelines (MediaCodec, AudioToolbox, Media Foundation) may hold it past later submissions: the
/// producer stamps each packet with the frame it pairs with by that order.
///
/// Unwind safe because the published `Encoder` that boxes it is.
pub(crate) trait Backend: Send + std::panic::UnwindSafe + std::panic::RefUnwindSafe {
	/// Submit exactly one frame of the codec's frame size.
	fn encode(&mut self, pcm: &[f32]) -> Result<(), Error>;

	/// Pop the oldest packet that is ready, or `None` while the codec holds the rest.
	fn receive(&mut self) -> Result<Option<Encoded>, Error>;

	/// Mark the end of input, so [`receive`](Self::receive) returns every packet
	/// the codec still holds. The next frame submitted starts new input.
	fn flush(&mut self) -> Result<(), Error>;

	/// Drop codec history, held packets included, so the next frame codes as if
	/// it were the first.
	fn reset(&mut self);

	/// Retune the live encoder to `bitrate` bits per second, a no-op at the current
	/// rate.
	///
	/// No default: a backend that can't change rate mid-stream refuses with
	/// [`Error::Unsupported`] and keeps its opening rate, rather than inheriting a
	/// silent no-op that ignores congestion.
	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error>;

	/// The current target bitrate in bits per second, as the codec resolved it.
	fn bitrate(&self) -> u64;

	/// Frames of codec priming at the start of the decoded stream, at the codec
	/// rate: Opus lookahead, AAC encoder delay.
	fn delay(&self) -> usize;

	/// The stable lowercase name of this backend, as [`Encoder::name`](super::Encoder::name)
	/// reports it. Callers never select by it.
	fn name(&self) -> &str;
}

/// A backend constructor: its name, the codecs it emits, and an opener.
struct Candidate {
	name: &'static str,
	codecs: &'static [Codec],
	open: fn(&Config) -> Result<Box<dyn Backend>, Error>,
}

/// Operating-system encoders, in priority order.
const PLATFORM: &[Candidate] = &[
	#[cfg(any(target_os = "macos", target_os = "ios"))]
	Candidate {
		name: audiotoolbox::NAME,
		codecs: &[Codec::Aac],
		open: audiotoolbox::AudioToolbox::open,
	},
	#[cfg(target_os = "windows")]
	Candidate {
		name: mediafoundation::NAME,
		codecs: &[Codec::Aac],
		open: mediafoundation::MediaFoundation::open,
	},
];

const SOFTWARE: &[Candidate] = &[
	#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows")))]
	Candidate {
		name: oxideav_aac::NAME,
		codecs: &[Codec::Aac],
		open: oxideav_aac::OxideavAac::open,
	},
	Candidate {
		name: libopus::NAME,
		codecs: &[Codec::Opus],
		open: libopus::Libopus::open,
	},
	Candidate {
		name: pcm::NAME,
		codecs: &[Codec::Pcm],
		open: pcm::Pcm::open,
	},
];

/// The platform tier on a test thread that called [`stub::install`], so AAC tests
/// open the same backend on every host and every other test sees the real tiers.
#[cfg(test)]
const STUB_PLATFORM: &[Candidate] = &[Candidate {
	name: stub::NAME,
	codecs: &[Codec::Aac],
	open: stub::Stub::open,
}];

/// Open the first backend that emits the codec and accepts the config.
pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
	#[cfg(test)]
	let platform = match stub::installed() {
		true => STUB_PLATFORM,
		false => PLATFORM,
	};
	#[cfg(not(test))]
	let platform = PLATFORM;

	select(config, candidates(config.backend, platform, SOFTWARE))
}

/// The candidates `choice` allows, in the order to try them.
///
/// Takes the tiers as arguments so a test can supply stubs instead of whatever
/// this host compiles in.
fn candidates<'a>(choice: Choice, platform: &'a [Candidate], software: &'a [Candidate]) -> Vec<&'a Candidate> {
	match choice {
		Choice::Software => software.iter().collect(),
		Choice::Auto => platform.iter().chain(software).collect(),
	}
}

fn select(config: &Config, candidates: Vec<&Candidate>) -> Result<Box<dyn Backend>, Error> {
	let codec = config.codec;
	let mut refused = Vec::new();

	for candidate in candidates {
		if !candidate.codecs.contains(&codec) {
			continue;
		}
		match (candidate.open)(config) {
			Ok(backend) => return Ok(backend),
			Err(err) => refused.push((candidate.name, err)),
		}
	}

	// One refusal is the whole answer, so keep its variant.
	if refused.len() == 1 {
		let (_, err) = refused.remove(0);
		return Err(err);
	}
	if !refused.is_empty() {
		let reasons: Vec<String> = refused.iter().map(|(name, err)| format!("{name}: {err}")).collect();
		return Err(Error::Unsupported(reasons.join(", ")));
	}

	let available: Vec<&str> = PLATFORM
		.iter()
		.chain(SOFTWARE)
		.filter(|c| c.codecs.contains(&codec))
		.map(|c| c.name)
		.collect();
	let available = match available.is_empty() {
		true => "none".to_owned(),
		false => available.join(", "),
	};
	Err(Error::Unsupported(match config.backend {
		Choice::Software => format!("no software {codec} audio encoder (this build has: {available})"),
		Choice::Auto => format!("no {codec} audio encoder (this build has: {available})"),
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Opens anything it advertises and reports which candidate it came from.
	struct Fake(&'static str);

	impl Backend for Fake {
		fn encode(&mut self, _pcm: &[f32]) -> Result<(), Error> {
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(None)
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn reset(&mut self) {}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn bitrate(&self) -> u64 {
			0
		}

		fn delay(&self) -> usize {
			0
		}

		fn name(&self) -> &str {
			self.0
		}
	}

	const PLATFORM_STUB: Candidate = Candidate {
		name: "platform",
		codecs: &[Codec::Aac],
		open: |_| Ok(Box::new(Fake("platform"))),
	};

	/// Compiled in but refusing the config, like a platform encoder asked for a
	/// layout its framework does not open.
	const REFUSING: Candidate = Candidate {
		name: "refusing",
		codecs: &[Codec::Aac],
		open: |_| Err(Error::Unsupported("not these config".into())),
	};

	const SOFTWARE_STUB: Candidate = Candidate {
		name: "software",
		codecs: &[Codec::Aac],
		open: |_| Ok(Box::new(Fake("software"))),
	};

	/// Emits nothing but PCM, so an AAC request never reaches its opener.
	const PCM_ONLY: Candidate = Candidate {
		name: "pcm-only",
		codecs: &[Codec::Pcm],
		open: |_| panic!("opened for a codec it does not emit"),
	};

	fn aac(backend: Choice) -> Config {
		Config {
			backend,
			..Config::from_input(Codec::Aac, &Default::default())
		}
	}

	fn pick(choice: Choice, platform: &[Candidate], software: &[Candidate]) -> Result<String, Error> {
		let config = aac(choice);
		let backend = select(&config, candidates(config.backend, platform, software))?;
		Ok(backend.name().to_owned())
	}

	#[test]
	fn auto_prefers_platform() {
		let name = pick(Choice::Auto, &[PCM_ONLY, PLATFORM_STUB], &[SOFTWARE_STUB]).unwrap();
		assert_eq!(name, "platform");
	}

	#[test]
	fn auto_falls_back_to_software() {
		let name = pick(Choice::Auto, &[REFUSING], &[SOFTWARE_STUB]).unwrap();
		assert_eq!(name, "software");
	}

	#[test]
	fn software_skips_platform() {
		let name = pick(Choice::Software, &[PLATFORM_STUB], &[SOFTWARE_STUB]).unwrap();
		assert_eq!(name, "software");
	}

	#[test]
	fn every_refusal_is_reported() {
		const ALSO_REFUSING: Candidate = Candidate {
			name: "also-refusing",
			..REFUSING
		};

		let err = pick(Choice::Auto, &[REFUSING], &[ALSO_REFUSING]).unwrap_err();
		let message = err.to_string();
		assert!(
			message.contains("refusing: ") && message.contains("also-refusing: "),
			"{message}"
		);
	}

	/// AAC encodes in software where no platform encoder is compiled in.
	#[test]
	#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows")))]
	fn aac_uses_software_without_a_platform_encoder() {
		assert_eq!(open(&aac(Choice::Auto)).unwrap().name(), "oxideav-aac");
	}

	/// The stub stands in for the platform tier only, so `Software` never opens it.
	#[test]
	fn stub_is_not_software() {
		let _stub = stub::install();
		assert_eq!(open(&aac(Choice::Auto)).unwrap().name(), stub::NAME);

		let software = open(&aac(Choice::Software));
		if cfg!(any(target_os = "macos", target_os = "ios", target_os = "windows")) {
			let err = software.err().expect("no software AAC encoder");
			assert!(err.to_string().contains("no software aac"), "{err}");
		} else {
			assert_eq!(software.unwrap().name(), "oxideav-aac");
		}
	}
}
