//! AAC.
//!
//! ISO 14496-3 AudioSpecificConfig parse and encode lives in [`Config`].
//! [`Import`] publishes raw AAC frames (not ADTS) to a moq broadcast.

/// ADTS framing for AAC packets without an AudioSpecificConfig.
pub mod adts;

mod import;

pub use import::*;

use bytes::{Buf, Bytes};

/// AAC parsing errors.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The AudioSpecificConfig is shorter than its two-byte minimum.
	#[error("AudioSpecificConfig must be at least 2 bytes")]
	ConfigTooShort,

	/// The extended audioObjectType is truncated.
	#[error("extended audioObjectType requires 2 additional bytes")]
	ExtendedConfigTooShort,

	/// The AudioSpecificConfig ends before its required fields.
	#[error("AudioSpecificConfig incomplete")]
	IncompleteConfig,

	/// The explicit sample rate is truncated.
	#[error("explicit sample rate requires 3 additional bytes")]
	ExplicitSampleRateTooShort,

	/// The sample rate index is unsupported.
	#[error("unsupported sample rate index: {0}")]
	UnsupportedSampleRateIndex(u8),

	/// The channelConfiguration is a reserved value (8, 9, 10, or 15).
	#[error("reserved channelConfiguration: {0}")]
	ReservedChannelConfig(u8),

	/// A channel count that does not pick a channelConfiguration on its own.
	///
	/// Counts 1 through 6 are that configuration, and 8 channels are configuration 7 (7.1).
	/// Seven channels (6.1, or configuration 11) and 24 (22.2, configuration 13) have a
	/// configuration but also program config element layouts, so the speaker positions are
	/// not guessed. Every other count has no configuration at all.
	#[error("cannot pick a channelConfiguration for {0} channels")]
	UnsupportedChannelCount(u32),

	/// A program config element is used with an object type that has no GASpecificConfig.
	#[error("channelConfiguration 0 is unsupported for audioObjectType {0}")]
	ProgramConfigUnsupported(u8),

	/// ADTS signals a program config element, but none leads the first raw data block.
	#[error("channelConfiguration 0 without a program config element leading the first raw data block")]
	ProgramConfigMissing,

	/// The program config element ends before its declared fields.
	#[error("program config element truncated")]
	ProgramConfigTruncated,

	/// The program config element declares zero channels.
	#[error("program config element declares no channels")]
	ProgramConfigEmpty,

	/// Raw AAC publication needs an AudioSpecificConfig in the catalog.
	#[error("raw AAC publication requires an AudioSpecificConfig description")]
	MissingDescription,

	/// The AudioSpecificConfig carries syntax an exact parse does not read, such as another object
	/// type's specific config.
	#[error("unsupported AudioSpecificConfig: {0}")]
	UnsupportedConfig(&'static str),

	/// Whole bytes follow the AudioSpecificConfig's last field.
	#[error("{0} bytes after the AudioSpecificConfig")]
	TrailingBytes(usize),

	/// An ADTS header or frame is invalid, or cannot carry the frame.
	#[error("adts: {0}")]
	Adts(#[from] adts::Error),
}

/// A result using this module's error type.
pub type Result<T> = std::result::Result<T, Error>;

/// Typed AAC configuration mirroring the relevant fields of an
/// AudioSpecificConfig.
///
/// Marked `#[non_exhaustive]`: build one with [`new`](Self::new) or [`parse`](Self::parse).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
	/// The leading audioObjectType: 2 for AAC-LC, 5 for HE-AAC (SBR), 29 for HE-AACv2 (PS).
	pub profile: u8,
	/// The decoded output rate: under SBR, the extension rate rather than the core's.
	pub sample_rate: u32,
	/// The decoded output channels: two under PS, which a mono core carries.
	pub channel_count: u32,
}

impl Config {
	/// A config for `profile` (the audioObjectType) at the decoded `sample_rate` and `channel_count`.
	pub fn new(profile: u8, sample_rate: u32, channel_count: u32) -> Self {
		Self {
			profile,
			sample_rate,
			channel_count,
		}
	}

	/// Parse an AudioSpecificConfig buffer.
	///
	/// Handles basic formats (object_type < 31), extended formats
	/// (object_type == 31), and explicit sample rates (freq_index == 15). The
	/// fields are bit-packed and not byte-aligned, so a bit reader is required:
	/// with an explicit 24-bit rate the channelConfiguration lands mid-byte after
	/// it. A channelConfiguration of 0 takes the count from the program config element
	/// that follows, and a reserved one is refused.
	///
	/// Explicit SBR and PS report what the stream plays as, the extension rate and stereo, not
	/// their AAC-LC core, whether signaled hierarchically (audioObjectType 5 or 29) or by a
	/// backward-compatible sync extension, which then reports profile 5 or 29 too. Implicit SBR,
	/// found only in band, reports the core, as does a sync extension behind fields this parser
	/// doesn't follow. The whole buffer is consumed.
	pub fn parse<T: Buf>(buf: &mut T) -> Result<Self> {
		// The whole buffer is the config, extensions included, so it is consumed.
		let data = buf.copy_to_bytes(buf.remaining());
		let mut asc = data.as_ref();
		let len = asc.len();
		let mut reader = BitReader::new(&mut asc);
		let (mut config, fields) = Self::read(&mut reader)?;
		// Whatever the later fields recognized before one this parser doesn't follow still holds,
		// so SBR found ahead of an unknown field isn't lost to the core.
		let _ = Self::read_rest(&mut reader, len, &mut config, fields);
		Ok(config)
	}

	/// Parse an AudioSpecificConfig that spans `asc`, at most [`CONFIG_MAX_LEN`] bytes.
	///
	/// Unlike [`parse`](Self::parse), every field is read: a GASpecificConfig's (the AAC object
	/// types), any error resilience `epConfig` without its protection config, and the
	/// backward-compatible SBR and PS signaling of a sync extension. Another object type's specific
	/// config, or any whole byte past the last field, is refused.
	pub(crate) fn parse_exact(mut asc: &[u8]) -> Result<Self> {
		let len = asc.len();
		let mut reader = BitReader::new(&mut asc);
		let (mut config, fields) = Self::read(&mut reader)?;
		Self::read_rest(&mut reader, len, &mut config, fields)?;
		match len - reader.position().div_ceil(8) {
			0 => Ok(config),
			trailing => Err(Error::TrailingBytes(trailing)),
		}
	}

	/// Read the fields after [`read`](Self::read)'s, in a config `len` bytes long: the rest of
	/// the specific config, then any sync extension, which names what an SBR or PS decoder
	/// plays the core as: the extension rate, and stereo under PS, as explicit signaling would.
	/// Each finding updates `config` whole as soon as it is read, so an error after one keeps it.
	fn read_rest<T: Buf>(reader: &mut BitReader<T>, len: usize, config: &mut Self, fields: Fields) -> Result<()> {
		let Fields {
			object_type,
			core,
			channel_config,
			extension,
		} = fields;

		// The rest of the GASpecificConfig: channelConfiguration 0 already read through its
		// program config element.
		let extension = match (channel_config, extension) {
			(0, extension) => extension.expect("a program config follows a GASpecificConfig"),
			_ if GENERAL_AUDIO.contains(&core) => read_general_audio(reader, core)?,
			_ => return Err(Error::UnsupportedConfig("specific config of a non-AAC object type")),
		};
		let mut read = |n| reader.read(n, Error::IncompleteConfig);
		if matches!(core, 6 | 20) {
			// layerNr.
			read(3)?;
		}
		if extension {
			match core {
				// numOfSubFrame and layer_length.
				22 => _ = read(16)?,
				// The section, scalefactor, and spectral data resilience flags.
				17 | 19 | 20 | 23 => _ = read(3)?,
				_ => {}
			}
			if read(1)? == 1 {
				return Err(Error::UnsupportedConfig("extensionFlag3"));
			}
		}
		// The error resilient AAC object types' epConfig, whose values 2 and 3 add an
		// ErrorProtectionSpecificConfig.
		if matches!(core, 17 | 19..=23) && read(2)? >= 2 {
			return Err(Error::UnsupportedConfig("ErrorProtectionSpecificConfig"));
		}

		// A sync extension signals SBR and PS behind a core that older decoders play alone.
		if !matches!(object_type, OBJECT_TYPE_SBR | OBJECT_TYPE_PS) && len * 8 - reader.position() >= 16 {
			if reader.read(11, Error::IncompleteConfig)? != SYNC_EXTENSION_SBR {
				return Err(Error::UnsupportedConfig("sync extension"));
			}
			let extension = read_object_type(reader)?;
			if !matches!(extension, OBJECT_TYPE_SBR | 22) {
				return Err(Error::UnsupportedConfig("sync extension object type"));
			}
			// sbrPresentFlag, then the extension rate.
			let sbr = reader.read(1, Error::IncompleteConfig)? == 1;
			if sbr {
				config.sample_rate = read_sample_rate(reader)?;
				if extension == OBJECT_TYPE_SBR {
					config.profile = OBJECT_TYPE_SBR;
				}
			}
			if extension == 22 {
				// extensionChannelConfiguration.
				reader.read(4, Error::IncompleteConfig)?;
			} else if sbr && len * 8 - reader.position() >= 12 {
				if reader.read(11, Error::IncompleteConfig)? != SYNC_EXTENSION_PS {
					return Err(Error::UnsupportedConfig("sync extension"));
				}
				// psPresentFlag.
				if reader.read(1, Error::IncompleteConfig)? == 1 {
					config.profile = OBJECT_TYPE_PS;
					config.channel_count = 2;
				}
			}
		}
		Ok(())
	}

	/// Read the fields up to a channelConfiguration 0's program config element, which gives the
	/// channel count.
	fn read<T: Buf>(reader: &mut BitReader<T>) -> Result<(Self, Fields)> {
		let (object_type, core_rate, channel_config) = read_header(reader)?;
		let (core, sample_rate) = read_core(reader, object_type, core_rate)?;
		let (channel_count, extension) = match channel_config {
			0 => {
				let extension = read_general_audio(reader, core)?;
				(program_config(reader)?, Some(extension))
			}
			_ => (channel_count_from_config(channel_config)?, None),
		};
		let channel_count = if object_type == OBJECT_TYPE_PS {
			2
		} else {
			channel_count
		};

		let config = Self {
			profile: object_type,
			sample_rate,
			channel_count,
		};
		let fields = Fields {
			object_type,
			core,
			channel_config,
			extension,
		};
		Ok((config, fields))
	}

	/// Encode this configuration as an AudioSpecificConfig (ISO 14496-3 §1.6.2.1).
	///
	/// Standard sample rates produce 2 bytes; non-standard rates fall back to
	/// the 5-byte form with an explicit 24-bit frequency. SBR and PS are signaled explicitly
	/// over an AAC-LC core at half the output rate, mono under PS. A channel count that does
	/// not pick a channelConfiguration is refused rather than written as another layout.
	pub fn encode(&self) -> Result<Bytes> {
		let profile = self.profile;

		let mut out = BitWriter::default();
		// audioObjectType 32 and above escapes the 5-bit field with 31 and a 6-bit extension.
		if profile >= 32 {
			out.write(5, 31);
			out.write(6, u32::from(profile - 32));
		} else {
			out.write(5, profile.into());
		}
		if matches!(profile, OBJECT_TYPE_SBR | OBJECT_TYPE_PS) {
			let channel_count = if profile == OBJECT_TYPE_PS {
				1
			} else {
				self.channel_count
			};
			write_sample_rate(&mut out, self.sample_rate / 2);
			out.write(4, channel_config_from_count(channel_count)?.into());
			write_sample_rate(&mut out, self.sample_rate);
			out.write(5, OBJECT_TYPE_LC.into());
		} else {
			write_sample_rate(&mut out, self.sample_rate);
			out.write(4, channel_config_from_count(self.channel_count)?.into());
		}
		// GASpecificConfig: frameLengthFlag, dependsOnCoreCoder, and extensionFlag, all clear.
		out.write(3, 0);
		Ok(Bytes::from(out.bytes))
	}
}

/// What [`Config::read`] leaves for [`Config::parse_exact`] to finish with.
struct Fields {
	object_type: u8,
	/// The object type of the specific config: under explicit SBR or PS, their core's.
	core: u8,
	channel_config: u8,
	/// The GASpecificConfig's extensionFlag, when it was read for a program config element.
	extension: Option<bool>,
}

/// The longest AudioSpecificConfig [`Config::parse_exact`] accepts, in bits, summing each field's
/// maximum: an escaped object type, explicit rate, and channelConfiguration (43); explicit SBR or
/// PS (43); a GASpecificConfig's flags and core coder delay (17); a program config element with 15
/// front, side, back, and coupling elements, 3 LFE, 7 data elements, every mixdown, alignment, and
/// a 255-byte comment (2440); layerNr and the extension fields (23); `epConfig` (2); and a sync
/// extension with SBR and PS (63).
const CONFIG_MAX_BITS: usize = 43 + 43 + 17 + 2440 + 23 + 2 + 63;

/// The longest AudioSpecificConfig [`Config::parse_exact`] accepts, in bytes.
pub(crate) const CONFIG_MAX_LEN: usize = CONFIG_MAX_BITS.div_ceil(8);

/// The samples each frame of an AAC-LC core codes, 960 or 1024 by its frameLengthFlag, and the
/// rate it codes them at, which SBR may double on output. `None` for another core, or a config
/// that doesn't parse.
pub(crate) fn frame_clock(asc: &[u8]) -> Option<(u32, u32)> {
	// Refuses what the exact walk below doesn't check, such as a reserved channelConfiguration.
	Config::parse(&mut &asc[..]).ok()?;
	let mut asc = asc;
	let mut reader = BitReader::new(&mut asc);
	// The leading rate is the core's: explicit SBR and PS name their output rate after it.
	let (object_type, rate, _) = read_header(&mut reader).ok()?;
	if !matches!(object_type, OBJECT_TYPE_LC | OBJECT_TYPE_SBR | OBJECT_TYPE_PS) {
		return None;
	}
	if read_core(&mut reader, object_type, rate).ok()?.0 != OBJECT_TYPE_LC {
		return None;
	}
	// The GASpecificConfig's first field, ahead of any program config element.
	let samples = match reader.read(1, Error::IncompleteConfig).ok()? {
		0 => 1024,
		_ => 960,
	};
	Some((samples, rate))
}

/// Read an AudioSpecificConfig's leading fields: the audioObjectType, sample rate, and
/// channelConfiguration.
fn read_header<T: Buf>(reader: &mut BitReader<T>) -> Result<(u8, u32, u8)> {
	if reader.remaining().is_none_or(|remaining| remaining < 2) {
		return Err(Error::ConfigTooShort);
	}
	let object_type = read_object_type(reader)?;

	let sample_rate = read_sample_rate(reader)?;

	// channelConfiguration: 4 bits, immediately after the (possibly explicit) rate.
	let channel_config = reader.read(4, Error::IncompleteConfig)? as u8;
	Ok((object_type, sample_rate, channel_config))
}

/// Read the core audioObjectType and the output rate, which explicit SBR and PS name ahead of
/// their core. Any other object type is its own core at the leading `sample_rate`.
fn read_core<T: Buf>(reader: &mut BitReader<T>, object_type: u8, sample_rate: u32) -> Result<(u8, u32)> {
	if !matches!(object_type, OBJECT_TYPE_SBR | OBJECT_TYPE_PS) {
		return Ok((object_type, sample_rate));
	}
	let output_rate = read_sample_rate(reader)?;
	let core = read_object_type(reader)?;
	if core == 22 {
		// extensionChannelConfiguration, only for ER BSAC.
		reader.read(4, Error::IncompleteConfig)?;
	}
	Ok((core, output_rate))
}

/// Read a samplingFrequencyIndex, escaped to an explicit 24-bit rate when it reads 15.
fn read_sample_rate<T: Buf>(reader: &mut BitReader<T>) -> Result<u32> {
	let index = reader.read(4, Error::IncompleteConfig)? as u8;
	if index == 15 {
		return match reader.read(24, Error::ExplicitSampleRateTooShort)? {
			0 => Err(Error::UnsupportedConfig("an explicit sample rate of zero")),
			rate => Ok(rate),
		};
	}
	SAMPLE_RATES
		.get(index as usize)
		.copied()
		.ok_or(Error::UnsupportedSampleRateIndex(index))
}

/// Write a samplingFrequencyIndex, or the escape and the low 24 bits of a rate the table lacks.
fn write_sample_rate(out: &mut BitWriter, sample_rate: u32) {
	match SAMPLE_RATES.iter().position(|&rate| rate == sample_rate) {
		Some(index) => out.write(4, index as u32),
		None => {
			out.write(4, 15);
			out.write(24, sample_rate);
		}
	}
}

/// Read a GASpecificConfig up to the program config element that a channelConfiguration of 0
/// puts next, refusing a `core` object type whose specific config is something else. Returns its
/// extensionFlag.
fn read_general_audio<T: Buf>(reader: &mut BitReader<T>, core: u8) -> Result<bool> {
	if !GENERAL_AUDIO.contains(&core) {
		return Err(Error::ProgramConfigUnsupported(core));
	}

	// frameLengthFlag, dependsOnCoreCoder (then a 14-bit coreCoderDelay), and extensionFlag.
	reader.read(1, Error::IncompleteConfig)?;
	if reader.read(1, Error::IncompleteConfig)? == 1 {
		reader.read(14, Error::IncompleteConfig)?;
	}
	Ok(reader.read(1, Error::IncompleteConfig)? == 1)
}

/// How long one access unit of the AudioSpecificConfig `asc` plays: 1024 core samples, or 960 by
/// its frameLengthFlag (512 or 480 for low delay), at the core's rate, which SBR and PS double
/// along with the samples. `None` for an object type that codes frames of another length, or a
/// config that doesn't parse.
pub(crate) fn frame_duration(mut asc: &[u8]) -> Option<moq_net::Timestamp> {
	let mut reader = BitReader::new(&mut asc);
	let (object_type, core_rate, _) = read_header(&mut reader).ok()?;
	let (core, _) = read_core(&mut reader, object_type, core_rate).ok()?;
	// Main, LC, SSR, LTP, scalable, and their error-resilient forms, and ER AAC LD and ELD; the
	// GASpecificConfig or ELDSpecificConfig leads with frameLengthFlag.
	let (long, short) = match core {
		1..=4 | 6 | 17 | 19 | 20 => (1024, 960),
		23 | 39 => (512, 480),
		_ => return None,
	};
	let samples = match reader.read(1, Error::IncompleteConfig).ok()? {
		0 => long,
		_ => short,
	};
	moq_net::Timestamp::from_scale(samples, core_rate.into()).ok()
}

/// Whether the raw data block `block` leads with a program config element.
pub(crate) fn leads_with_program_config(block: &[u8]) -> bool {
	block.first().is_some_and(|&byte| u32::from(byte >> 5) == ID_PCE)
}

/// Build the AudioSpecificConfig for a stream that signals its fields per frame, as ADTS does.
///
/// A `channel_config` of 0 means a program config element leads `block`, the stream's first raw
/// data block; it moves into the config, so the config describes the channels on its own, and
/// `block` advances past it. Any other value leaves `block` untouched. An element placed anywhere
/// else is refused: reaching past the channel data needs a full Huffman decode.
pub(crate) fn in_band_config(profile: u8, sample_rate: u32, channel_config: u8, block: &mut &[u8]) -> Result<Bytes> {
	let mut out = BitWriter::default();
	out.write(5, u32::from(profile & 0x1F));
	write_sample_rate(&mut out, sample_rate);
	out.write(4, u32::from(channel_config));

	if channel_config == 0 {
		// GASpecificConfig: frameLengthFlag, dependsOnCoreCoder, and extensionFlag, all clear.
		out.write(3, 0);

		// The element ends byte aligned to the block, so the reader stops exactly past it.
		let mut reader = BitReader::new(block);
		if reader.read(3, Error::ProgramConfigMissing)? != ID_PCE {
			return Err(Error::ProgramConfigMissing);
		}
		reader.record = Some(out);
		program_config(&mut reader)?;
		out = reader.record.take().expect("recording set above");
	}

	Ok(Bytes::from(out.bytes))
}

/// The fields a stream that signals its config per frame, as ADTS does, carries in each header.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InBand {
	/// The core audioObjectType. Explicit SBR and PS name it under their own, and a decoder finds
	/// them again in band, as it would in a stream that never signaled them (implicit signaling).
	pub object_type: u8,
	/// The core's sample rate, which SBR doubles on output.
	pub sample_rate: u32,
	pub channel_config: u8,
	/// When `channel_config` is 0, the program config element framed to lead a raw data block:
	/// its element ID, then the element aligned to the block.
	pub program_config: Option<Bytes>,
}

/// Split an AudioSpecificConfig into what a stream that carries it per frame signals, as ADTS
/// does; the inverse of [`in_band_config`].
pub(crate) fn in_band(asc: &[u8]) -> Result<InBand> {
	let mut asc = asc;
	let mut reader = BitReader::new(&mut asc);
	let (object_type, sample_rate, channel_config) = read_header(&mut reader)?;
	let (core, _) = read_core(&mut reader, object_type, sample_rate)?;

	let program_config = match channel_config {
		0 => {
			read_general_audio(&mut reader, core)?;
			let mut out = BitWriter::default();
			out.write(3, ID_PCE);
			reader.record = Some(out);
			program_config(&mut reader)?;
			Some(Bytes::from(reader.record.take().expect("recording set above").bytes))
		}
		_ => None,
	};

	Ok(InBand {
		object_type: core,
		sample_rate,
		channel_config,
		program_config,
	})
}

/// The audioObjectTypes of AAC-LC, of SBR (HE-AAC), and of SBR with PS (HE-AACv2).
const OBJECT_TYPE_LC: u8 = 2;
const OBJECT_TYPE_SBR: u8 = 5;
const OBJECT_TYPE_PS: u8 = 29;

/// The raw data block element ID of a program config element (ISO 14496-3 Table 4.85).
const ID_PCE: u32 = 5;

/// The audioObjectTypes whose specific config is a GASpecificConfig (ISO 14496-3 §1.6.2.1), the
/// only ones where channelConfiguration 0 means a program config element follows.
const GENERAL_AUDIO: [u8; 12] = [1, 2, 3, 4, 6, 7, 17, 19, 20, 21, 22, 23];

/// The syncExtensionTypes that signal SBR, then PS, after the specific config.
const SYNC_EXTENSION_SBR: u32 = 0x2b7;
const SYNC_EXTENSION_PS: u32 = 0x548;

/// Read an audioObjectType: 5 bits, escaped to 6 more when it reads 31.
fn read_object_type<T: Buf>(reader: &mut BitReader<T>) -> Result<u8> {
	let object_type = reader.read(5, Error::ConfigTooShort)? as u8;
	if object_type == 31 {
		return Ok(32 + reader.read(6, Error::ExtendedConfigTooShort)? as u8);
	}
	Ok(object_type)
}

/// Walk a program_config_element (ISO 14496-3 Table 4.2) to the number of channels it outputs.
///
/// Its byte alignment is relative to where the reader started: the AudioSpecificConfig, or the
/// raw data block.
fn program_config<T: Buf>(reader: &mut BitReader<T>) -> Result<u32> {
	let mut read = |n| reader.read(n, Error::ProgramConfigTruncated);

	// element_instance_tag, object_type, sampling_frequency_index.
	read(10)?;
	let (front, side, back) = (read(4)?, read(4)?, read(4)?);
	let (lfe, assoc, cc) = (read(2)?, read(3)?, read(4)?);
	// Mono and stereo mixdowns each name an element; a matrix mixdown an index and a flag.
	for bits in [4, 4, 3] {
		if read(1)? == 1 {
			read(bits)?;
		}
	}

	let mut channels = lfe;
	for _ in 0..front + side + back {
		// A channel pair element carries two channels, a single channel element one.
		channels += 1 + read(1)?;
		read(4)?;
	}
	// Tags of the LFE and data elements, then each coupling channel element's switch flag and tag.
	for _ in 0..lfe + assoc {
		read(4)?;
	}
	for _ in 0..cc {
		read(5)?;
	}

	reader.align();
	let comment = reader.read(8, Error::ProgramConfigTruncated)?;
	for _ in 0..comment {
		reader.read(8, Error::ProgramConfigTruncated)?;
	}

	if channels == 0 {
		return Err(Error::ProgramConfigEmpty);
	}
	Ok(channels)
}

/// The 13 standard AAC sampling frequencies, indexed by samplingFrequencyIndex
/// (ISO 14496-3 Table 1.18). Index 15 is the escape for an explicit 24-bit rate.
const SAMPLE_RATES: [u32; 13] = [
	96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// MSB-first bit reader that pulls bytes from a [`Buf`] on demand, so the buffer advances only
/// past the bytes it reads.
///
/// AudioSpecificConfig is bit-packed: an explicit 24-bit sample rate pushes the
/// following channelConfiguration off byte boundaries, so the fields can't be
/// read a whole byte at a time.
struct BitReader<'a, T: Buf> {
	bits: bitstream_io::BitReader<bytes::buf::Reader<&'a mut T>, bitstream_io::BigEndian>,
	/// Every bit read is copied here when set, with alignment redone on the writer's own bytes.
	record: Option<BitWriter>,
	/// Bits read or skipped so far.
	position: usize,
}

impl<'a, T: Buf> BitReader<'a, T> {
	fn new(buf: &'a mut T) -> Self {
		Self {
			bits: bitstream_io::BitReader::new(buf.reader()),
			record: None,
			position: 0,
		}
	}

	/// Bits read or skipped so far.
	fn position(&self) -> usize {
		self.position
	}

	/// Bytes left in the buffer, `None` partway through one.
	fn remaining(&mut self) -> Option<usize> {
		Some(self.bits.reader()?.get_ref().remaining())
	}

	/// Skip to the next byte boundary.
	fn align(&mut self) {
		bitstream_io::BitRead::byte_align(&mut self.bits);
		self.position = self.position.next_multiple_of(8);
		if let Some(record) = &mut self.record {
			record.align();
		}
	}

	/// Read `n` bits (n <= 32) MSB-first, returning `short` if the buffer runs dry.
	fn read(&mut self, n: u8, short: Error) -> Result<u32> {
		let value = bitstream_io::BitRead::read_var(&mut self.bits, n.into()).map_err(|_| short)?;
		self.position += usize::from(n);
		if let Some(record) = &mut self.record {
			record.write(n, value);
		}
		Ok(value)
	}
}

/// MSB-first bit writer, the inverse of [`BitReader`].
#[derive(Default)]
struct BitWriter {
	bytes: Vec<u8>,
	/// Bits used in the last byte; 0 when the next write starts a new one.
	used: u8,
}

impl BitWriter {
	/// Write the low `n` bits (n <= 32) of `value`, MSB-first.
	fn write(&mut self, n: u8, value: u32) {
		for i in (0..n).rev() {
			if self.used == 0 {
				self.bytes.push(0);
			}
			let bit = ((value >> i) & 1) as u8;
			*self.bytes.last_mut().expect("pushed above") |= bit << (7 - self.used);
			self.used = (self.used + 1) % 8;
		}
	}

	/// Pad the last byte with zeros.
	fn align(&mut self) {
		self.used = 0;
	}
}

/// Map an AAC `channel_config` (ISO 14496-3 Table 1.19) to its channel count, for every value but
/// 0, which a program config element describes instead. Configs 1..=6 are identity. 7, 12, and 14
/// are 8 channels (7.1 with wide fronts, rear surrounds, or front heights), 11 is 6.1, and 13 is
/// 22.2. The rest are reserved.
fn channel_count_from_config(channel_config: u8) -> Result<u32> {
	match channel_config {
		1..=6 => Ok(channel_config as u32),
		7 | 12 | 14 => Ok(8),
		11 => Ok(7),
		13 => Ok(24),
		_ => Err(Error::ReservedChannelConfig(channel_config)),
	}
}

/// Inverse of [`channel_count_from_config`] for the configurations a bare count names.
///
/// Counts 1 through 6 are that configuration. Eight channels are configuration 7, the
/// 7.1 layout, so a configuration 12 or 14 source keeps its layout only through its
/// verbatim AudioSpecificConfig. Any other count is refused rather than guessing speaker
/// positions, including 7 and 24, which configurations 11 and 13 name alongside program
/// config element layouts.
fn channel_config_from_count(channel_count: u32) -> Result<u8> {
	match channel_count {
		1..=6 => Ok(channel_count as u8),
		8 => Ok(7),
		_ => Err(Error::UnsupportedChannelCount(channel_count)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_standard_2_byte_config() {
		// AAC-LC (profile=2), 44100 Hz (freq_index=4), stereo (channels=2).
		// b0 = 0x12 (00010 0100b → object_type=2, freq_index high 3 bits=010)
		// b1 = 0x10 (0001 0000b → freq_index low bit=0, channel_config=2, padding=000)
		let buf = vec![0x12, 0x10];
		let cfg = Config::parse(&mut buf.as_slice()).unwrap();
		assert_eq!(cfg.profile, 2);
		assert_eq!(cfg.sample_rate, 44100);
		assert_eq!(cfg.channel_count, 2);
	}

	#[test]
	fn frame_clock_reads_an_aac_lc_cores_frame_length() {
		// frameLengthFlag lands mid-byte after an explicit 44101 Hz rate.
		assert_eq!(frame_clock(&[0x17, 0x80, 0x56, 0x22, 0x94]), Some((960, 44_101)));
		// AAC Main, alone and as an explicit SBR core, codes other frames.
		assert_eq!(frame_clock(&[0x09, 0x90]), None);
		assert_eq!(frame_clock(&[0x2b, 0x11, 0x84, 0x00]), None);
	}

	/// An explicit rate of zero, escape index 15 then 24 zero bits, describes no audio.
	#[test]
	fn explicit_zero_sample_rate_is_refused() {
		assert!(Config::parse(&mut [0x17u8, 0x80, 0x00, 0x00, 0x10].as_slice()).is_err());
	}

	#[test]
	fn round_trip_explicit_sample_rate() {
		// A non-standard rate (no freq_index) forces the explicit 24-bit form, where
		// channelConfiguration lands mid-byte after the rate. A byte-aligned parser
		// misreads both fields; the bit reader round-trips them.
		let cfg = Config {
			profile: 2,
			sample_rate: 44_056, // not in the standard table
			channel_count: 2,
		};
		let encoded = cfg.encode().unwrap();
		assert_eq!(encoded.len(), 5, "explicit-rate config is 5 bytes");

		let parsed = Config::parse(&mut encoded.as_ref()).unwrap();
		assert_eq!(parsed.profile, 2);
		assert_eq!(parsed.sample_rate, 44_056);
		assert_eq!(parsed.channel_count, 2);
	}

	#[test]
	fn parses_extended_object_type() {
		// audioObjectType 31 escapes to a 6-bit extended type. Bytes encode
		// AOT=31, ext=4 (-> object_type 36), freq_index=3 (48000), channel_config=2,
		// which straddle byte boundaries: 11111 000100 0011 0010 + padding.
		let buf: [u8; 3] = [0xF8, 0x86, 0x40];
		let cfg = Config::parse(&mut buf.as_slice()).unwrap();
		assert_eq!(cfg.profile, 36);
		assert_eq!(cfg.sample_rate, 48_000);
		assert_eq!(cfg.channel_count, 2);
		let encoded = cfg.encode().unwrap();
		assert_eq!(Config::parse(&mut encoded.as_ref()).unwrap().profile, 36);
	}

	#[test]
	fn round_trip_5_1_channels() {
		// 5.1 surround: config=6, 6 channels.
		let cfg = Config {
			profile: 2,
			sample_rate: 48000,
			channel_count: 6,
		};
		let encoded = cfg.encode().unwrap();
		let parsed = Config::parse(&mut encoded.as_ref()).unwrap();
		assert_eq!(parsed.channel_count, 6);
	}

	#[test]
	fn round_trip_7_1_channels() {
		// 7.1 surround: config=7, but 8 channels.
		let cfg = Config {
			profile: 2,
			sample_rate: 48000,
			channel_count: 8,
		};
		let encoded = cfg.encode().unwrap();
		let parsed = Config::parse(&mut encoded.as_ref()).unwrap();
		assert_eq!(parsed.channel_count, 8, "7.1 surround should round-trip as 8 channels");
	}

	/// The AudioSpecificConfig ffmpeg 9.0.1 writes for quad (`-af pan=quad|...`, native `aac`
	/// encoder, `.m4a`): channelConfiguration 0 and a program config element with two channel
	/// pair elements, front and back, then a "Lavc63.1.101" comment and an SBR sync extension.
	const FFMPEG_QUAD_ASC: [u8; 24] = [
		0x11, 0x80, 0x04, 0xC4, 0x04, 0x00, 0x21, 0x10, 0x0C, 0x4C, 0x61, 0x76, 0x63, 0x36, 0x33, 0x2E, 0x31, 0x2E,
		0x31, 0x30, 0x31, 0x56, 0xE5, 0x00,
	];

	/// Write a program config element with `front`, `side`, and `back` elements (true for a
	/// channel pair) and `lfe` LFE elements, starting at the writer's position.
	fn write_pce(out: &mut BitWriter, front: &[bool], side: &[bool], back: &[bool], lfe: u32) {
		// element_instance_tag, object_type (LC), sampling_frequency_index (48 kHz).
		out.write(4, 0);
		out.write(2, 1);
		out.write(4, 3);
		out.write(4, front.len() as u32);
		out.write(4, side.len() as u32);
		out.write(4, back.len() as u32);
		out.write(2, lfe);
		// No data or coupling elements, and no mixdowns.
		out.write(3, 0);
		out.write(4, 0);
		out.write(3, 0);
		for (tag, &cpe) in front.iter().chain(side).chain(back).enumerate() {
			out.write(1, cpe.into());
			out.write(4, tag as u32);
		}
		for tag in 0..lfe {
			out.write(4, tag);
		}
		out.align();
		// A one-byte comment.
		out.write(8, 1);
		out.write(8, b'x'.into());
	}

	/// An AudioSpecificConfig with channelConfiguration 0 around [`write_pce`]'s element.
	fn pce_asc(object_type: u8, front: &[bool], side: &[bool], back: &[bool], lfe: u32) -> Vec<u8> {
		let mut out = BitWriter::default();
		out.write(5, object_type.into());
		out.write(4, 3);
		out.write(4, 0);
		out.write(3, 0);
		write_pce(&mut out, front, side, back, lfe);
		out.bytes
	}

	#[test]
	fn parses_ffmpeg_program_config_element() {
		let cfg = Config::parse(&mut FFMPEG_QUAD_ASC.as_slice()).unwrap();
		assert_eq!(cfg.profile, 2);
		assert_eq!(cfg.sample_rate, 48_000);
		assert_eq!(cfg.channel_count, 4, "two channel pair elements");
	}

	#[test]
	fn parses_program_config_element_counts() {
		// 5.1: a single and a pair in front, a pair in back, and an LFE.
		let asc = pce_asc(2, &[false, true], &[], &[true], 1);
		assert_eq!(Config::parse(&mut asc.as_slice()).unwrap().channel_count, 6);

		// Side elements count too: 3/2/2 with no LFE.
		let asc = pce_asc(2, &[false, true], &[true], &[true], 0);
		assert_eq!(Config::parse(&mut asc.as_slice()).unwrap().channel_count, 7);
	}

	/// audioObjectType 5 (SBR), 24 kHz core, channelConfiguration 0, a 48 kHz extension rate,
	/// then the core type (LC) whose GASpecificConfig carries a front and back pair.
	fn sbr_pce_asc() -> Vec<u8> {
		let mut out = BitWriter::default();
		out.write(5, 5);
		out.write(4, 6);
		out.write(4, 0);
		out.write(4, 3);
		out.write(5, 2);
		out.write(3, 0);
		write_pce(&mut out, &[true], &[], &[true], 0);
		out.bytes
	}

	#[test]
	fn parses_program_config_element_behind_explicit_sbr() {
		let cfg = Config::parse(&mut sbr_pce_asc().as_slice()).unwrap();
		assert_eq!(cfg.profile, 5);
		assert_eq!(cfg.sample_rate, 48_000, "the extension rate");
		assert_eq!(cfg.channel_count, 4);
	}

	/// GStreamer 1.28 `fdkaacenc` at 48 kHz stereo: HE-AAC is SBR over a 24 kHz stereo LC core, and
	/// HE-AACv2 is PS over a mono one.
	const FDKAAC_HE_AAC: [u8; 4] = [0x2B, 0x11, 0x88, 0x00];
	const FDKAAC_HE_AAC_V2: [u8; 4] = [0xEB, 0x09, 0x88, 0x00];

	#[test]
	fn frame_duration_counts_core_samples_at_the_core_rate() {
		let micros = |asc: &[u8]| frame_duration(asc).map(|d| std::time::Duration::try_from(d).unwrap().as_micros());
		// AAC-LC at 44.1 kHz: 1024 samples.
		assert_eq!(micros(&[0x12, 0x10]), Some(23_219));
		// SBR and PS over a 24 kHz core: 2048 samples at 48 kHz.
		assert_eq!(micros(&FDKAAC_HE_AAC), Some(42_666));
		assert_eq!(micros(&FDKAAC_HE_AAC_V2), Some(42_666));
		// The same SBR config with frameLengthFlag set: 960 core samples.
		assert_eq!(micros(&[0x2B, 0x11, 0x8A, 0x00]), Some(40_000));
		// ER AAC LD at 48 kHz: 512 samples, or 480 with frameLengthFlag set.
		assert_eq!(micros(&[0xB9, 0x90, 0x00]), Some(10_666));
		assert_eq!(micros(&[0xB9, 0x94, 0x00]), Some(10_000));
		// ER AAC LC at 48 kHz: 1024 samples.
		assert_eq!(micros(&[0x89, 0x91, 0x00]), Some(21_333));
		// ER BSAC codes frames of another length.
		assert_eq!(micros(&[0xB0, 0x90, 0x00]), None);
	}

	#[test]
	fn explicit_sbr_and_ps_parse_as_their_output() {
		for (asc, profile) in [(FDKAAC_HE_AAC, 5), (FDKAAC_HE_AAC_V2, 29)] {
			let cfg = Config::parse(&mut asc.as_slice()).unwrap();
			assert_eq!(cfg.profile, profile);
			assert_eq!(cfg.sample_rate, 48_000, "the output rate, not the 24 kHz core");
			assert_eq!(cfg.channel_count, 2, "stereo, including over a mono PS core");
			assert_eq!(cfg.encode().unwrap(), asc.as_slice(), "encode writes the core back");
		}

		// A config naming SBR or PS but stopping before its extension rate has no output to name.
		for truncated in [[0x2A, 0x10], [0xEA, 0x08]] {
			assert!(matches!(
				Config::parse(&mut truncated.as_slice()),
				Err(Error::IncompleteConfig)
			));
		}
	}

	#[test]
	fn refuses_bad_program_config_elements() {
		let asc = pce_asc(2, &[], &[], &[], 0);
		assert!(matches!(
			Config::parse(&mut asc.as_slice()),
			Err(Error::ProgramConfigEmpty)
		));

		let asc = pce_asc(2, &[true], &[], &[], 0);
		assert!(matches!(
			Config::parse(&mut &asc[..asc.len() - 1]),
			Err(Error::ProgramConfigTruncated)
		));

		// ALS (36) describes its channels in its own specific config, not a PCE.
		let mut out = BitWriter::default();
		out.write(5, 31);
		out.write(6, 4);
		out.write(4, 3);
		out.write(4, 0);
		out.write(8, 0);
		assert!(matches!(
			Config::parse(&mut out.bytes.as_slice()),
			Err(Error::ProgramConfigUnsupported(36))
		));
	}

	#[test]
	fn channel_config_dispositions() {
		let expected = [1, 2, 3, 4, 5, 6, 8];
		for (config, count) in (1..=7).zip(expected) {
			let asc = [0x11, 0x80 | (config << 3)];
			assert_eq!(Config::parse(&mut asc.as_slice()).unwrap().channel_count, count);
		}

		for (config, count) in [(11, 7), (12, 8), (13, 24), (14, 8)] {
			let asc = [0x11, 0x80 | (config << 3)];
			assert_eq!(Config::parse(&mut asc.as_slice()).unwrap().channel_count, count);
		}

		for config in [8, 9, 10, 15] {
			let asc = [0x11, 0x80 | (config << 3)];
			assert!(matches!(
				Config::parse(&mut asc.as_slice()),
				Err(Error::ReservedChannelConfig(c)) if c == config
			));
		}
	}

	#[test]
	fn in_band_config_moves_the_program_config_element() {
		// A raw data block leading with ID_PCE, which puts the element 3 bits off the byte grid
		// the AudioSpecificConfig puts it on, so the copy has to redo the alignment.
		let mut block = BitWriter::default();
		block.write(3, ID_PCE);
		write_pce(&mut block, &[false, true], &[], &[true], 1);
		let pce = block.bytes.clone();
		// The channel elements that follow are never read.
		block.write(8, 0xFF);

		let mut rest = block.bytes.as_slice();
		let asc = in_band_config(2, 48_000, 0, &mut rest).unwrap();
		assert_eq!(asc, pce_asc(2, &[false, true], &[], &[true], 1));
		assert_eq!(Config::parse(&mut asc.as_ref()).unwrap().channel_count, 6);
		assert_eq!(rest, [0xFF], "the element moves out of the block");

		// And back: the element leads the block again, byte for byte.
		let in_band = in_band(&asc).unwrap();
		assert_eq!(in_band.channel_config, 0);
		assert_eq!(in_band.program_config, Some(Bytes::from(pce)));
	}

	#[test]
	fn in_band_of_ffmpeg_program_config_element() {
		// Round trip ffmpeg's own element through a raw data block and back into a config. The
		// trailing SBR sync extension is not part of the element, so it drops.
		let in_band = in_band(&FFMPEG_QUAD_ASC).unwrap();
		assert_eq!(in_band.channel_config, 0);
		let pce = in_band.program_config.unwrap();
		let mut block = pce.as_ref();
		let asc = in_band_config(2, 48_000, 0, &mut block).unwrap();
		assert!(block.is_empty(), "the element is all that was framed");
		assert_eq!(asc, FFMPEG_QUAD_ASC[..FFMPEG_QUAD_ASC.len() - 3]);
	}

	#[test]
	fn in_band_without_a_program_config_element() {
		let stereo = in_band(&[0x11, 0x90]).unwrap();
		assert_eq!((stereo.channel_config, stereo.program_config), (2, None));
		assert_eq!(in_band(&[0x11, 0xE0]).unwrap().channel_config, 12);
	}

	#[test]
	fn in_band_of_explicit_sbr_is_its_lc_core() {
		for (asc, channel_config) in [(FDKAAC_HE_AAC, 2), (FDKAAC_HE_AAC_V2, 1)] {
			let expected = InBand {
				object_type: 2,
				sample_rate: 24_000,
				channel_config,
				program_config: None,
			};
			assert_eq!(in_band(&asc).unwrap(), expected);
		}

		// A config naming SBR but stopping before its core has no core to name.
		assert!(matches!(in_band(&[0x2A, 0x10]), Err(Error::IncompleteConfig)));
	}

	#[test]
	fn in_band_of_explicit_sbr_keeps_its_program_config_element() {
		let in_band = in_band(&sbr_pce_asc()).unwrap();
		assert_eq!(in_band.object_type, 2);
		assert_eq!(in_band.sample_rate, 24_000);
		assert_eq!(in_band.channel_config, 0);
		let pce = in_band.program_config.expect("a program config element");
		let mut block = pce.as_ref();
		let asc = in_band_config(2, 24_000, 0, &mut block).unwrap();
		assert_eq!(Config::parse(&mut asc.as_ref()).unwrap().channel_count, 4);
	}

	#[test]
	fn in_band_config_refuses_a_block_without_a_leading_pce() {
		// ID_CPE first: any element past the channel data is out of reach.
		assert!(matches!(
			in_band_config(2, 48_000, 0, &mut [0x20, 0x00].as_slice()),
			Err(Error::ProgramConfigMissing)
		));
		assert!(matches!(
			in_band_config(2, 48_000, 0, &mut [].as_slice()),
			Err(Error::ProgramConfigMissing)
		));
	}

	#[test]
	fn in_band_config_matches_encode() {
		// Without a PCE the block is unread and the config is the plain two-byte form.
		let asc = in_band_config(2, 44_100, 2, &mut [].as_slice()).unwrap();
		let encoded = Config {
			profile: 2,
			sample_rate: 44_100,
			channel_count: 2,
		}
		.encode()
		.unwrap();
		assert_eq!(asc, encoded);
	}

	#[test]
	fn encode_names_only_channel_configurations() {
		// 48 kHz AAC-LC. Frequency index 3's low bit sits in the second byte, then the
		// channelConfiguration, so that byte is 0x80 plus the configuration shifted by 3.
		for count in 1..=8 {
			let encoded = Config {
				profile: 2,
				sample_rate: 48_000,
				channel_count: count,
			}
			.encode();
			let config = match count {
				1..=6 => count as u8,
				8 => 7,
				_ => {
					assert!(matches!(encoded, Err(Error::UnsupportedChannelCount(got)) if got == count));
					continue;
				}
			};
			let encoded = encoded.unwrap();
			assert_eq!(encoded.as_ref(), &[0x11, 0x80 | (config << 3)], "{count} channels");
			assert_eq!(Config::parse(&mut encoded.as_ref()).unwrap().channel_count, count);
		}

		// One past the configurations a count names, plus zero and 22.2 (configuration 13).
		for count in [0, 9, 24] {
			assert!(matches!(
				Config {
					profile: 2,
					sample_rate: 48_000,
					channel_count: count,
				}
				.encode(),
				Err(Error::UnsupportedChannelCount(got)) if got == count
			));
		}
	}

	#[test]
	fn catalog_synthesis_refuses_an_unnameable_count() {
		let err = hang::catalog::AudioConfig::try_from(Config {
			profile: 2,
			sample_rate: 48_000,
			channel_count: 7,
		})
		.unwrap_err();
		assert!(matches!(err, Error::UnsupportedChannelCount(7)));
	}

	#[test]
	fn verbatim_config_keeps_a_program_config_element() {
		// Encode refuses seven channels. Import keeps the element instead of re-encoding.
		let asc = pce_asc(2, &[false, true], &[true], &[true], 0);
		let audio = config(&asc).unwrap();
		assert_eq!(audio.channel_count, 7);
		assert_eq!(audio.description.as_deref(), Some(asc.as_slice()));
	}

	/// AAC-LC at 48 kHz stereo with a GASpecificConfig whose flags are all clear.
	fn lc_writer() -> BitWriter {
		let mut out = BitWriter::default();
		out.write(5, 2);
		out.write(4, 3);
		out.write(4, 2);
		out.write(3, 0);
		out
	}

	/// [`lc_writer`]'s config, then a sync extension signaling SBR at 48 kHz, and PS when `ps`.
	fn sync_extension_asc(ps: bool) -> Vec<u8> {
		let mut out = lc_writer();
		out.write(11, SYNC_EXTENSION_SBR);
		out.write(5, OBJECT_TYPE_SBR.into());
		out.write(1, 1);
		out.write(4, 3);
		if ps {
			out.write(11, SYNC_EXTENSION_PS);
			out.write(1, 1);
		}
		out.bytes
	}

	/// The largest config `parse_exact` reads: explicit rates, a coded core delay, a program config
	/// element with every element and a 255-byte comment, and a sync extension with SBR and PS.
	fn largest_asc() -> Vec<u8> {
		let mut out = BitWriter::default();
		out.write(5, 2);
		out.write(4, 15);
		out.write(24, 44_056);
		out.write(4, 0);
		// frameLengthFlag, dependsOnCoreCoder with its coreCoderDelay, and extensionFlag.
		out.write(1, 0);
		out.write(1, 1);
		out.write(14, 0);
		out.write(1, 1);
		// The program config element: tag, object type, rate, then the element counts.
		out.write(10, 0);
		for (bits, count) in [(4, 15), (4, 15), (4, 15), (2, 3), (3, 7), (4, 15)] {
			out.write(bits, count);
		}
		// Every mixdown, then each element's tag.
		for bits in [4, 4, 3] {
			out.write(1, 1);
			out.write(bits, 0);
		}
		for _ in 0..45 + 15 {
			out.write(5, 0b10000);
		}
		for _ in 0..3 + 7 {
			out.write(4, 0);
		}
		out.align();
		out.write(8, 255);
		for _ in 0..255 {
			out.write(8, b'x'.into());
		}
		// extensionFlag3.
		out.write(1, 0);
		out.write(11, SYNC_EXTENSION_SBR);
		out.write(5, OBJECT_TYPE_SBR.into());
		out.write(1, 1);
		out.write(4, 15);
		out.write(24, 88_112);
		out.write(11, SYNC_EXTENSION_PS);
		out.write(1, 1);
		out.bytes
	}

	/// A backward-compatible sync extension names what an SBR or PS decoder plays: a 24 kHz
	/// mono core plays at 48 kHz, and in stereo under PS, as hierarchical signaling would say.
	#[test]
	fn a_sync_extension_reports_the_decoded_output() {
		for (ps, expected) in [(false, (5, 48_000, 1)), (true, (29, 48_000, 2))] {
			let mut out = BitWriter::default();
			out.write(5, 2);
			out.write(4, 6);
			out.write(4, 1);
			out.write(3, 0);
			out.write(11, SYNC_EXTENSION_SBR);
			out.write(5, OBJECT_TYPE_SBR.into());
			out.write(1, 1);
			out.write(4, 3);
			if ps {
				out.write(11, SYNC_EXTENSION_PS);
				out.write(1, 1);
			}
			for config in [
				Config::parse(&mut out.bytes.as_slice()).unwrap(),
				Config::parse_exact(&out.bytes).unwrap(),
			] {
				assert_eq!(
					(config.profile, config.sample_rate, config.channel_count),
					expected,
					"ps={ps}"
				);
			}
		}
	}

	/// SBR a sync extension names holds when the bits after it are not the PS sync extension:
	/// padding there fails `parse_exact`, but `parse` still reports the SBR output.
	#[test]
	fn sbr_survives_an_unknown_field_after_it() {
		let asc = [0x12, 0x10, 0x56, 0xE5, 0x98, 0x00, 0x00];
		let config = Config::parse(&mut asc.as_slice()).unwrap();
		assert_eq!(
			(config.profile, config.sample_rate, config.channel_count),
			(5, 48_000, 2)
		);
		assert!(Config::parse_exact(&asc).is_err());
	}

	#[test]
	fn parse_exact_reads_every_field() {
		// ER AAC-LD with an epConfig of 0.
		let mut ld = BitWriter::default();
		ld.write(5, 23);
		ld.write(4, 3);
		ld.write(4, 1);
		ld.write(3, 0);
		ld.write(2, 0);
		let largest = largest_asc();
		assert!(largest.len() <= CONFIG_MAX_LEN, "{} > {CONFIG_MAX_LEN}", largest.len());
		for asc in [
			vec![0x12, 0x10],
			// ffmpeg's native encoder signals SBR absent in a sync extension.
			vec![0x11, 0x90, 0x56, 0xE5, 0x00],
			FFMPEG_QUAD_ASC.to_vec(),
			FDKAAC_HE_AAC.to_vec(),
			FDKAAC_HE_AAC_V2.to_vec(),
			sbr_pce_asc(),
			sync_extension_asc(false),
			sync_extension_asc(true),
			ld.bytes,
			largest,
		] {
			let exact = Config::parse_exact(&asc).unwrap_or_else(|err| panic!("{asc:02x?}: {err}"));
			let parsed = Config::parse(&mut asc.as_slice()).unwrap();
			assert_eq!(
				(exact.profile, exact.sample_rate, exact.channel_count),
				(parsed.profile, parsed.sample_rate, parsed.channel_count)
			);
		}
	}

	#[test]
	fn parse_exact_refuses_what_it_does_not_read() {
		let mut unknown_sync = lc_writer();
		unknown_sync.write(11, 0x123);
		unknown_sync.write(5, 0);
		let mut unknown_extension = lc_writer();
		unknown_extension.write(11, SYNC_EXTENSION_SBR);
		unknown_extension.write(5, 2);
		let mut extension3 = BitWriter::default();
		extension3.write(5, 2);
		extension3.write(4, 3);
		extension3.write(4, 2);
		extension3.write(3, 0b001);
		extension3.write(1, 1);
		let mut protected = BitWriter::default();
		protected.write(5, 23);
		protected.write(4, 3);
		protected.write(4, 1);
		protected.write(3, 0);
		protected.write(2, 2);
		protected.write(8, 0);
		for asc in [
			unknown_sync.bytes,
			unknown_extension.bytes,
			extension3.bytes,
			protected.bytes,
			// ALS, whose specific config is not read.
			vec![0xF8, 0x86, 0x40],
		] {
			assert!(
				matches!(Config::parse_exact(&asc), Err(Error::UnsupportedConfig(_))),
				"{asc:02x?}"
			);
		}

		for asc in [
			vec![0x12, 0x10, 0x00],
			vec![0x11, 0x90, 0x56, 0xE5, 0x00, 0x00],
			[sync_extension_asc(true), vec![0]].concat(),
		] {
			assert!(
				matches!(Config::parse_exact(&asc), Err(Error::TrailingBytes(1))),
				"{asc:02x?}"
			);
		}
		assert!(Config::parse_exact(&[0x12]).is_err());
	}
}
