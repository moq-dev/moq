//! Pluggable audio decoder backends.
//!
//! The audio mirror of `moq-video`'s decode backends. [`Backend`] is the seam
//! between the codec and the [`Decoder`](super::Decoder) front end, which owns
//! what every codec shares: trimming the startup delay a backend reports.
//!
//! [`open`] tries the platform decoders before the software ones, skipping any
//! that does not advertise the catalog rendition, and refuses when none opens
//! the track. Which backend decodes a codec stays the library's choice. The
//! platform tier is AudioToolbox on macOS and iOS, and on Windows Media
//! Foundation, which advertises HE-AAC signaled in its config and multichannel
//! AAC-LC, and AC-3/E-AC-3 for a host that registers a Dolby decoder with PCM
//! output. The software tier is libopus for Opus, a passthrough for PCM,
//! symphonia for AAC-LC mono and stereo, oxideav-aac for the AAC symphonia
//! refuses (multichannel, and HE-AAC signaled in its config), and oxideav for
//! AC-3 and E-AC-3.

use hang::catalog::{AudioCodec, AudioConfig};

use super::Decoded;
use super::decoder::{Backend as Choice, Config};
use crate::{Error, Layout};

#[cfg(test)]
#[path = "../conformance.rs"]
mod conformance;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod audiotoolbox;
mod libopus;
#[cfg(target_os = "windows")]
mod mediafoundation;
mod oxideav;
mod oxideav_aac;
mod pcm;
mod symphonia;

/// A packet the codec could not decode (truncated, corrupt, or using a feature it lacks),
/// though it stays usable for the next one. Kept apart from an [`Error`] that ends the
/// decoder, so callers drop the packet without telling the two apart by variant, while
/// [`Decoder::decode`](super::Decoder::decode) still returns the [`Error`] it carries.
#[derive(Debug)]
pub(crate) struct Rejected(pub(crate) Error);

impl Rejected {
	/// A packet rejected as [`Error::Decode`].
	pub(crate) fn decode(reason: impl Into<String>) -> Self {
		Self(Error::Decode(reason.into()))
	}
}

/// Whether a submitted packet decoded or was [`Rejected`] alone.
pub(crate) type Submitted = Result<(), Rejected>;

/// An opened decoder: packets in, interleaved `f32` PCM out.
///
/// Output comes back in stream order, but a codec that pipelines (MediaCodec)
/// may hold a packet's samples past later submissions.
///
/// Unwind safe because the published `Decoder` that boxes it is.
pub(crate) trait Backend: Send + std::panic::UnwindSafe + std::panic::RefUnwindSafe {
	/// Submit one packet: an [`Error`] ends the decoder, a [`Rejected`] packet only itself.
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error>;

	/// Pop the oldest ready output, interleaved at [`sample_rate`](Self::sample_rate)
	/// and [`layout`](Self::layout) and untrimmed, or `None` while the codec holds the rest.
	fn receive(&mut self) -> Result<Option<Decoded>, Error>;

	/// Mark the end of input, so [`receive`](Self::receive) returns every output
	/// the codec still holds. The next packet submitted starts new input.
	fn flush(&mut self) -> Result<(), Error>;

	/// Drop codec history, held output included, after a discontinuity, so the
	/// next packet does not predict from audio that is no longer adjacent.
	fn reset(&mut self) -> Result<(), Error>;

	/// The rate this backend decodes to, which may differ from the catalog's.
	fn sample_rate(&self) -> u32;

	/// The layout this backend decodes to, which may differ from the catalog's.
	fn layout(&self) -> Layout;

	/// Whether an empty packet now conceals one lost packet, continuing the audio
	/// from the codec's history.
	fn conceals(&self) -> bool {
		false
	}

	/// Frames at the start of the stream that are codec priming, not media.
	fn delay(&self) -> usize {
		0
	}

	/// The stable lowercase name of this backend, as [`Decoder::name`](super::Decoder::name)
	/// reports it. Callers never select by it.
	fn name(&self) -> &str;
}

type Open = fn(&AudioConfig) -> Result<Box<dyn Backend>, Error>;

/// A backend constructor: its name, the catalog renditions it advertises, and an opener.
struct Candidate {
	name: &'static str,
	supports: fn(&AudioConfig) -> bool,
	/// Run the static part of open for inspection. Playback runs it inside
	/// open so it can report precise configuration errors without parsing twice.
	configured: fn(&AudioConfig) -> bool,
	open: Open,
}

/// Operating-system decoders, in priority order.
const PLATFORM: &[Candidate] = &[
	#[cfg(any(target_os = "macos", target_os = "ios"))]
	Candidate {
		name: audiotoolbox::NAME,
		supports: audiotoolbox::supports,
		configured: audiotoolbox::configured,
		open: audiotoolbox::AudioToolbox::open,
	},
	#[cfg(target_os = "windows")]
	Candidate {
		name: mediafoundation::NAME,
		supports: mediafoundation::supports,
		configured: |_| true,
		open: mediafoundation::MediaFoundation::open,
	},
];

const SOFTWARE: &[Candidate] = &[
	Candidate {
		name: libopus::NAME,
		supports: |config| matches!(config.codec, AudioCodec::Opus),
		configured: |config| libopus::Libopus::configuration(config).is_ok(),
		open: libopus::Libopus::open,
	},
	Candidate {
		name: pcm::NAME,
		supports: |config| matches!(config.codec, AudioCodec::Pcm),
		configured: |config| pcm::Pcm::configuration(config).is_ok(),
		open: pcm::Pcm::open,
	},
	Candidate {
		name: symphonia::NAME,
		supports: |config| matches!(config.codec, AudioCodec::AAC(_)),
		configured: |config| symphonia::Symphonia::configuration(config).is_ok(),
		open: symphonia::Symphonia::open,
	},
	Candidate {
		name: oxideav_aac::NAME,
		supports: oxideav_aac::supports,
		configured: |config| oxideav_aac::OxideavAac::configuration(config).is_ok(),
		open: oxideav_aac::OxideavAac::open,
	},
	Candidate {
		name: oxideav::NAME,
		supports: oxideav::supports,
		configured: |config| oxideav::Oxideav::configuration(config).is_ok(),
		open: oxideav::Oxideav::open,
	},
];

pub(super) fn available_names(catalog: &AudioConfig) -> Vec<&'static str> {
	PLATFORM
		.iter()
		.chain(SOFTWARE)
		.filter(|candidate| (candidate.supports)(catalog) && (candidate.configured)(catalog))
		.map(|candidate| candidate.name)
		.collect()
}

/// Open the first backend that advertises the catalog rendition and accepts the track.
pub(crate) fn open(catalog: &AudioConfig, config: &Config) -> Result<Box<dyn Backend>, Error> {
	let backend = select(catalog, candidates(config.backend, PLATFORM, SOFTWARE))?;
	#[cfg(test)]
	let backend = lag::wrap(backend);
	Ok(backend)
}

/// A candidate to try, and whether it is a platform decoder.
struct Attempt<'a> {
	candidate: &'a Candidate,
	platform: bool,
}

/// The candidates `choice` allows, in the order to try them.
///
/// Takes the tiers as arguments so a test can supply stubs instead of whatever
/// this host compiles in.
fn candidates<'a>(choice: Choice, platform: &'a [Candidate], software: &'a [Candidate]) -> Vec<Attempt<'a>> {
	let software = software.iter().map(|candidate| Attempt {
		candidate,
		platform: false,
	});
	match choice {
		Choice::Software => software.collect(),
		Choice::Auto => platform
			.iter()
			.map(|candidate| Attempt {
				candidate,
				platform: true,
			})
			.chain(software)
			.collect(),
	}
}

fn select(catalog: &AudioConfig, attempts: Vec<Attempt>) -> Result<Box<dyn Backend>, Error> {
	let mut refused = Vec::new();
	// The platform decoders among `refused`, which the fallback warning names.
	let mut skipped = Vec::new();

	for Attempt { candidate, platform } in attempts {
		if !(candidate.supports)(catalog) {
			continue;
		}
		match (candidate.open)(catalog) {
			Ok(backend) => {
				// A platform decoder that refuses the track is otherwise invisible, since
				// `Auto` hands back a working software decoder and says nothing more.
				if !platform && !skipped.is_empty() {
					tracing::warn!(
						decoder = candidate.name,
						skipped = %skipped.join(", "),
						"no platform audio decoder opened the track, falling back to software"
					);
				}
				return Ok(backend);
			}
			Err(err) => {
				tracing::debug!(decoder = candidate.name, error = %err, "audio decoder unavailable, trying next");
				if platform {
					skipped.push(format!("{}: {err}", candidate.name));
				}
				refused.push((candidate.name, err));
			}
		}
	}

	// One refusal is the whole answer, so keep its variant. Among several, a fault
	// outranks the refusals: folding it into `Unsupported` would report a codec
	// failure as a configuration another rendition could avoid.
	if refused.len() == 1 {
		let (_, err) = refused.remove(0);
		return Err(err);
	}
	if let Some(fault) = refused
		.iter()
		.position(|(_, err)| !matches!(err, Error::Unsupported(_)))
	{
		let (_, err) = refused.swap_remove(fault);
		return Err(err);
	}
	if !refused.is_empty() {
		let reasons: Vec<String> = refused.iter().map(|(name, err)| format!("{name}: {err}")).collect();
		return Err(Error::Unsupported(reasons.join(", ")));
	}

	Err(Error::Unsupported(format!(
		"unsupported audio codec: {}",
		catalog.codec
	)))
}

/// Test-only: every backend this thread opens, wrapped to conceal nothing and
/// optionally to hold each packet's output until the next packet or the flush,
/// the way Media Foundation does, so playback can be checked against a pipelining
/// codec on any host.
#[cfg(test)]
pub(super) mod lag {
	use std::cell::Cell;
	use std::collections::VecDeque;

	use super::{Backend, Submitted};
	use crate::decode::Decoded;
	use crate::{Error, Layout};

	thread_local! {
		static WRAP: Cell<Option<bool>> = const { Cell::new(None) };
	}

	/// Wrap what this thread opens from now on: `Some(true)` holds output, and
	/// `Some(false)` only stops concealment. `None` stops wrapping.
	pub(crate) fn set(wrap: Option<bool>) {
		WRAP.set(wrap);
	}

	pub(super) fn wrap(inner: Box<dyn Backend>) -> Box<dyn Backend> {
		match WRAP.get() {
			Some(hold) => Box::new(Lagged {
				inner,
				hold,
				held: None,
				ready: VecDeque::new(),
			}),
			None => inner,
		}
	}

	struct Lagged {
		inner: Box<dyn Backend>,
		hold: bool,
		held: Option<Decoded>,
		ready: VecDeque<Decoded>,
	}

	impl Backend for Lagged {
		fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
			let submitted = self.inner.decode(packet)?;
			while let Some(output) = self.inner.receive()? {
				match self.hold {
					true => self.ready.extend(self.held.replace(output)),
					false => self.ready.push_back(output),
				}
			}
			Ok(submitted)
		}

		fn receive(&mut self) -> Result<Option<Decoded>, Error> {
			Ok(self.ready.pop_front())
		}

		fn flush(&mut self) -> Result<(), Error> {
			self.inner.flush()?;
			self.ready.extend(self.held.take());
			while let Some(output) = self.inner.receive()? {
				self.ready.push_back(output);
			}
			Ok(())
		}

		fn reset(&mut self) -> Result<(), Error> {
			self.held = None;
			self.ready.clear();
			self.inner.reset()
		}

		fn sample_rate(&self) -> u32 {
			self.inner.sample_rate()
		}

		fn layout(&self) -> Layout {
			self.inner.layout()
		}

		fn delay(&self) -> usize {
			self.inner.delay()
		}

		fn name(&self) -> &str {
			self.inner.name()
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Opens anything it advertises and reports which candidate it came from.
	struct Stub(&'static str);

	impl Backend for Stub {
		fn decode(&mut self, _packet: &[u8]) -> Result<Submitted, Error> {
			Ok(Ok(()))
		}

		fn receive(&mut self) -> Result<Option<Decoded>, Error> {
			Ok(None)
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn reset(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn sample_rate(&self) -> u32 {
			48_000
		}

		fn layout(&self) -> Layout {
			Layout::Stereo
		}

		fn name(&self) -> &str {
			self.0
		}
	}

	const PLATFORM_STUB: Candidate = Candidate {
		name: "platform",
		supports: |config| matches!(config.codec, AudioCodec::Opus),
		configured: |_| true,
		open: |_| Ok(Box::new(Stub("platform"))),
	};

	/// Compiled in but refusing the track, like a platform decoder asked for a
	/// layout its framework does not open.
	const REFUSING: Candidate = Candidate {
		name: "refusing",
		supports: |config| matches!(config.codec, AudioCodec::Opus),
		configured: |_| true,
		open: |_| Err(Error::Unsupported("not this track".into())),
	};

	const SOFTWARE_STUB: Candidate = Candidate {
		name: "software",
		supports: |config| matches!(config.codec, AudioCodec::Opus),
		configured: |_| true,
		open: |_| Ok(Box::new(Stub("software"))),
	};

	/// Advertises nothing but PCM, so an Opus track never reaches its opener.
	const PCM_ONLY: Candidate = Candidate {
		name: "pcm-only",
		supports: |config| matches!(config.codec, AudioCodec::Pcm),
		configured: |_| true,
		open: |_| panic!("opened for a codec it does not advertise"),
	};

	fn opus() -> AudioConfig {
		AudioConfig::new(AudioCodec::Opus, 48_000, 2)
	}

	fn pick(choice: Choice, platform: &[Candidate], software: &[Candidate]) -> Result<String, Error> {
		let backend = select(&opus(), candidates(choice, platform, software))?;
		Ok(backend.name().to_owned())
	}

	#[test]
	fn auto_prefers_platform() {
		let name = pick(Choice::Auto, &[PCM_ONLY, PLATFORM_STUB], &[SOFTWARE_STUB]).unwrap();
		assert_eq!(name, "platform");
	}

	#[tracing_test::traced_test]
	#[test]
	fn auto_falls_back_to_software() {
		let name = pick(Choice::Auto, &[REFUSING], &[SOFTWARE_STUB]).unwrap();
		assert_eq!(name, "software");

		logs_assert(
			|lines: &[&str]| match lines.iter().find(|line| line.contains("falling back to software")) {
				Some(warning) if warning.contains("refusing: ") && warning.contains("not this track") => Ok(()),
				Some(warning) => Err(format!("warning does not name the refusal: {warning}")),
				None => Err("no fallback warning".to_owned()),
			},
		);
	}

	/// Software opening first, or past another software refusal, is no platform fallback.
	#[tracing_test::traced_test]
	#[test]
	fn software_opening_first_does_not_warn() {
		let name = pick(Choice::Auto, &[PCM_ONLY], &[SOFTWARE_STUB]).unwrap();
		assert_eq!(name, "software");
		let name = pick(Choice::Software, &[], &[REFUSING, SOFTWARE_STUB]).unwrap();
		assert_eq!(name, "software");
		assert!(!logs_contain("falling back to software"));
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

	/// A backend fault is not a refusal of the track, so it is never folded into one.
	#[test]
	fn a_fault_outranks_refusals() {
		const FAULTY: Candidate = Candidate {
			name: "faulty",
			supports: |config| matches!(config.codec, AudioCodec::Opus),
			configured: |_| true,
			open: |_| Err(Error::Codec("allocation failed".into())),
		};

		let err = pick(Choice::Auto, &[REFUSING], &[FAULTY]).unwrap_err();
		assert!(matches!(err, Error::Codec(_)), "{err:?}");
	}
}
