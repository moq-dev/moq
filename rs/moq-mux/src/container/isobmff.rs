//! Support shared by the ISO base media file format (ISO/IEC 14496-12) containers.
//!
//! [`fmp4`](super::fmp4) and [`mp4`](super::mp4) parse, mux, and write the same boxes, so they
//! report one [`Error`]: a fragmented stream, a CMAF track, and a regular MP4 file fail alike.

use super::fmp4::{MAX_HELD_BYTES, MAX_METADATA_BYTES, MAX_MOOV_BYTES, MAX_PENDING_BYTES, MAX_TRACKS};

/// Errors parsing, muxing, importing, or writing fragmented and regular MP4.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Container display metadata has no valid catalog aspect ratio.
	#[error("invalid display aspect: {0}")]
	InvalidAspect(&'static str),

	/// A subtitle sample cannot be reconstructed with valid text and timing.
	#[error("invalid subtitle: {0}")]
	InvalidSubtitle(&'static str),

	/// Parsing or encoding an MP4 atom failed.
	#[error("mp4: {0}")]
	Mp4(#[source] std::sync::Arc<dyn std::error::Error + Send + Sync>),

	/// A MoQ transport operation failed.
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// Parsing the FLAC configuration failed.
	#[error("flac: {0}")]
	Flac(#[from] crate::codec::flac::Error),

	/// Parsing or encoding the Opus configuration failed.
	#[error("opus: {0}")]
	Opus(#[from] crate::codec::opus::Error),

	/// A group was opened without a keyframe.
	#[error("missing keyframe: a group must open on a keyframe")]
	MissingKeyframe(#[from] crate::container::MissingKeyframe),

	/// An explicit video endpoint precedes its last frame.
	#[error("{0}")]
	InvalidEnd(#[from] crate::container::InvalidEnd),

	/// A frame's timestamp sits below the live edge earlier groups reached.
	#[error("{0}")]
	TimestampRewind(#[from] crate::container::TimestampRewind),

	/// A presentation window is invalid or set after recording started.
	#[error("invalid MP4 presentation window: {0}")]
	InvalidWindow(&'static str),

	/// A timestamp calculation overflowed.
	#[error("timestamp overflow")]
	TimestampOverflow(#[from] moq_net::TimeOverflow),

	/// The fragment has no traf box.
	#[error("no traf in moof")]
	NoTraf,

	/// The track fragment has no tfdt box.
	#[error("no tfdt in traf")]
	NoTfdt,

	/// The presentation timestamp calculation overflowed.
	#[error("PTS overflow")]
	PtsOverflow,

	/// The fragment has no moof box.
	#[error("missing moof")]
	NoMoof,

	/// The fragment has no mdat box.
	#[error("missing mdat")]
	NoMdat,

	/// The initialization segment has no moov box.
	#[error("missing moov")]
	NoMoov,

	/// The moov box has no tracks.
	#[error("no tracks in moov")]
	NoTracks,

	/// The moov box has multiple tracks where only one is supported.
	#[error("multiple tracks in moov, use Trak instead")]
	MultipleTracks,

	/// The named codec cannot supply a synthesized CMAF initialization segment.
	#[error("can't synthesize CMAF init for {0}")]
	UnsupportedSynthesis(String),

	/// The track handler declares unsupported subtitle media.
	#[error("subtitle tracks are not supported")]
	UnsupportedSubtitle,

	/// The track handler has an unrecognized four-character code.
	#[error("unknown track handler: {0:?}")]
	UnknownTrackHandler([u8; 4]),

	/// The sample description has no codec entry.
	#[error("missing codec")]
	MissingCodec,

	/// The sample description has multiple codec entries.
	#[error("multiple codecs")]
	MultipleCodecs,

	/// The sample entry has an unrecognized codec, named by its four-character code.
	#[error("unknown codec: {0}")]
	UnknownCodec(String),

	/// A `colr` box code point past H.273's 255.
	#[error("invalid colr code point: {0}")]
	InvalidColr(u16),

	/// A Spherical Video V2 `sv3d` or `st3d` box the catalog cannot describe, or a malformed one.
	#[error("unsupported spherical video: {0}")]
	UnsupportedSpatial(&'static str),

	/// The video tracks declare different rotations in their `tkhd` matrices, and the catalog holds
	/// one for all of them.
	#[error("video tracks declare different rotations")]
	RotationMismatch,

	/// The sample entry declares a codec moq-mux does not carry, named by its four-character code.
	#[error("unsupported codec: {0}")]
	UnsupportedCodec(String),

	/// The sample entry declares unsupported MPEG-2 media.
	#[error("unsupported codec: MPEG2")]
	UnsupportedMpeg2,

	/// An AAC sample entry needs DecoderSpecificInfo to identify its codec profile.
	#[error("AAC sample entry missing DecoderSpecificInfo")]
	MissingDecoderSpecific,

	/// A second moof box arrived before the preceding fragment was complete.
	#[error("duplicate moof")]
	DuplicateMoof,

	/// A second moov would re-declare the track set the first one already declared.
	#[error("duplicate moov")]
	DuplicateMoov,

	/// The track fragment has no trun box.
	#[error("missing trun")]
	MissingTrun,

	/// The track fragment has no decode-time box.
	#[error("missing tfdt")]
	MissingTfdt,

	/// The named video codec lacks the configuration needed to synthesize a CMAF init.
	#[error("video codec {0} needs a description (codec config record) to synthesize a CMAF init")]
	MissingVideoDescription(String),

	/// A synthesized video track has no usable encoded dimensions.
	#[error("missing video dimensions for codec: {0}")]
	MissingVideoDimensions(String),

	/// The fragment data offset cannot address its sample data.
	#[error("invalid data offset")]
	InvalidDataOffset,

	/// Streaming import requires each track's sample bytes in decode order.
	#[error("backwards per-track data offset is unsupported for streaming import")]
	BackwardsDataOffset,

	/// A metadata body over 2 MiB is refused before parsing.
	#[error("{kind} declares {size} bytes, more than the {MAX_METADATA_BYTES} a metadata parser accepts")]
	MetadataTooLarge {
		/// The box type's four-character code.
		kind: String,
		/// The body size its header declares.
		size: usize,
	},

	/// A text sample is rewritten whole, so one larger than moq-net's 32 MiB frame bound
	/// is refused before any of its bytes
	/// are staged.
	#[error("text sample of {0} bytes is more than the {MAX_HELD_BYTES} an importer holds")]
	TextSampleTooLarge(usize),

	/// A text sample with no duration is ended by its track's next fragment, which never came:
	/// the input ended or a discontinuity moved to another timeline first.
	#[error("text sample has no duration and no later fragment on its timeline ends it")]
	UnendedTextSample,

	/// A text sample with no duration is held until its track's next fragment, so it is bounded
	/// to keep every track's held sample within the importer's bound.
	#[error("text sample of {0} bytes has no duration and is too large to hold for one")]
	UnendedTextSampleTooLarge(usize),

	/// A fragment declaring more than 131,072 samples, or more than one sample per byte
	/// of its metadata past a small base, is refused before parsing. A `trun` without per-sample
	/// fields declares its count in four bytes, so the byte bound alone does not limit it.
	#[error("moof declares {0} samples, more than a fragment of its size accepts")]
	TooManySamples(u64),

	/// A `moov` declaring more than 256 tracks is refused before any is created.
	#[error("moov declares {0} tracks, more than the {MAX_TRACKS} an importer accepts")]
	TooManyTracks(usize),

	/// Absolute file offsets cannot be resolved in a standalone fragment.
	#[error("absolute base_data_offset is unsupported; use moof-relative offsets")]
	UnsupportedBaseDataOffset,

	/// Every media sample must contain at least one byte.
	#[error("empty media sample")]
	EmptySample,

	/// The frame timestamp carries a fragment's earliest presentation time exactly only when the
	/// track counts in the same ticks as the media.
	#[error("track timescale {track:?} doesn't match the CMAF mdhd timescale {mdhd:?}")]
	TimescaleMismatch {
		/// The timescale declared by the MoQ track, if any.
		track: Option<moq_net::Timescale>,
		/// The media timescale declared by the mdhd box.
		mdhd: moq_net::Timescale,
	},

	/// The fragment references an undeclared track ID.
	#[error("unknown track {0}")]
	UnknownTrack(u32),

	/// The first sample in the group is not a keyframe.
	#[error("no keyframe at start of group")]
	NoKeyframe,

	/// The sample byte range extends outside the mdat payload.
	#[error("track sample range {start}..{end} is out of bounds of mdat (len {len})")]
	SampleRangeOutOfBounds {
		/// The first sample byte offset in the mdat payload.
		start: usize,
		/// The exclusive end offset in the mdat payload.
		end: usize,
		/// The mdat payload length in bytes.
		len: usize,
	},

	/// Fragment encoding was requested with no frames.
	#[error("encode_fragment called with no frames")]
	NoFrames,

	/// The named audio codec lacks the configuration needed to synthesize a CMAF init.
	#[error("audio codec {0} needs a description (AudioSpecificConfig) to synthesize a CMAF init")]
	MissingAudioDescription(String),

	/// An Opus catalog entry whose OpusHead contradicts its channel count.
	#[error("Opus head has {head} channels but the catalog declares {catalog}")]
	OpusChannelCount {
		/// The channel count declared by the catalog.
		catalog: u32,
		/// The channel count declared by the OpusHead.
		head: u32,
	},

	/// An audio config whose sample rate or channel count is zero, or whose channel count does
	/// not fit a sample entry's 16-bit field.
	#[error("audio config of {sample_rate} Hz and {channel_count} channels does not fit a sample entry")]
	InvalidAudioConfig {
		/// The catalog sample rate.
		sample_rate: u32,
		/// The catalog channel count.
		channel_count: u32,
	},

	/// A non-final sample has no duration, so its decode timeline cannot be recovered.
	#[error("multi-sample fragment has a non-final sample with no duration; DTS is unrecoverable")]
	MissingSampleDuration,

	/// `mdhd.timescale` is a 32-bit field, so a larger scale would reach the init segment
	/// truncated while the fragments kept the full value, putting them on different timelines.
	#[error("timescale {0} does not fit the 32-bit mdhd field")]
	TimescaleTooLarge(u64),

	/// A `Cmaf` rendition's init passes through from the catalog at its own scale, so
	/// [`Muxer::with_timescale`](super::fmp4::Muxer::with_timescale) can't move it without
	/// desynchronising it from the fragments.
	#[error("a CMAF rendition's timescale comes from its init segment and can't be overridden")]
	TimescaleOverride,

	/// A sample duration is a 32-bit `trun` field. A larger value would wrap in the media
	/// while the fragment metadata kept the full duration, putting them on different timelines.
	#[error("sample duration {0} does not fit the 32-bit trun field")]
	SampleDurationTooLarge(u64),

	/// A positive sample duration must occupy at least one tick in the output timescale.
	#[error("sample duration is shorter than one tick at timescale {0}")]
	SampleDurationTooSmall(u64),

	/// Repeatedly flooring fractional sample ticks would make the decode timeline drift.
	#[error("sample duration is not exactly representable at timescale {0}")]
	SampleDurationInexact(u64),

	/// Presentation timestamps do not reveal decode duration for reordered video.
	#[error("duration-less video needs stated durations or presentation-ordered inference")]
	MissingVideoDuration,

	/// Each fragment restates its decode time, so a stale one lands two different samples on
	/// the same timestamp. ffmpeg writes one when `frag_every_frame` interleaves audio and
	/// video; `-frag_duration` cuts just as finely and stamps the fragments correctly.
	#[error(
		"track {track}: fragment decode time {decode_time:?} does not advance past {previous:?}; \
		 ffmpeg repeats a tfdt when frag_every_frame interleaves audio and video, use -frag_duration instead"
	)]
	NonMonotonicDecodeTime {
		/// The track containing the rejected fragment.
		track: u32,
		/// The rejected fragment's decode time in the track's timescale.
		decode_time: moq_net::Timestamp,
		/// The preceding fragment's decode time in the track's timescale.
		previous: moq_net::Timestamp,
	},

	/// The init segment fixes the track set, so a rendition that joins later can't be written,
	/// unless it continues a declared track of its medium that failed.
	#[error("rendition {0} joined after the init segment; restart the export to include it")]
	TrackAdded(String),

	/// A rendition's sample entry no longer matches the one the init segment declared.
	#[error("rendition {0} changed its codec configuration after it was declared")]
	TrackChanged(String),

	/// A rendition restarted at or before media already written for it, such as a
	/// resubscription replaying cached groups.
	#[error("rendition {track} went back in time: a fragment starts at {start:?}, after {written:?} was written")]
	TrackRewound {
		/// The rendition name.
		track: String,
		/// The rejected fragment's presentation time.
		start: std::time::Duration,
		/// The latest presentation time already written for the rendition.
		written: std::time::Duration,
	},

	/// The init segment waited too long, or the broadcast ended, before these renditions
	/// delivered the codec configuration their track needs.
	#[error("renditions {0:?} never delivered their codec configuration")]
	TrackUndescribed(Vec<String>),

	/// A track's edit list does more than delay the track and start its media at one time.
	#[error("unsupported edit list: {0}")]
	UnsupportedEditList(&'static str),

	/// A fragment written to a regular MP4 can't be indexed in its final `moov`.
	#[error("track {track} can't be indexed: {reason}")]
	Unindexable {
		/// The fragment's track id.
		track: u32,
		/// What the sample tables can't express.
		reason: &'static str,
	},

	/// A regular MP4's chapter list holds 255 chapters.
	#[error("{0} chapters, more than the 255 a chapter list holds")]
	TooManyChapters(usize),

	/// A regular MP4's chapter list holds titles of 255 bytes.
	#[error("a chapter title of {0} bytes, more than the 255 a chapter list holds")]
	ChapterTitleTooLong(usize),

	/// A file to repair is not a recording that an MP4 export left unfinished.
	#[error("not an unfinished mp4 recording: {0}")]
	Unrepairable(&'static str),

	/// A regular MP4's `moov` is larger than an MP4 reader or import holds.
	#[error("moov declares {0} bytes, more than the {MAX_MOOV_BYTES} accepted")]
	MoovTooLarge(u64),

	/// A box the reader needs runs past the end of the file.
	#[error("the {0} box runs past the end of the file")]
	BoxPastEnd(String),

	/// A track's sample tables don't describe where its samples lie.
	#[error("invalid sample table: {0}")]
	InvalidSampleTable(&'static str),

	/// The tracks declare more samples than the file holds bytes, which no file does.
	#[error("the tracks declare {0} samples, more than the file holds")]
	TooManyFileSamples(u64),

	/// A sample lies outside the media the file holds.
	#[error("a sample of {size} bytes at byte {offset} lies outside the file's media")]
	SampleOutsideMedia {
		/// Where the sample starts in the file.
		offset: u64,
		/// The sample's size.
		size: u32,
	},

	/// A track's data reference says its media lies in another file.
	#[error("the track's media lies in another file")]
	ExternalData,

	/// A regular MP4 streamed into an import holds more media ahead of its `moov` than the
	/// import holds. Remux it with the `moov` first, or read it through a seekable
	/// [`mp4::Reader`](crate::container::mp4::Reader), which seeks to the `moov`.
	#[error(
		"more than {MAX_PENDING_BYTES} bytes of media precede the moov; remux with `ffmpeg -movflags +faststart` to move it first"
	)]
	MediaBeforeMoov,

	/// Audio in a fragmented MP4 resumes so far behind the video that the keyframe it follows is
	/// past the 16 an import keeps for it, so the group it belongs to is unknown.
	#[error("audio resumes behind the 16 video keyframes an import keeps for it")]
	AudioBehindKeyframes,
}

impl Error {
	/// An mp4 atom error, kept opaque so an mp4-atom bump is no moq-mux break.
	pub(crate) fn mp4(err: mp4_atom::Error) -> Self {
		Error::Mp4(std::sync::Arc::new(err))
	}

	/// A sample entry this crate does not carry, named by the four-character code it encodes with.
	pub(crate) fn unsupported_codec(codec: &mp4_atom::Codec) -> Self {
		use mp4_atom::Encode;
		let mut buf = Vec::new();
		let name = match codec.encode(&mut buf) {
			Ok(()) if buf.len() >= 8 => String::from_utf8_lossy(&buf[4..8]).into_owned(),
			_ => "?".to_string(),
		};
		Error::UnsupportedCodec(name)
	}
}

/// A result using this module's error type.
pub type Result<T> = std::result::Result<T, Error>;

/// The CEA-608 captions an H.264 or H.265 track's SEI carries, published as `cea608` text tracks
/// while the SEI stays in the video.
pub(super) struct Captioned {
	pub(super) scanner: crate::codec::cea608::Scanner,
	pub(super) captions: crate::container::captions::Captions,
}

/// The NAL length size, shape, and declared reorder depth of a track whose SEI can carry CEA-608
/// captions.
fn captioned(trak: &mp4_atom::Trak) -> Option<(usize, crate::codec::cea608::Codec, Option<u8>)> {
	use crate::codec::cea608::Codec;
	match trak.mdia.minf.stbl.stsd.codecs.as_slice() {
		[mp4_atom::Codec::Avc1(mp4_atom::Avc1 { avcc, .. }) | mp4_atom::Codec::Avc3(mp4_atom::Avc3 { avcc, .. })] => {
			let reorder = Codec::H264.record_depth(&avcc.sequence_parameter_sets);
			Some((avcc.length_size as usize, Codec::H264, reorder))
		}
		[mp4_atom::Codec::Hev1(mp4_atom::Hev1 { hvcc, .. }) | mp4_atom::Codec::Hvc1(mp4_atom::Hvc1 { hvcc, .. })] => {
			let sets = (hvcc.arrays.iter())
				.filter(|array| array.nal_unit_type == 33)
				.flat_map(|array| &array.nalus);
			let reorder = Codec::H265.record_depth(sets);
			Some((hvcc.length_size_minus_one as usize + 1, Codec::H265, reorder))
		}
		_ => None,
	}
}

impl Captioned {
	pub(super) fn new<E: crate::catalog::hang::CatalogExt>(
		trak: &mp4_atom::Trak,
		catalog: &crate::catalog::Producer<E>,
	) -> Option<Box<Self>> {
		let (length_size, codec, reorder) = captioned(trak)?;
		let mut captions = super::captions::Captions::new(catalog.clone(), codec);
		captions.declare(reorder);
		Some(Box::new(Self {
			scanner: crate::codec::cea608::Scanner::new(length_size, codec),
			captions,
		}))
	}
}
