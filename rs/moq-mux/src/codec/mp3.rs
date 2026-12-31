//! MP3 (MPEG-1/2/2.5 Audio Layer III).
//!
//! Audio carried verbatim: each frame is published whole. The header is parsed
//! only for the catalog config (sample rate, channels); the audio is never
//! decoded and there is no out-of-band configuration record. [`Import`] publishes
//! raw MP3 frames to a moq broadcast.

use crate::catalog::hang::CatalogExt;
use crate::container::Frame;
use crate::import::track::Written;
use moq_net::Timestamp;

/// MP3 parsing errors.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The buffer was shorter than the 4-byte MPEG audio frame header.
	#[error("MP3 frame header must be at least 4 bytes")]
	HeaderTooShort,

	/// The 11-bit frame sync (`0xFFE`) was missing.
	#[error("missing MP3 frame sync")]
	MissingSync,

	/// The MPEG version field was the reserved value `01`.
	#[error("reserved MPEG version")]
	ReservedVersion,

	/// The layer field was not Layer III, so this is not an MP3 frame (Layer I/II
	/// are MP1/MP2, the reserved value is invalid).
	#[error("not an MPEG Layer III (MP3) frame")]
	NotLayer3,

	/// The sample-rate index was the reserved value `11`.
	#[error("reserved MP3 sample rate")]
	ReservedSampleRate,
}

/// A result using this module's error type.
pub type Result<T> = std::result::Result<T, Error>;

/// Typed MP3 configuration parsed from an MPEG audio frame header.
pub struct Config {
	/// Sampling frequency in Hz.
	pub sample_rate: u32,
	/// Channel count (1 for the mono channel mode, 2 otherwise).
	pub channel_count: u32,
}

impl Config {
	/// Parse the catalog config from the start of an MPEG Layer III frame.
	///
	/// Reads the 4-byte frame header (ISO/IEC 11172-3 §2.4.1.2): verifies the
	/// frame sync and that the layer is III, then derives the sample rate from
	/// the version + sample-rate index and the channel count from the channel
	/// mode. The buffer is not advanced; the frame is published whole.
	pub fn parse(data: &[u8]) -> Result<Self> {
		if data.len() < 4 {
			return Err(Error::HeaderTooShort);
		}

		// 11-bit frame sync: all of byte 0 plus the top 3 bits of byte 1.
		if data[0] != 0xFF || (data[1] & 0xE0) != 0xE0 {
			return Err(Error::MissingSync);
		}

		let version = (data[1] >> 3) & 0x03;
		let layer = (data[1] >> 1) & 0x03;
		// Layer is encoded inverted: 0b01 == Layer III.
		if layer != 0b01 {
			return Err(Error::NotLayer3);
		}

		let sr_index = ((data[2] >> 2) & 0x03) as usize;
		if sr_index == 0b11 {
			return Err(Error::ReservedSampleRate);
		}

		let sample_rate = match version {
			0b11 => [44100, 48000, 32000][sr_index], // MPEG-1
			0b10 => [22050, 24000, 16000][sr_index], // MPEG-2
			0b00 => [11025, 12000, 8000][sr_index],  // MPEG-2.5
			_ => return Err(Error::ReservedVersion),
		};

		// Channel mode 0b11 is single channel (mono); the rest are two-channel.
		let channel_count = if (data[3] >> 6) & 0x03 == 0b11 { 1 } else { 2 };

		Ok(Self {
			sample_rate,
			channel_count,
		})
	}
}

/// How long the MPEG Layer III frame at the start of `data` plays, from its header: 1152 samples
/// for MPEG-1, half that for MPEG-2 and 2.5. `None` when the header doesn't parse.
pub(crate) fn duration(data: &[u8]) -> Option<Timestamp> {
	let config = Config::parse(data).ok()?;
	let samples = if (data[1] >> 3) & 0x03 == 0b11 { 1152 } else { 576 };
	Timestamp::from_scale(samples, config.sample_rate.into()).ok()
}

/// The length of the MPEG Layer III frame at the start of `data`, header included, from its
/// header (ISO 11172-3 2.4.3.1, 13818-3 2.4.2.3). `None` when the header doesn't parse or names a
/// free-format or invalid bitrate.
pub(crate) fn frame_len(data: &[u8]) -> Option<usize> {
	const MPEG1: [u32; 16] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0];
	const MPEG2: [u32; 16] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];
	let config = Config::parse(data).ok()?;
	let mpeg1 = (data[1] >> 3) & 0x03 == 0b11;
	let (table, slots) = match mpeg1 {
		true => (MPEG1, 144),
		false => (MPEG2, 72),
	};
	let kbps = table[usize::from(data[2] >> 4)];
	if kbps == 0 {
		return None;
	}
	let padding = usize::from((data[2] >> 1) & 0x01);
	Some((slots * kbps * 1000 / config.sample_rate) as usize + padding)
}

/// MP3 importer.
///
/// Publishes raw MP3 frames to a single moq track. Build it with [`new`](Self::new),
/// passing the track producer and the [`catalog::Reserved`](crate::catalog::Reserved)
/// it reserves its rendition from.
///
/// Every MP3 frame is independently decodable, so [`decode`](Self::decode) marks only the first
/// frame of each group a keyframe (the rest extend it): frames accumulate into the current group
/// until the caller [`cut`](Self::cut)s. The
/// [`import::Track`](crate::import::Track) facade cuts once a group holds 100 ms. MP3 carries its
/// config in band, so the rendition has no out-of-band description.
pub struct Import {
	track: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::AudioConfig>,
}

impl Import {
	/// Publish on an existing track producer with a resolved catalog config.
	///
	/// Build one from a frame header with [`config`], or from an out-of-band [`Config`] via `into()`.
	/// The rendition publishes immediately.
	pub fn new<E: CatalogExt>(
		track: moq_net::track::Producer,
		reserved: crate::catalog::Reserved<E>,
		config: hang::catalog::AudioConfig,
	) -> crate::Result<Self> {
		tracing::debug!(name = ?track.name(), ?config, "starting track");
		// The caller's config names the container; the writer is built from that same value so the
		// wire cannot disagree with what the rendition advertises.
		let wire = crate::catalog::hang::Wire::try_from(&config)?;
		// Build the writer before advertising the rendition: it is fallible (enrolling the track in
		// the broadcast timeline can collide), and a rendition published for a track we then fail to
		// produce would be advertised to consumers but never served.
		let track = reserved.audio(track, wire, config)?;
		Ok(Self { track })
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}

	pub(crate) fn name(&self) -> &str {
		self.track.name()
	}

	/// Finish the track, flushing the current group.
	///
	/// Returns a [`Hold`](crate::Hold) for a track the catalog does not retain, such as one with no
	/// known end: dropping it releases the track. `None` means the catalog's history keeps the track
	/// until its cutoff, or no rendition was published.
	///
	/// A finish that fails drops the track instead, so it can't be retried.
	pub fn finish(self) -> crate::Result<Option<crate::Hold>> {
		self.finish_at(None)
	}

	/// [`finish`](Self::finish), declaring where the media ends when the source knows.
	///
	/// See [`container::Producer::finish_at`](crate::container::Producer::finish_at) for which `end` is refused.
	pub fn finish_at(self, end: Option<moq_net::Timestamp>) -> crate::Result<Option<crate::Hold>> {
		self.track.finish_at(end).map(|finished| finished.hold)
	}

	/// Close the current group at `end`, or without declaring an end when none is known, so the
	/// producer doesn't extrapolate one from the gap before the last frame.
	pub(crate) fn close(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		match end {
			Some(end) => self.track.cut(Some(end)),
			None => self.track.cut_unended(),
		}
	}

	/// Cut the current group at `end` without finishing the track.
	pub fn cut(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.track.cut(end)?;
		Ok(())
	}

	/// Mark a timeline break and restart measurement without lowering advertised values.
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		self.track.discontinuity()
	}

	/// Publish one MP3 frame, stamping `pts` or a wall clock when absent.
	///
	/// MP3 is independently decodable, so the frame is marked a keyframe only when it starts a group
	/// (see [`Producer::needs_keyframe`](crate::container::Producer::needs_keyframe)); otherwise it
	/// extends the current group. The caller bounds groups via [`cut`](Self::cut).
	pub fn decode<B: moq_net::IntoBytes>(&mut self, frame: B, pts: Option<Timestamp>) -> crate::Result<()> {
		self.write(frame.into_bytes(), pts).map(|_| ())
	}

	/// [`decode`](Self::decode), returning the frame's timestamp and how long it plays, if known.
	pub(crate) fn write(&mut self, payload: bytes::Bytes, pts: Option<Timestamp>) -> crate::Result<Written> {
		let timestamp = self.track.timestamp(pts)?;
		// Only the first frame of each group is a keyframe, so the group spans until the caller cuts
		// instead of opening one group (one QUIC stream) per packet.
		let keyframe = self.track.needs_keyframe();
		let duration = duration(&payload);
		self.track.write(Frame {
			timestamp,
			decode: None,
			payload,
			keyframe,
			duration: None,
		})?;
		Ok(Written { timestamp, duration })
	}
}

/// Build a catalog config from an MP3 frame header. Errors on a malformed or empty buffer.
pub fn config(init: &[u8]) -> crate::Result<hang::catalog::AudioConfig> {
	Ok(Config::parse(init)?.into())
}

impl From<Config> for hang::catalog::AudioConfig {
	/// Build a catalog config from a config resolved out of band (e.g. gstreamer caps).
	fn from(config: Config) -> Self {
		let mut audio =
			hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Mp3, config.sample_rate, config.channel_count);
		audio.container = hang::catalog::Container::Legacy;
		audio
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_mpeg1_stereo() {
		// MPEG-1 Layer III, 128 kbps, 44.1 kHz, joint stereo.
		let header = [0xFF, 0xFB, 0x90, 0x44];
		let cfg = Config::parse(&header).unwrap();
		assert_eq!(cfg.sample_rate, 44100);
		assert_eq!(cfg.channel_count, 2);
	}

	#[test]
	fn parses_mpeg1_mono() {
		// Same header but channel mode 0b11 (mono) in the top bits of byte 3.
		let header = [0xFF, 0xFB, 0x90, 0xC4];
		let cfg = Config::parse(&header).unwrap();
		assert_eq!(cfg.channel_count, 1);
	}

	#[test]
	fn parses_mpeg2_sample_rate() {
		// MPEG-2 (version 0b10), Layer III, sample-rate index 0 -> 22.05 kHz.
		let header = [0xFF, 0xF3, 0x90, 0x44];
		let cfg = Config::parse(&header).unwrap();
		assert_eq!(cfg.sample_rate, 22050);
	}

	#[test]
	fn mpeg2_frames_hold_half_the_samples() {
		let micros = |header: [u8; 4]| {
			std::time::Duration::try_from(duration(&header).unwrap())
				.unwrap()
				.as_micros()
		};
		// MPEG-1 at 48 kHz: 1152 samples.
		assert_eq!(micros([0xFF, 0xFB, 0x94, 0x44]), 24_000);
		// MPEG-2 at 24 kHz: 576 samples.
		assert_eq!(micros([0xFF, 0xF3, 0x94, 0x44]), 24_000);
		assert_eq!(duration(&[0xFF, 0xFD, 0x90, 0x44]), None, "a Layer II frame");
	}

	#[test]
	fn frame_len_follows_the_bitrate_rate_and_padding() {
		// MPEG-1, 128 kbps, 44.1 kHz: 144 * 128000 / 44100 = 417, plus a padding slot.
		assert_eq!(frame_len(&[0xFF, 0xFB, 0x90, 0x44]), Some(417));
		assert_eq!(frame_len(&[0xFF, 0xFB, 0x92, 0x44]), Some(418));
		// MPEG-2, 80 kbps, 24 kHz: 72 * 80000 / 24000 = 240.
		assert_eq!(frame_len(&[0xFF, 0xF3, 0x94, 0x44]), Some(240));
		// Free format, and a Layer II header.
		assert_eq!(frame_len(&[0xFF, 0xFB, 0x04, 0x44]), None);
		assert_eq!(frame_len(&[0xFF, 0xFD, 0x90, 0x44]), None);
	}

	#[test]
	fn rejects_layer2() {
		// Layer II is 0b10, i.e. an MP2 (not MP3) frame.
		let header = [0xFF, 0xFD, 0x90, 0x44];
		assert!(matches!(Config::parse(&header), Err(Error::NotLayer3)));
	}

	#[test]
	fn rejects_missing_sync() {
		assert!(matches!(
			Config::parse(&[0x00, 0x00, 0x00, 0x00]),
			Err(Error::MissingSync)
		));
	}

	#[test]
	fn rejects_short() {
		assert!(matches!(Config::parse(&[0xFF, 0xFB]), Err(Error::HeaderTooShort)));
	}
}
