//! AAC constraints, the sibling of the `opus` and `pcm` modules.
//!
//! The decode side. There is no Rust AAC encoder, so `encode` produces AAC only
//! through a platform backend and otherwise reads AAC that a gateway produced.

use crate::Error;

/// The audioObjectType of AAC-LC (ISO 14496-3 Table 1.17), the one profile we decode.
const PROFILE_LC: u8 = 2;

/// The widest sample rate an AudioSpecificConfig can name: the escape from the
/// frequency table is a 24-bit field.
const MAX_SAMPLE_RATE: u32 = 0xFF_FFFF;

/// Reject what the decoder can't open, by the numbers a config actually carries.
fn validate(config: &moq_mux::codec::aac::Config) -> Result<(), Error> {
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
	if config.sample_rate > MAX_SAMPLE_RATE {
		return Err(Error::Unsupported(format!(
			"aac sample rate must fit 24 bits (got {})",
			config.sample_rate
		)));
	}
	Ok(())
}

/// [`config`], validated as the AAC-LC mono or stereo symphonia decodes.
///
/// The profile is read back out of the resulting config rather than taken from
/// the catalog codec string: the description is what the decoder acts on, and
/// the two disagree when a gateway copies through a codec string it never parsed.
pub(crate) fn description(
	catalog: &hang::catalog::AudioConfig,
	profile: u8,
) -> Result<(bytes::Bytes, moq_mux::codec::aac::Config), Error> {
	if catalog.description.is_none() {
		// Refuse what symphonia can't open before synthesis, so the error stays the
		// decoder's rather than the config encoder's.
		validate(&moq_mux::codec::aac::Config::new(
			profile,
			catalog.sample_rate,
			catalog.channel_count,
		))?;
	}
	let (description, parsed) = config(catalog, profile)?;
	// HE-AAC has two spellings: one leads with SBR or PS, and the backward-compatible one
	// leads with LC and hides SBR in a sync extension after the core. The parse reports both
	// as profile 5 or 29, so `validate` refuses either. Symphonia reads that extension only
	// when the leading object type is already SBR or PS, so a stream accepted here would be
	// quietly half-decoded.
	validate(&parsed)?;
	Ok((description, parsed))
}

/// The AudioSpecificConfig to open a decoder with, and what it parses to.
///
/// Prefers the catalog `description` verbatim, since re-encoding the parsed
/// fields would drop any extension it carries. Without one, an AAC-LC config is
/// synthesized from the declared rate and channels; legacy and LOC packets then
/// carry ADTS headers that must agree with it (see [`adts`]), while CMAF samples
/// remain raw. ADTS can't signal SBR or PS, so an HE-AAC stream in it declares
/// its LC core and signals the rest in band.
pub(crate) fn config(
	catalog: &hang::catalog::AudioConfig,
	profile: u8,
) -> Result<(bytes::Bytes, moq_mux::codec::aac::Config), Error> {
	let description = match &catalog.description {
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
			if profile != PROFILE_LC {
				return Err(Error::Unsupported(format!(
					"aac catalog without a description must be AAC-LC (got mp4a.40.{profile})"
				)));
			}
			// Synthesis keeps only the low 24 bits, which would open the decoder at
			// the wrong rate.
			if catalog.sample_rate > MAX_SAMPLE_RATE {
				return Err(Error::Unsupported(format!(
					"aac sample rate must fit 24 bits (got {})",
					catalog.sample_rate
				)));
			}

			// What's left to refuse is a channel count with no channelConfiguration, which no
			// decoder can open, so it stays a capability refusal for backend selection.
			moq_mux::codec::aac::Config::new(profile, catalog.sample_rate, catalog.channel_count)
				.encode()
				.map_err(|err| Error::Unsupported(format!("aac config: {err}")))?
		}
	};

	let parsed = moq_mux::codec::aac::Config::parse(&mut description.as_ref())
		.map_err(|err| Error::Unsupported(format!("invalid AAC description: {err}")))?;
	Ok((description, parsed))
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
		5 | 29 => true,
		PROFILE_LC => config.channel_count >= 3,
		_ => false,
	}
}

/// Whether the packets carry ADTS headers: legacy and LOC packets without a
/// catalog description do, and demuxed CMAF samples never do.
pub(crate) fn adts(catalog: &hang::catalog::AudioConfig) -> bool {
	catalog.description.is_none() && !matches!(catalog.container, hang::catalog::Container::Cmaf { .. })
}

/// The raw AAC block in an ADTS `packet`, refused unless the header agrees with
/// the synthesized `config` and carries one block.
pub(crate) fn adts_payload<'a>(packet: &'a [u8], config: &moq_mux::codec::aac::Config) -> Result<&'a [u8], Error> {
	let header =
		moq_mux::codec::aac::adts::Header::parse(packet).map_err(|err| Error::Decode(format!("aac: {err}")))?;
	// ADTS's 3-bit channelConfiguration: 1 to 6 name that many channels, 7 is 7.1,
	// and 0 (a program config element) matches no synthesized config.
	let channels = match header.channel_config {
		7 => 8,
		config => u32::from(config),
	};
	if header.object_type != config.profile
		|| header.sample_rate != config.sample_rate
		|| channels != config.channel_count
		|| header.blocks != 1
	{
		return Err(Error::Decode(
			"ADTS header disagrees with the AAC-LC catalog or carries multiple blocks".into(),
		));
	}
	header
		.payload(packet)
		.map_err(|err| Error::Decode(format!("aac: {err}")))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn catalog(profile: u8, sample_rate: u32, channels: u32) -> hang::catalog::AudioConfig {
		hang::catalog::AudioConfig::new(hang::catalog::AAC { profile }, sample_rate, channels)
	}

	#[test]
	fn adts_7_1_matches_an_8_channel_config() {
		// AAC-LC, 48 kHz, channelConfiguration 7, one block of one byte.
		let packet = [0xFF, 0xF1, 0x4D, 0xC0, 0x01, 0x1F, 0xFC, 0x00];
		let config = moq_mux::codec::aac::Config::new(2, 48_000, 8);
		assert_eq!(adts_payload(&packet, &config).unwrap(), &[0x00]);
	}

	#[test]
	fn description_is_kept_verbatim() {
		let mut config = catalog(2, 44_100, 1);
		// AAC-LC with an explicit 24-bit rate: re-encoding the parsed fields would
		// produce the 2-byte form instead.
		config.description = Some(bytes::Bytes::from_static(&[0x17, 0x80, 0x56, 0x22, 0x08]));

		let (description, _) = description(&config, 2).unwrap();
		assert_eq!(description.as_ref(), &[0x17, 0x80, 0x56, 0x22, 0x08]);
	}

	#[test]
	fn description_is_synthesized_from_catalog_fields() {
		// AAC-LC (2), 44100 Hz (index 4), mono (config 1).
		let (description, _) = description(&catalog(2, 44_100, 1), 2).unwrap();
		assert_eq!(description.as_ref(), &[0x12, 0x08]);
	}

	#[test]
	fn rejects_he_aac() {
		// HE-AAC (5), 44100 Hz, stereo: the form that says so up front. The
		// backward-compatible spelling parses as profile 5 too.
		let err = description(&catalog(5, 44_100, 2), 5).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.5")));
	}

	#[test]
	fn rejects_an_extended_profile_before_synthesis() {
		// mp4a.40.34 is MP3-in-MP4, which this decoder can't play: validate refuses
		// any profile but AAC-LC before a config is synthesized.
		let err = description(&catalog(34, 44_100, 2), 34).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.34")));
	}

	#[test]
	fn an_unmappable_channel_count_is_unsupported() {
		// Seven channels have no channelConfiguration, so no backend can open them.
		assert!(matches!(config(&catalog(2, 48_000, 7), 2), Err(Error::Unsupported(_))));
	}

	#[test]
	fn rejects_more_than_stereo() {
		// 12 has no channelConfiguration; 6 does, but the decoder only opens mono and stereo.
		assert!(matches!(
			description(&catalog(2, 48_000, 12), 2),
			Err(Error::Unsupported(msg)) if msg.contains("limited to mono and stereo")
		));
		assert!(matches!(
			description(&catalog(2, 48_000, 6), 2),
			Err(Error::Unsupported(msg)) if msg.contains("limited to mono and stereo")
		));
	}

	#[test]
	fn rejects_a_sample_rate_the_config_cannot_hold() {
		// Past 24 bits the encoder keeps the low bits and drops the rest, so this
		// would synthesize a plausible 44100 Hz config.
		let err = description(&catalog(2, 0x0100_AC44, 2), 2).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("24 bits")));
	}

	#[test]
	fn rejects_backward_compatible_he_aac() {
		// AAC-LC 44100 stereo, then a sync extension naming SBR with the flag set:
		// the signaling an encoder uses so an LC-only decoder can still play the
		// core. Leading object type 2, so only the extension gives it away.
		let mut config = catalog(2, 44_100, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x12, 0x10, 0x56, 0xE5, 0x98]));

		let err = description(&config, 2).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.5")));
	}

	#[test]
	fn rejects_sbr_followed_by_an_unknown_field() {
		// The backward-compatible SBR signaling, then padding where a PS sync extension could
		// follow: the SBR still counts.
		let mut config = catalog(2, 44_100, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x12, 0x10, 0x56, 0xE5, 0x98, 0x00, 0x00]));

		let err = description(&config, 2).unwrap_err();
		assert!(matches!(err, Error::Unsupported(msg) if msg.contains("mp4a.40.5")));
	}

	#[test]
	fn accepts_a_sync_extension_that_declares_no_sbr() {
		// The same config with sbrPresentFlag clear: an extension is present, but it
		// says there is no SBR, so this really is plain AAC-LC.
		let mut config = catalog(2, 44_100, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x12, 0x10, 0x56, 0xE5, 0x18]));

		assert!(description(&config, 2).is_ok());
	}

	#[test]
	fn rejects_description_disagreeing_with_the_codec_string() {
		// The catalog claims LC while the description says HE-AAC; the description wins.
		let mut config = catalog(2, 48_000, 2);
		config.description = Some(bytes::Bytes::from_static(&[0x2B, 0x11, 0x88, 0x00]));

		assert!(matches!(description(&config, 2), Err(Error::Unsupported(_))));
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
		let needs = |profile, rate, channels, description: Option<&'static [u8]>| {
			let mut catalog = catalog(profile, rate, channels);
			catalog.description = description.map(bytes::Bytes::from_static);
			config(&catalog, profile).is_ok_and(|(_, parsed)| needs_platform(&parsed))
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

		assert!(matches!(description(&config, 2), Err(Error::Unsupported(_))));
	}

	#[test]
	fn rejects_missing_shape() {
		assert!(matches!(description(&catalog(2, 0, 1), 2), Err(Error::Unsupported(_))));
		assert!(matches!(
			description(&catalog(2, 44_100, 0), 2),
			Err(Error::Unsupported(_))
		));
	}
}
