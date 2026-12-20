//! AAC constraints, the sibling of the `opus` and `pcm` modules.
//!
//! The decode side. There is no Rust AAC encoder, so `encode` produces AAC only
//! through a platform backend and otherwise reads AAC that a gateway produced.

use crate::Error;
use crate::decode::Rejected;

/// The audioObjectType of AAC-LC (ISO 14496-3 Table 1.17).
pub(crate) const PROFILE_LC: u8 = 2;
/// The audioObjectType of HE-AAC: SBR over an AAC-LC core.
pub(crate) const PROFILE_SBR: u8 = 5;
/// The audioObjectType of HE-AACv2: parametric stereo and SBR over a mono AAC-LC core.
pub(crate) const PROFILE_PS: u8 = 29;

/// The widest sample rate an AudioSpecificConfig can name: the escape from the
/// frequency table is a 24-bit field.
const MAX_SAMPLE_RATE: u32 = 0xFF_FFFF;

/// Refuse anything but AAC-LC in mono or stereo, which is all symphonia decodes.
pub(crate) fn require_lc_stereo(config: &moq_mux::codec::aac::Config) -> Result<(), Error> {
	if config.profile != PROFILE_LC {
		return Err(Error::Unsupported(format!(
			"only AAC-LC is supported (got mp4a.40.{})",
			config.profile
		)));
	}
	if !matches!(config.channel_count, 1 | 2) {
		return Err(Error::Unsupported(format!(
			"aac decoding is limited to mono and stereo (got {} channels)",
			config.channel_count
		)));
	}
	Ok(())
}

/// An AudioSpecificConfig to open a decoder with, and what it parses as.
pub(crate) struct Description {
	/// The AudioSpecificConfig bytes, extensions included.
	pub bytes: bytes::Bytes,
	/// What the bytes declare: the leading object type and the decoded rate and channels.
	pub config: moq_mux::codec::aac::Config,
	/// Whether packets carry ADTS headers, which the decoder strips: true for legacy and
	/// LOC packets without a description, false for raw access units.
	pub adts: bool,
}

/// The AudioSpecificConfig to open a decoder with.
///
/// Prefers the catalog `description` verbatim, since re-encoding the parsed
/// fields would drop any extension it carries. Without one, the decoder's config is
/// synthesized from the declared profile, rate, and channels. Legacy and LOC packets
/// then carry ADTS headers that must agree with it; CMAF samples remain raw.
///
/// The profile is read back out of the resulting config rather than taken from
/// the catalog codec string: the description is what the decoder acts on, and
/// the two disagree when a gateway copies through a codec string it never parsed.
/// Each backend refuses the profiles and layouts it can't decode.
pub(crate) fn description(catalog: &hang::catalog::AudioConfig, profile: u8) -> Result<Description, Error> {
	let bytes = match &catalog.description {
		Some(description) => {
			// A single byte can't hold even the object type and rate index. Symphonia
			// rejects it too, but as an opaque "invalid data" from the decode path.
			if description.len() < 2 {
				return Err(Error::Unsupported(format!(
					"aac description must be at least 2 bytes (got {})",
					description.len()
				)));
			}
			description.clone()
		}
		None => {
			if catalog.sample_rate == 0 || catalog.channel_count == 0 {
				return Err(Error::Unsupported(
					"aac catalog without a description must declare a sample rate and channel count".into(),
				));
			}
			// Synthesis would keep the low 24 bits and name another rate.
			if catalog.sample_rate > MAX_SAMPLE_RATE {
				return Err(Error::Unsupported(format!(
					"aac sample rate must fit 24 bits (got {})",
					catalog.sample_rate
				)));
			}

			moq_mux::codec::aac::Config::new(profile, catalog.sample_rate, catalog.channel_count)
				.encode()
				.map_err(|err| Error::Unsupported(format!("aac catalog has no AudioSpecificConfig: {err}")))?
		}
	};

	let config = moq_mux::codec::aac::Config::parse(&mut bytes.as_ref())
		.map_err(|err| Error::Unsupported(format!("invalid AAC description: {err}")))?;

	Ok(Description {
		bytes,
		config,
		adts: catalog.description.is_none() && !matches!(catalog.container, hang::catalog::Container::Cmaf { .. }),
	})
}

impl Description {
	/// The raw access unit inside `packet`, unwrapping its ADTS header when packets carry one.
	///
	/// The header describes the AAC-LC core, so under SBR it names half the output rate, and
	/// under PS a mono core.
	pub(crate) fn payload<'a>(&self, packet: &'a [u8]) -> Result<&'a [u8], Rejected> {
		if !self.adts {
			return Ok(packet);
		}

		let header =
			moq_mux::codec::aac::adts::Header::parse(packet).map_err(|err| Rejected::decode(format!("aac: {err}")))?;
		let (rate, channels) = match self.config.profile {
			PROFILE_SBR => (self.config.sample_rate / 2, self.config.channel_count),
			PROFILE_PS => (self.config.sample_rate / 2, 1),
			_ => (self.config.sample_rate, self.config.channel_count),
		};
		// channelConfiguration 7 is the one whose count is not its value.
		let header_channels = match header.channel_config {
			7 => 8,
			config => u32::from(config),
		};
		if header.object_type != PROFILE_LC
			|| header.sample_rate != rate
			|| header_channels != channels
			|| header.blocks != 1
		{
			return Err(Rejected::decode(
				"ADTS header disagrees with the AAC catalog or carries multiple blocks",
			));
		}
		header
			.payload(packet)
			.map_err(|err| Rejected::decode(format!("aac: {err}")))
	}
}

/// The two-byte AudioSpecificConfig of a `description`'s AAC-LC core, with any
/// SBR or PS signaling dropped, explicit (leading object type 5 or 29) or
/// backward-compatible (a sync extension after the core).
///
/// SBR and PS data rides in band either way, so a decoder that finds it there
/// needs only the core. `None` for any other core object type, a core rate past
/// the frequency table, which two bytes can't carry, or a program config element
/// in place of a channel configuration.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn core(description: &[u8]) -> Option<[u8; 2]> {
	// Every field read sits within the first eight bytes.
	let mut word = [0u8; 8];
	let len = description.len().min(word.len());
	word[..len].copy_from_slice(&description[..len]);
	let word = u64::from_be_bytes(word);
	let available = len as u32 * 8;
	let field =
		|at: u32, width: u32| (at + width <= available).then(|| (word >> (64 - at - width)) & ((1 << width) - 1));

	let leading = field(0, 5)?;
	let index = field(5, 4)?;
	let channels = field(9, 4)?;
	if index == 0xF || channels == 0 {
		return None;
	}
	match leading {
		// The extension's rate, then the core's object type.
		5 | 29 => {
			let at = match field(13, 4)? {
				0xF => 41,
				_ => 17,
			};
			if field(at, 5)? != u64::from(PROFILE_LC) {
				return None;
			}
			// dependsOnCoreCoder or extensionFlag: more GASpecificConfig follows,
			// which two bytes can't keep.
			if field(at + 6, 2).unwrap_or(0) != 0 {
				return None;
			}
			// The core's frameLengthFlag (960-sample frames), absent from a truncated config.
			let frame_length = field(at + 5, 1).unwrap_or(0);
			Some(((u64::from(PROFILE_LC) << 11 | index << 7 | channels << 3 | frame_length << 2) as u16).to_be_bytes())
		}
		// Already the core, up to its frameLengthFlag, unless dependsOnCoreCoder or
		// extensionFlag says more of its GASpecificConfig follows.
		2 if field(14, 2)? == 0 => Some([description[0], description[1]]),
		_ => None,
	}
}

/// Whether `config` is AAC that only a platform decoder plays: HE-AAC v1 or v2
/// signaled in the config (explicitly or backward-compatibly, which both parse
/// as profile 5 or 29), or AAC-LC with three or more channels.
///
/// Mono and stereo AAC-LC stays on symphonia everywhere, including HE-AAC whose
/// SBR or PS rides only in band: that plays its LC core.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn needs_platform(config: &moq_mux::codec::aac::Config) -> bool {
	match config.profile {
		PROFILE_SBR | PROFILE_PS => true,
		PROFILE_LC => config.channel_count >= 3,
		_ => false,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn catalog(profile: u8, sample_rate: u32, channels: u32) -> hang::catalog::AudioConfig {
		hang::catalog::AudioConfig::new(hang::catalog::AAC { profile }, sample_rate, channels)
	}

	/// The description symphonia opens, refusing what it can't decode.
	fn lc(catalog: &hang::catalog::AudioConfig, profile: u8) -> Result<bytes::Bytes, Error> {
		let description = description(catalog, profile)?;
		require_lc_stereo(&description.config)?;
		Ok(description.bytes)
	}

	#[test]
	fn adts_7_1_matches_an_8_channel_config() {
		// AAC-LC, 48 kHz, channelConfiguration 7, one block of one byte.
		let packet = [0xFF, 0xF1, 0x4D, 0xC0, 0x01, 0x1F, 0xFC, 0x00];
		let description = description(&catalog(2, 48_000, 8), 2).unwrap();
		assert!(description.adts);
		assert_eq!(description.payload(&packet).unwrap(), &[0x00]);
	}

	#[test]
	fn description_is_kept_verbatim() {
		let mut config = catalog(2, 44_100, 1);
		// AAC-LC with an explicit 24-bit rate: re-encoding the parsed fields would
		// produce the 2-byte form instead.
		config.description = Some(bytes::Bytes::from_static(&[0x17, 0x80, 0x56, 0x22, 0x08]));

		let description = lc(&config, 2).unwrap();
		assert_eq!(description.as_ref(), &[0x17, 0x80, 0x56, 0x22, 0x08]);
	}

	#[test]
	fn description_is_synthesized_from_catalog_fields() {
		// AAC-LC (2), 44100 Hz (index 4), mono (config 1).
		let description = lc(&catalog(2, 44_100, 1), 2).unwrap();
		assert_eq!(description.as_ref(), &[0x12, 0x08]);
	}

	#[test]
	fn rejects_he_aac() {
		// HE-AAC (5), 44100 Hz, stereo: the form that says so up front. The
		// backward-compatible spelling parses as profile 5 too.
		let err = lc(&catalog(5, 44_100, 2), 5).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.5")));
	}

	#[test]
	fn rejects_an_extended_profile() {
		// mp4a.40.34 is MP3-in-MP4, which symphonia can't play: any profile but AAC-LC
		// is refused.
		let err = lc(&catalog(34, 44_100, 2), 34).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.34")));
	}

	#[test]
	fn an_unmappable_channel_count_is_unsupported() {
		// Seven channels have no channelConfiguration, so no backend can open them.
		assert!(matches!(
			description(&catalog(2, 48_000, 7), 2),
			Err(Error::Unsupported(_))
		));
	}

	#[test]
	fn rejects_more_than_stereo() {
		// 12 has no channelConfiguration to synthesize; 6 does, but symphonia only opens mono
		// and stereo.
		assert!(matches!(lc(&catalog(2, 48_000, 12), 2), Err(Error::Unsupported(_))));
		assert!(matches!(
			lc(&catalog(2, 48_000, 6), 2),
			Err(Error::Unsupported(msg)) if msg.contains("limited to mono and stereo")
		));
	}

	#[test]
	fn rejects_a_sample_rate_the_config_cannot_hold() {
		// Past 24 bits the encoder keeps the low bits and drops the rest, so this
		// would synthesize a plausible 44100 Hz config.
		let err = lc(&catalog(2, 0x0100_AC44, 2), 2).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("24 bits")));
	}

	#[test]
	fn rejects_backward_compatible_he_aac() {
		// AAC-LC 44100 stereo, then a sync extension naming SBR with the flag set:
		// the signaling an encoder uses so an LC-only decoder can still play the
		// core. Leading object type 2, so only the extension gives it away.
		let mut config = catalog(2, 44_100, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x12, 0x10, 0x56, 0xE5, 0x98]));

		let err = lc(&config, 2).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.5")));
	}

	#[test]
	fn rejects_sbr_followed_by_an_unknown_field() {
		// The backward-compatible SBR signaling, then padding where a PS sync extension could
		// follow: the SBR still counts.
		let mut config = catalog(2, 44_100, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x12, 0x10, 0x56, 0xE5, 0x98, 0x00, 0x00]));

		let err = lc(&config, 2).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.5")));
	}

	#[test]
	fn accepts_a_sync_extension_that_declares_no_sbr() {
		// The same config with sbrPresentFlag clear: an extension is present, but it
		// says there is no SBR, so this really is plain AAC-LC.
		let mut config = catalog(2, 44_100, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x12, 0x10, 0x56, 0xE5, 0x18]));

		assert!(lc(&config, 2).is_ok());
	}

	#[test]
	fn rejects_description_disagreeing_with_the_codec_string() {
		// The catalog claims LC while the description says HE-AAC; the description wins.
		let mut config = catalog(2, 48_000, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x2B, 0x11, 0x88, 0x00]));

		assert!(matches!(lc(&config, 2), Err(Error::Unsupported(_))));
	}

	#[test]
	fn core_strips_sbr_and_ps() {
		// HE-AAC v1, 24 kHz stereo core extended to 48 kHz: AAC-LC at 24 kHz stereo.
		assert_eq!(core(&[0x2B, 0x11, 0x88, 0x00]), Some([0x13, 0x10]));
		// HE-AAC v2, the same rates over a mono core.
		assert_eq!(core(&[0xEB, 0x09, 0x88]), Some([0x13, 0x08]));
		// HE-AAC v1 over a 960-sample core keeps its frameLengthFlag.
		assert_eq!(core(&[0x2B, 0x11, 0x8A, 0x00]), Some([0x13, 0x14]));
		// Backward-compatible SBR after a 22.05 kHz stereo core.
		assert_eq!(core(&[0x12, 0x10, 0x56, 0xE5, 0x98]), Some([0x12, 0x10]));
		// Backward-compatible SBR and PS after a 24 kHz mono core.
		assert_eq!(core(&[0x13, 0x08, 0x56, 0xE5, 0x9D, 0x48, 0x80]), Some([0x13, 0x08]));
		// An explicit extension over a core that depends on a core coder.
		assert_eq!(core(&[0x2B, 0x11, 0x89, 0x00, 0x00]), None);
		// An explicit extension over a core that isn't LC (AAC Main).
		assert_eq!(core(&[0x2B, 0x11, 0x84, 0x00]), None);
		// A program config element in place of a channel configuration.
		assert_eq!(core(&[0x13, 0x00, 0x00, 0x00]), None);
		// A core that depends on a core coder.
		assert_eq!(core(&[0x13, 0x12]), None);
		// A core whose extensionFlag carries extensionFlag3 into a third byte.
		assert_eq!(core(&[0x12, 0x11, 0x00]), None);
		// An explicit 24-bit core rate doesn't fit the two-byte form.
		assert_eq!(core(&[0x2F, 0x80, 0x00, 0x00, 0x00, 0x00]), None);
		assert_eq!(core(&[0x2B]), None);
	}

	#[test]
	fn only_he_aac_and_multichannel_need_a_platform_decoder() {
		let needs = |profile, rate, channels, asc: Option<&'static [u8]>| {
			let mut catalog = catalog(profile, rate, channels);
			catalog.description = asc.map(bytes::Bytes::from_static);
			description(&catalog, profile).is_ok_and(|parsed| needs_platform(&parsed.config))
		};
		// HE-AAC v1 and v2, explicit.
		assert!(needs(5, 48_000, 2, Some(&[0x2B, 0x11, 0x88, 0x00])));
		assert!(needs(29, 48_000, 2, Some(&[0xEB, 0x09, 0x88])));
		// HE-AAC v1 and v2, backward-compatible.
		assert!(needs(2, 48_000, 2, Some(&[0x13, 0x10, 0x56, 0xE5, 0x98])));
		assert!(needs(2, 48_000, 2, Some(&[0x13, 0x08, 0x56, 0xE5, 0x9D, 0x48, 0x80])));
		// Multichannel AAC-LC, with and without a description.
		assert!(needs(2, 48_000, 6, None));
		assert!(needs(2, 48_000, 3, None));
		assert!(needs(2, 48_000, 6, Some(&[0x11, 0xB0])));

		// Mono and stereo AAC-LC, including a sync extension that declares no SBR.
		assert!(!needs(2, 44_100, 1, Some(&[0x12, 0x08])));
		assert!(!needs(2, 48_000, 2, None));
		assert!(!needs(2, 44_100, 2, Some(&[0x12, 0x10, 0x56, 0xE5, 0x18])));
		// AAC Main and LTP, which no backend decodes.
		assert!(!needs(2, 48_000, 2, Some(&[0x09, 0x90])));
		assert!(!needs(2, 48_000, 2, Some(&[0x21, 0x90])));
		// Seven channels have no channelConfiguration to synthesize.
		assert!(!needs(2, 48_000, 7, None));
	}

	#[test]
	fn rejects_truncated_description() {
		let mut config = catalog(2, 44_100, 1);
		config.description = Some(bytes::Bytes::from_static(&[0x12]));

		assert!(matches!(lc(&config, 2), Err(Error::Unsupported(_))));
	}

	#[test]
	fn rejects_missing_shape() {
		assert!(matches!(lc(&catalog(2, 0, 1), 2), Err(Error::Unsupported(_))));
		assert!(matches!(lc(&catalog(2, 44_100, 0), 2), Err(Error::Unsupported(_))));
	}
}
