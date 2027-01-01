use crate::ffi::ReturnCode;
use crate::{Connect, Error, State, ffi, moq_protocol_error};

use std::ffi::c_char;
use std::ffi::c_void;
use std::str::FromStr;

use tracing::Level;

/// How a media track's frames are wrapped, independent of the codec.
///
/// The ABI carries this as a `uint32_t`, so an unknown discriminant from C is an
/// error rather than UB.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_container_kind {
	/// A QUIC varint timestamp prefix in microseconds followed by the raw codec payload.
	MOQ_CONTAINER_KIND_LEGACY = 0,
	/// Fragmented MP4: each frame is a complete moof+mdat fragment, described by
	/// the init segment in `moq_container::init`.
	MOQ_CONTAINER_KIND_CMAF = 1,
	/// Low Overhead Container (draft-ietf-moq-loc): a small property block
	/// followed by the codec payload.
	MOQ_CONTAINER_KIND_LOC = 2,
	/// A container this build does not recognize, so the rendition must be
	/// ignored. Only ever read out of a catalog: publishing it is an error.
	MOQ_CONTAINER_KIND_UNKNOWN = 3,
	/// Zero-byte container header: raw codec payload timed by the MoQ transport timestamp.
	MOQ_CONTAINER_KIND_RAW = 4,
	/// QUIC varint composition time offset (in track timescale) followed by the raw codec payload.
	/// Only ever read out of a catalog for now: publishing it is an error.
	MOQ_CONTAINER_KIND_CTS = 5,
}

/// The container of a video or audio rendition, plus whatever that container
/// needs to describe itself.
///
/// Zeroing this struct means `MOQ_CONTAINER_KIND_LEGACY` with no init segment,
/// which is what a rendition written by [moq_publish_audio] or [moq_publish_video] carries.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_container {
	/// `moq_container_kind` discriminant.
	pub kind: u32,

	/// The CMAF init segment (ftyp+moov), or NULL.
	/// Read only when `kind` is `MOQ_CONTAINER_KIND_CMAF`, where it is required.
	pub init: *const u8,
	/// The length in bytes of `init`.
	pub init_len: usize,
}

impl Default for moq_container {
	fn default() -> Self {
		Self {
			kind: moq_container_kind::MOQ_CONTAINER_KIND_LEGACY as u32,
			init: std::ptr::null(),
			init_len: 0,
		}
	}
}

/// # Safety
/// - `container->init` must point to `container->init_len` bytes when
///   `container->kind` is `MOQ_CONTAINER_KIND_CMAF`.
pub(crate) unsafe fn parse_container(container: &moq_container) -> Result<hang::catalog::Container, Error> {
	use hang::catalog::Container;

	Ok(match container.kind {
		v if v == moq_container_kind::MOQ_CONTAINER_KIND_LEGACY as u32 => Container::Legacy,
		v if v == moq_container_kind::MOQ_CONTAINER_KIND_CMAF as u32 => {
			let init = unsafe { ffi::parse_slice(container.init, container.init_len)? };
			// A CMAF rendition is undecodable without its init segment, so an empty one
			// fails here rather than at every subscriber.
			if init.is_empty() {
				return Err(Error::InvalidPointer);
			}

			Container::Cmaf {
				init: bytes::Bytes::copy_from_slice(init),
			}
		}
		v if v == moq_container_kind::MOQ_CONTAINER_KIND_LOC as u32 => Container::Loc,
		v if v == moq_container_kind::MOQ_CONTAINER_KIND_RAW as u32 => Container::Raw,
		v if v == moq_container_kind::MOQ_CONTAINER_KIND_CTS as u32 => Container::Cts,
		// UNKNOWN included: we kept none of the original JSON, so there is nothing to republish.
		_ => return Err(Error::InvalidCode),
	})
}

/// Describe a catalog container for C, borrowing the CMAF init segment rather
/// than copying it, so the result lives only as long as the catalog snapshot.
pub(crate) fn borrow_container(container: &hang::catalog::Container) -> moq_container {
	use hang::catalog::Container;

	let (kind, init) = match container {
		Container::Legacy => (moq_container_kind::MOQ_CONTAINER_KIND_LEGACY, None),
		Container::Cmaf { init } => (moq_container_kind::MOQ_CONTAINER_KIND_CMAF, Some(init)),
		Container::Loc => (moq_container_kind::MOQ_CONTAINER_KIND_LOC, None),
		Container::Raw => (moq_container_kind::MOQ_CONTAINER_KIND_RAW, None),
		Container::Cts => (moq_container_kind::MOQ_CONTAINER_KIND_CTS, None),
		// Unknown, or one this build of the bindings cannot name yet.
		_ => (moq_container_kind::MOQ_CONTAINER_KIND_UNKNOWN, None),
	};

	moq_container {
		kind: kind as u32,
		init: init.map_or(std::ptr::null(), |init| init.as_ptr()),
		init_len: init.map_or(0, |init| init.len()),
	}
}

/// A single audio codec [moq_publish_audio] can parse.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_audio_format {
	/// Advanced Audio Coding, configured by an AudioSpecificConfig.
	MOQ_AUDIO_FORMAT_AAC = 0,
	/// Opus, configured by an OpusHead.
	MOQ_AUDIO_FORMAT_OPUS = 1,
	/// FLAC, configured by the `fLaC` marker plus its STREAMINFO block.
	MOQ_AUDIO_FORMAT_FLAC = 2,
	/// MPEG-1/2 Audio Layer III.
	MOQ_AUDIO_FORMAT_MP3 = 3,
}

/// A single video codec [moq_publish_video] can parse.
///
/// H.264 and H.265 appear twice each because the input framing differs:
/// AVC1/HVC1 are length-prefixed with an out-of-band config record, while
/// H264/H265 are a raw Annex B elementary stream with the parameter sets inline.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_video_format {
	/// H.264, length-prefixed NALUs with an out-of-band avcC.
	MOQ_VIDEO_FORMAT_AVC1 = 0,
	/// H.264, a raw Annex B elementary stream with inline SPS/PPS.
	MOQ_VIDEO_FORMAT_H264 = 1,
	/// H.265, length-prefixed NALUs with an out-of-band hvcC.
	MOQ_VIDEO_FORMAT_HVC1 = 2,
	/// H.265, a raw Annex B elementary stream with inline parameter sets.
	MOQ_VIDEO_FORMAT_H265 = 3,
	/// AV1.
	MOQ_VIDEO_FORMAT_AV01 = 4,
	/// VP8.
	MOQ_VIDEO_FORMAT_VP8 = 5,
	/// VP9.
	MOQ_VIDEO_FORMAT_VP9 = 6,
}

/// A container [moq_publish_container] can demux, which may publish several tracks.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_container_format {
	/// Fragmented MP4 / CMAF, split into one frame per sample.
	MOQ_CONTAINER_FORMAT_FMP4 = 0,
	/// Matroska / WebM.
	MOQ_CONTAINER_FORMAT_MKV = 1,
	/// MPEG-2 transport stream.
	MOQ_CONTAINER_FORMAT_TS = 2,
	/// Flash Video, as used by RTMP.
	MOQ_CONTAINER_FORMAT_FLV = 3,
}

/// Configuration for [moq_publish_audio].
///
/// Zero the struct, then set `format` and the required `init` bytes. New
/// optional fields are appended so existing initializers keep their meaning.
#[repr(C)]
pub struct moq_audio_init {
	/// The audio codec, a [moq_audio_format] value.
	pub format: u32,

	/// Codec init bytes: an OpusHead, an AudioSpecificConfig, a STREAMINFO.
	/// Required, since audio has no in-band config to resolve from frames.
	pub init: *const u8,
	/// Length of `init` in bytes.
	pub init_len: usize,

	/// Human-readable rendition name for track pickers, or NULL if not used.
	pub label: *const c_char,
	/// Length of `label` in bytes.
	pub label_len: usize,

	/// Catalog fields the init bytes cannot reveal. Zeroed means none.
	pub hint: moq_audio_hint,
}

/// Optional catalog fields for [moq_audio_init::hint].
///
/// Zero the struct and set only the `has_*` flags you want. A supplied field is
/// published as given. An absent bitrate is left out of the catalog, and an
/// absent join is measured from the frames. A flag set with a 0 value is an
/// invalid config.
///
/// New optional fields are appended so existing initializers keep their meaning.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_audio_hint {
	/// Maximum bitrate in bits per second when `has_bitrate` is true.
	pub bitrate: u64,
	/// Whether `bitrate` is present.
	pub has_bitrate: bool,

	/// The time between join points, the longest span between two group starts
	/// on this track, in microseconds, when `has_join` is true: a video GOP, or
	/// about 100 ms for audio. An upper bound, so a broadcast
	/// may take the largest across its tracks. Must be at least 1 and at most
	/// 2^53 - 1 milliseconds.
	pub join_us: u64,
	/// Whether `join_us` is present.
	pub has_join: bool,
}

impl moq_audio_hint {
	/// Copy the supplied fields onto the importer's init.
	fn apply(&self, init: &mut moq_mux::import::AudioInit) -> Result<(), Error> {
		init.bitrate = supplied_bitrate(self.has_bitrate, self.bitrate)?;
		Ok(())
	}

	/// The supplied join, for the broadcast's join interval.
	fn join(&self) -> Result<Option<std::time::Duration>, Error> {
		join(self.has_join, self.join_us)
	}
}

/// The longest join a hint may give: 2^53 - 1 milliseconds, the largest integer a
/// JavaScript reader of the catalog holds exactly.
const MAX_JOIN_US: u64 = ((1 << 53) - 1) * 1000;

/// A supplied join, `None` when absent, or an error for 0 or past [MAX_JOIN_US].
fn join(present: bool, us: u64) -> Result<Option<std::time::Duration>, Error> {
	if !present {
		return Ok(None);
	}
	if us == 0 || us > MAX_JOIN_US {
		return Err(Error::InvalidConfig(format!(
			"join_us must be 1..={MAX_JOIN_US}, got {us}"
		)));
	}
	Ok(Some(std::time::Duration::from_micros(us)))
}

/// A supplied bitrate, `None` when absent, or an error for 0.
fn supplied_bitrate(present: bool, bitrate: u64) -> Result<Option<u64>, Error> {
	match (present, bitrate) {
		(false, _) => Ok(None),
		(true, 0) => Err(Error::InvalidConfig(
			"bitrate must not be 0 when has_bitrate is set".into(),
		)),
		(true, bitrate) => Ok(Some(bitrate)),
	}
}

/// Configuration for [moq_publish_video].
///
/// Zero the struct, then set `format` and whatever else the codec needs. `init`
/// may stay NULL for a format that resolves in band.
#[repr(C)]
pub struct moq_video_init {
	/// The video codec, a [moq_video_format] value.
	pub format: u32,

	/// Codec init bytes (an avcC, an hvcC), or NULL for a format that resolves
	/// from the stream itself.
	pub init: *const u8,
	/// Length of `init` in bytes.
	pub init_len: usize,

	/// Human-readable rendition name for track pickers, or NULL if not used.
	pub label: *const c_char,
	/// Length of `label` in bytes.
	pub label_len: usize,

	/// Catalog fields the bitstream cannot reveal itself. Zeroed means none.
	pub hint: moq_video_hint,
	/// Next lower pre-encoded video media handle, or 0 for the lowest rendition.
	/// Publish it first; this track gets one priority below it, saturating at -128.
	pub lower: u32,
}

/// Optional catalog fields for [moq_video_init::hint].
///
/// Zero the struct and set only the `has_*` flags you want. Hints fill gaps the
/// bitstream leaves (especially bitrate); a value the stream detects later wins
/// for dimensions. The catalog declares a bitrate only when it is hinted here,
/// since nothing measures one.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_video_hint {
	/// Encoded width in pixels when `has_coded` is true.
	pub coded_width: u32,
	/// Encoded height in pixels when `has_coded` is true.
	pub coded_height: u32,
	/// Whether `coded_width` and `coded_height` are present.
	pub has_coded: bool,

	/// Maximum bitrate in bits per second when `has_bitrate` is true; it must not be 0.
	pub bitrate: u64,
	/// Whether `bitrate` is present.
	pub has_bitrate: bool,

	/// Frame rate when `has_framerate` is true.
	pub framerate: f64,
	/// Whether `framerate` is present.
	pub has_framerate: bool,

	/// Latency-optimized decode when `has_optimize_for_latency` is true.
	pub optimize_for_latency: bool,
	/// Whether `optimize_for_latency` is present.
	pub has_optimize_for_latency: bool,

	/// The time between join points, the longest span between two group starts
	/// on this track, in microseconds, when `has_join` is true: a video GOP, or
	/// about 100 ms for audio. An upper bound, so a broadcast
	/// may take the largest across its tracks. Must be at least 1 and at most
	/// 2^53 - 1 milliseconds.
	pub join_us: u64,
	/// Whether `join_us` is present.
	pub has_join: bool,
}

impl moq_video_hint {
	/// The catalog hint these flags describe, or an error for a bitrate flag set with 0.
	fn resolve(&self) -> Result<moq_mux::catalog::VideoHint, Error> {
		let mut out = moq_mux::catalog::VideoHint::default();
		if self.has_coded {
			out.coded_width = Some(self.coded_width);
			out.coded_height = Some(self.coded_height);
		}
		out.bitrate = supplied_bitrate(self.has_bitrate, self.bitrate)?;
		if self.has_framerate {
			out.framerate = Some(self.framerate);
		}
		if self.has_optimize_for_latency {
			out.optimize_for_latency = Some(self.optimize_for_latency);
		}
		Ok(out)
	}

	/// The supplied join, for the broadcast's join interval.
	fn join(&self) -> Result<Option<std::time::Duration>, Error> {
		join(self.has_join, self.join_us)
	}
}

/// Configuration for [moq_publish_container].
///
/// There is no label here: a container publishes and describes its own tracks,
/// so a rendition name would have no single track to land on.
#[repr(C)]
pub struct moq_container_init {
	/// The container format, a [moq_container_format] value.
	pub format: u32,

	/// The leading chunk of the container, decoded immediately, or NULL.
	pub init: *const u8,
	/// Length of `init` in bytes.
	pub init_len: usize,

	/// A source timebase from [moq_publish_timebase] on the same broadcast, shared with the
	/// other containers given it, or 0 for an independent timestamp offset.
	pub timebase: u32,
}

/// Validate an audio format code from C.
///
/// The field is a `u32` rather than the enum: C can put any integer there, and matching an
/// out-of-range discriminant as a Rust enum is UB. Same reason as [moq_audio_sample_format].
fn audio_format_from_u32(value: u32) -> Result<moq_mux::import::AudioFormat, Error> {
	use moq_mux::import::AudioFormat;
	Ok(match value {
		v if v == moq_audio_format::MOQ_AUDIO_FORMAT_AAC as u32 => AudioFormat::Aac,
		v if v == moq_audio_format::MOQ_AUDIO_FORMAT_OPUS as u32 => AudioFormat::Opus,
		v if v == moq_audio_format::MOQ_AUDIO_FORMAT_FLAC as u32 => AudioFormat::Flac,
		v if v == moq_audio_format::MOQ_AUDIO_FORMAT_MP3 as u32 => AudioFormat::Mp3,
		_ => return Err(Error::InvalidCode),
	})
}

/// Validate a video format code from C. See [audio_format_from_u32].
fn video_format_from_u32(value: u32) -> Result<moq_mux::import::VideoFormat, Error> {
	use moq_mux::import::VideoFormat;
	Ok(match value {
		v if v == moq_video_format::MOQ_VIDEO_FORMAT_AVC1 as u32 => VideoFormat::Avc1,
		v if v == moq_video_format::MOQ_VIDEO_FORMAT_H264 as u32 => VideoFormat::H264,
		v if v == moq_video_format::MOQ_VIDEO_FORMAT_HVC1 as u32 => VideoFormat::Hvc1,
		v if v == moq_video_format::MOQ_VIDEO_FORMAT_H265 as u32 => VideoFormat::H265,
		v if v == moq_video_format::MOQ_VIDEO_FORMAT_AV01 as u32 => VideoFormat::Av01,
		v if v == moq_video_format::MOQ_VIDEO_FORMAT_VP8 as u32 => VideoFormat::Vp8,
		v if v == moq_video_format::MOQ_VIDEO_FORMAT_VP9 as u32 => VideoFormat::Vp9,
		_ => return Err(Error::InvalidCode),
	})
}

/// Validate a container format code from C. See [audio_format_from_u32].
fn container_format_from_u32(value: u32) -> Result<moq_mux::import::ContainerFormat, Error> {
	use moq_mux::import::ContainerFormat;
	Ok(match value {
		v if v == moq_container_format::MOQ_CONTAINER_FORMAT_FMP4 as u32 => ContainerFormat::Fmp4,
		v if v == moq_container_format::MOQ_CONTAINER_FORMAT_MKV as u32 => ContainerFormat::Mkv,
		v if v == moq_container_format::MOQ_CONTAINER_FORMAT_TS as u32 => ContainerFormat::Ts,
		v if v == moq_container_format::MOQ_CONTAINER_FORMAT_FLV as u32 => ContainerFormat::Flv,
		_ => return Err(Error::InvalidCode),
	})
}

/// Information about a video rendition in the catalog.
#[repr(C)]
pub struct moq_video_config {
	/// The name of the track, NOT NULL terminated.
	pub name: *const c_char,
	/// The length in bytes of `name`.
	pub name_len: usize,

	/// The codec of the track, NOT NULL terminated
	pub codec: *const c_char,
	/// The length in bytes of `codec`.
	pub codec_len: usize,

	/// The description of the track, or NULL if not used.
	/// This is codec specific, for example H264:
	///   - NULL: annex.b encoded
	///   - Non-NULL: AVCC encoded
	pub description: *const u8,
	/// The length in bytes of `description`.
	pub description_len: usize,

	/// The encoded width/height of the media, a hint so a decoder can size its
	/// buffers up front. Zero means absent, which no valid dimension is, so the
	/// two are independent: a catalog carrying only one round-trips unchanged.
	pub coded_width: u32,
	/// The encoded height in pixels, or zero when absent.
	pub coded_height: u32,

	/// How the track's frames are wrapped.
	pub container: moq_container,

	/// Human-readable rendition name for track pickers, or NULL if not used.
	pub label: *const c_char,
	/// Length of `label` in bytes.
	pub label_len: usize,
	/// Higher values are preferred; compatibility transcodes use -1 and the default is 0.
	pub preference: i32,

	/// The broadcast holding the rendition's track, relative to the catalog's own broadcast
	/// (`./source`), or NULL when it is the catalog's broadcast.
	pub broadcast: *const c_char,
	/// Length of `broadcast` in bytes.
	pub broadcast_len: usize,
	/// The track's name in its broadcast, or NULL when it is `name`.
	pub track: *const c_char,
	/// Length of `track` in bytes.
	pub track_len: usize,
}

/// Catalog properties shared by every video rendition.
///
/// A false `has_*` flag clears that field from the next catalog rather than preserving its previous value.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_video_properties {
	/// Final rendered width in pixels when `has_display` is true.
	pub display_width: u32,

	/// Final rendered height in pixels when `has_display` is true.
	pub display_height: u32,

	/// Whether `display_width` and `display_height` are present.
	pub has_display: bool,

	/// Clockwise rotation in degrees when `has_rotation` is true.
	pub rotation: f64,

	/// Whether `rotation` is present.
	pub has_rotation: bool,

	/// Whether to flip horizontally after rotation when `has_flip` is true.
	pub flip: bool,

	/// Whether `flip` is present.
	pub has_flip: bool,
}

/// Information about an audio rendition in the catalog.
#[repr(C)]
pub struct moq_audio_config {
	/// The name of the track, NOT NULL terminated
	pub name: *const c_char,
	/// The length in bytes of `name`.
	pub name_len: usize,

	/// The codec of the track, NOT NULL terminated
	pub codec: *const c_char,
	/// The length in bytes of `codec`.
	pub codec_len: usize,

	/// The description of the track, or NULL if not used.
	pub description: *const u8,
	/// The length in bytes of `description`.
	pub description_len: usize,

	/// The sample rate of the track in Hz
	pub sample_rate: u32,

	/// The number of channels in the track
	pub channel_count: u32,

	/// How the track's frames are wrapped.
	pub container: moq_container,

	/// Human-readable rendition name for track pickers, or NULL if not used.
	pub label: *const c_char,
	/// Length of `label` in bytes.
	pub label_len: usize,

	/// The publisher's worst-case delay in microseconds between a frame being ready and its
	/// flush, which floors an estimated playout delay. Meaningless unless `has_jitter`.
	pub jitter_us: u64,
	/// Whether `jitter_us` is present; absent means frames flush at once.
	pub has_jitter: bool,
	/// Microseconds of media a decoder needs before its output is clean, such as Opus pre-roll:
	/// after a join, decode from the group start and present at the start plus this. The media
	/// consumers already start this much earlier. Meaningless unless `has_warmup`.
	pub warmup_us: u64,
	/// Whether `warmup_us` is present; absent means none.
	pub has_warmup: bool,
	/// The broadcast holding the rendition's track, relative to the catalog's own broadcast
	/// (`./source`), or NULL when it is the catalog's broadcast.
	pub broadcast: *const c_char,
	/// Length of `broadcast` in bytes.
	pub broadcast_len: usize,
	/// The track's name in its broadcast, or NULL when it is `name`.
	pub track: *const c_char,
	/// Length of `track` in bytes.
	pub track_len: usize,
}

/// Options for a JSON snapshot producer (lossy latest-value mode).
#[repr(C)]
pub struct moq_json_snapshot_config {
	/// Encode updates as deltas against the group's snapshot. When off, each update opens a new
	/// group with a full snapshot. When on, a join after more than eight snapshots' worth of
	/// deltas asks for the value restated in a fresh group.
	pub deltas: bool,
}

/// An exact timestamp: `value` units at `scale` units per second.
///
/// Reads carry the scale the publisher wrote, so a tick such as 90 kHz survives a read and
/// republish exactly. A write with a zero scale, a scale above `2^62 - 1`, or a value above
/// `2^61 - 1` fails with `MOQ_ERROR_TIMESTAMP_OVERFLOW`.
///
/// A scale-less track has no time, so there `has_scale` is false and `value` is the frame's
/// group key, or a datagram's key. Zero-initialized, it is the unscaled key 0.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct moq_timestamp {
	/// The time in `scale` units, at most `2^61 - 1`, or the group key when unscaled.
	pub value: u64,
	/// Units per second, non-zero and at most `2^62 - 1`. Ignored unless `has_scale`.
	pub scale: u64,
	/// Whether `scale` is set; false on a scale-less track.
	pub has_scale: bool,
}

impl moq_timestamp {
	/// The scale-less timestamp at group key (or datagram key) `key`.
	#[cfg(test)]
	pub(crate) const fn unscaled(key: u64) -> Self {
		Self {
			value: key,
			scale: 0,
			has_scale: false,
		}
	}
}

impl From<moq_net::Timestamp> for moq_timestamp {
	fn from(timestamp: moq_net::Timestamp) -> Self {
		let scale = timestamp.scale();
		Self {
			value: timestamp.value(),
			scale: scale.map_or(0, moq_net::Timescale::as_u64),
			has_scale: scale.is_some(),
		}
	}
}

impl TryFrom<moq_timestamp> for moq_net::Timestamp {
	type Error = moq_net::TimeOverflow;

	fn try_from(timestamp: moq_timestamp) -> Result<Self, Self::Error> {
		match timestamp.has_scale {
			true => Self::from_scale(timestamp.value, timestamp.scale),
			false => Ok(Self::unscaled(timestamp.value)),
		}
	}
}

/// Options for a JSON window producer (a sliding run of records).
#[repr(C)]
pub struct moq_json_window_config {
	/// Maximum records retained and restated when a group rolls, or 0 to restate the whole window.
	/// Bounds the producer's memory for a window that is never popped: a reader that keeps up
	/// still sees every record, while one joining later gets a skip event for the older ones.
	pub checkpoint_records: u64,
}

/// A JSON value delivered by a consumer callback.
#[repr(C)]
pub struct moq_json_value {
	/// The JSON document as UTF-8, NOT NULL terminated.
	pub json: *const c_char,
	/// The length in bytes of `json`.
	pub json_len: usize,

	/// The timestamp of the frame that carried the value, never NULL. Valid as long as `json`.
	pub timestamp: *const moq_timestamp,
}

/// Which change a [moq_json_window_event] reports.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_json_window_kind {
	/// A record joined the window, at index `start`.
	MOQ_JSON_WINDOW_KIND_PUSH = 0,
	/// The records `[start, end)` left the window.
	MOQ_JSON_WINDOW_KIND_POP = 1,
	/// The records `[start, end)` existed but will never be delivered: they were pushed and
	/// dropped while this consumer was behind, or fell outside the producer's checkpoint when it
	/// joined.
	MOQ_JSON_WINDOW_KIND_SKIP = 2,
}

/// One change to a JSON window, delivered by a [moq_consume_json_window] callback.
///
/// Indices are absolute record indices. A push covers the one record `[start, start + 1)`.
#[repr(C)]
pub struct moq_json_window_event {
	/// Which change this is.
	pub kind: moq_json_window_kind,

	/// The first index the change covers.
	pub start: u64,
	/// One past the last index the change covers.
	pub end: u64,

	/// The pushed record as UTF-8 JSON, NOT NULL terminated, or NULL unless `kind` is a push.
	pub json: *const c_char,
	/// The length in bytes of `json`.
	pub json_len: usize,

	/// The timestamp of the frame that carried the change, never NULL. Valid until the event
	/// is freed. A record first learned of from a group's restatement (after a
	/// join, or while behind) carries that frame's time, not its original push time.
	pub timestamp: *const moq_timestamp,
}

/// Information about a frame of media.
#[repr(C)]
pub struct moq_frame {
	/// The payload of the frame, or NULL/0 if the stream has ended
	pub payload: *const u8,
	/// The length in bytes of `payload`.
	pub payload_size: usize,

	/// The presentation timestamp of the frame, or on a scale-less track its group's unscaled
	/// key (`has_scale` false). Never NULL on a frame; valid as long as `payload`.
	pub timestamp: *const moq_timestamp,

	/// Whether this frame opens a group or is a video keyframe; audio is true only at a group start.
	pub keyframe: bool,
}

/// A frame's header without its payload, as a metadata subscription reads it
/// ([moq_consume_meta]).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_header {
	/// The start of the frame's group, in its track's timescale, which names it within the track.
	pub group: u64,
	/// The frame's index within its group.
	pub frame: u64,
	/// The frame's declared plain payload size in bytes; 0 for a real empty frame.
	pub size: u64,
	/// The presentation timestamp of the frame, or on a scale-less track its group's unscaled
	/// key (`has_scale` false).
	pub timestamp: moq_timestamp,
}

/// What a [moq_raw_read] or [moq_meta_read] holds.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_raw_read_kind {
	/// A frame: its payload in a raw read, its header in a metadata read.
	MOQ_RAW_READ_FRAME = 0,
	/// Groups the reader read past: skipped, or failed after the reader took them. The track
	/// reads on, unless the failure was the track's own end, which the terminal callback then
	/// reports too.
	MOQ_RAW_READ_GAP = 1,
}

/// Groups a raw or metadata reader read past, for a [moq_raw_read_kind::MOQ_RAW_READ_GAP] read.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_raw_gap {
	/// The first group read past, by its start.
	pub start: u64,
	/// One past the last group read past, by its start.
	pub end: u64,
	/// The negative libmoq code a read of those groups failed with.
	pub code: i32,
	/// Why, as UTF-8, NOT NULL terminated, valid as long as the read.
	pub reason: *const c_char,
	/// The length in bytes of `reason`.
	pub reason_len: usize,
	/// The session close or stream reset the failure carried, as [moq_error_protocol] reports
	/// one. Valid only when `has_protocol` is set.
	pub protocol: crate::moq_protocol_error,
	/// Whether the failure carried a protocol error in `protocol`.
	pub has_protocol: bool,
}

impl Default for moq_raw_gap {
	fn default() -> Self {
		Self {
			start: 0,
			end: 0,
			code: 0,
			reason: std::ptr::null(),
			reason_len: 0,
			protocol: crate::moq_protocol_error {
				scope: 0,
				code: 0,
				kind: 0,
			},
			has_protocol: false,
		}
	}
}

/// One raw track read, from [moq_consume_track_read]; `kind` selects the filled field and the
/// other is zeroed.
#[repr(C)]
pub struct moq_raw_read {
	/// Frame or gap.
	pub kind: moq_raw_read_kind,
	/// The frame's payload and timestamp, for a frame read.
	pub frame: moq_frame,
	/// The groups read past, for a gap read.
	pub gap: moq_raw_gap,
}

/// One metadata read, borrowed by a [moq_consume_meta] callback; `kind` selects the filled field
/// and the other is zeroed.
#[repr(C)]
pub struct moq_meta_read {
	/// Frame header or gap.
	pub kind: moq_raw_read_kind,
	/// The frame's header, for a frame read.
	pub header: moq_header,
	/// The groups read past, for a gap read.
	pub gap: moq_raw_gap,
}

/// One encoded media read; `kind` selects the filled field and the others are zeroed.
#[repr(C)]
pub struct moq_media_read {
	/// Frame, gap, or encoder end, as for decoded media.
	pub kind: crate::moq_decode_read_kind,
	/// Encoded payload and metadata for a frame read.
	pub frame: moq_frame,
	/// Lost media for a gap read; what follows does not continue it.
	pub gap: crate::moq_decode_gap,
	/// Where a stopped encoder's media stops. Following frames before this point are its
	/// remaining media; the first at or past it comes from a fresh encoder.
	pub end: moq_timestamp,
}

/// A live datagram delivered via [moq_consume_datagrams].
#[repr(C)]
pub struct moq_datagram {
	/// The datagram payload, valid until [moq_consume_datagram_free].
	pub payload: *const u8,
	/// The length in bytes of `payload`.
	pub payload_size: usize,

	/// The datagram's key: its presentation timestamp, or on a scale-less track a bare
	/// unscaled key (`has_scale` false). Never NULL; valid as long as `payload`.
	pub timestamp: *const moq_timestamp,
}

/// Publisher-side raw track properties.
///
/// A null [moq_publish_track] `info` pointer uses the moq-net defaults, including a zero max
/// age and no timescale, and so does a zero-initialized struct. Set `timescale` for a timed track.
#[repr(C)]
pub struct moq_track_info {
	/// Priority, used to break ties between subscriptions of equal subscriber priority.
	/// Higher is more urgent; the default 0 is the midpoint.
	pub priority: i8,

	/// How long a superseded group stays fresh, in microseconds. Zero, the default, serves only
	/// the live edge. The publisher-side half of `moq_subscription.delay.max_us`. Ignored when
	/// `max_age_unlimited` is set.
	pub max_age_us: u64,
	/// No publisher age limit, leaving only the cache to bound how long a superseded group is
	/// served.
	pub max_age_unlimited: bool,

	/// Per-frame timescale in ticks per second, such as 1000000 for microseconds, or zero, the
	/// default, for a scale-less track, whose frames carry an unscaled key (`has_scale` false)
	/// instead of a time.
	pub timescale: u64,

	/// A joining subscriber asks for a new group once the newest group's bytes after its
	/// first frame exceed `refresh` times that frame. `0` asks once any frame follows the first.
	/// [moq_publish_demand_refresh] reports the request.
	pub refresh: u32,
	/// Whether `refresh` is set. When false, a join asks only when `refresh_interval_present`
	/// is set, and then on every join.
	pub refresh_present: bool,

	/// How long after the newest group arrived a request for a new group may take effect, in
	/// microseconds: a join asking sooner waits until then, which caps how often the publisher
	/// makes groups however many subscribers ask. Sent as milliseconds.
	/// Ignored unless `refresh_interval_present` is set.
	pub refresh_interval_us: u64,
	/// Whether `refresh_interval_us` is set. When false, a request takes effect at once.
	pub refresh_interval_present: bool,

	/// `moq_compression` discriminant: how each group is compressed on the wire to peers that
	/// support it. Zero sends frames as written. Readers always see the original frames.
	pub compression: u32,
}

/// How a track's frames are compressed, with the values TRACK_INFO carries.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_compression {
	/// Frames travel as written.
	MOQ_COMPRESSION_NONE = 0,
	/// Each group is one DEFLATE stream, which suits small, repetitive frames like JSON.
	MOQ_COMPRESSION_DEFLATE = 1,
}

impl TryFrom<&moq_track_info> for moq_net::track::Info {
	type Error = Error;

	fn try_from(info: &moq_track_info) -> Result<Self, Self::Error> {
		let timescale = match info.timescale {
			0 => None,
			scale => Some(moq_net::Timescale::new(scale)?),
		};
		let mut out = moq_net::track::Info::default()
			.with_timescale(timescale)
			.with_priority(info.priority)
			.with_max_age((!info.max_age_unlimited).then(|| std::time::Duration::from_micros(info.max_age_us)));
		let refresh = moq_net::track::Refresh::default()
			.with_ratio(info.refresh_present.then_some(info.refresh))
			.with_interval(
				info.refresh_interval_present
					.then(|| std::time::Duration::from_micros(info.refresh_interval_us)),
			);
		out = out.with_refresh(refresh);
		let compression = match info.compression {
			v if v == moq_compression::MOQ_COMPRESSION_NONE as u32 => moq_net::track::Compression::None,
			v if v == moq_compression::MOQ_COMPRESSION_DEFLATE as u32 => moq_net::track::Compression::Deflate,
			_ => return Err(Error::InvalidCode),
		};
		Ok(out.with_compression(compression))
	}
}

/// Whether a published track has subscribers, as reported by a demand watcher.
///
/// The positive values an `on_demand` callback receives; `0` and negative codes are
/// the terminal statuses every callback shares. [moq_publish_demand_refresh] waits for a
/// subscriber to ask for a new group.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_demand {
	/// At least one subscriber wants the track.
	MOQ_DEMAND_WANTED = 1,
	/// No subscriber wants the track.
	MOQ_DEMAND_UNWANTED = 2,
	/// A subscriber asks for a new group; only [moq_publish_demand_refresh] reports it.
	MOQ_DEMAND_REFRESH = 3,
}

/// What a [moq_consume_track_refresh] callback receives besides the terminal statuses every
/// callback shares.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_refresh {
	/// The request was sent, or there was nothing to send.
	MOQ_REFRESH_SENT = 1,
}

/// How far behind the live edge a subscriber or media consumer plays: where it starts, and how
/// late it may fall.
///
/// A zeroed struct is moq-net's default, and so is a null pointer where one is taken: no stated
/// minimum and a zero max, which starts at the newest group and never waits for an older one.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_delay {
	/// Deprecated: state only the max. `Delivery { max_delay, order }` replaces this struct in
	/// 0.23.
	///
	/// The playout or jitter-buffer delay held behind the live edge, in microseconds, read only
	/// when `min_stated` is set. No subscription carries it, but a range with no start still
	/// joins live by it, zero included: it starts at the group containing the live edge minus
	/// this, then keeps later groups as the max says. A range with a start ignores it, and a
	/// missing group is given up by the max alone. A `min_us` past the max starts a live join no
	/// further back than the max.
	pub min_us: u64,
	/// How far a non-latest group may fall behind the live edge before a read stops waiting for
	/// it, in microseconds. Zero never waits. One already here is still returned, though a media
	/// consumer passes over it too. It bounds only ranges with no start: a range with a start is history,
	/// delivered in full and bounded only by the publisher's max age. For `MOQ_DECODE_START_OLDEST`, it also sets
	/// how far back decoding starts, plus any audio warmup.
	/// Ignored when `max_unlimited` is set.
	pub max_us: u64,
	/// No subscriber max: wait on a stalled group as long as the publisher's max age allows.
	pub max_unlimited: bool,
	/// Whether `min_us` is stated. When false, a raw track consumer uses zero, so a range
	/// with no start joins at the latest group; give a range a time start to reach back.
	pub min_stated: bool,
}

#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
impl From<moq_delay> for moq_mux::container::Delay {
	fn from(delay: moq_delay) -> Self {
		Self {
			min: delay.min_stated.then(|| std::time::Duration::from_micros(delay.min_us)),
			max: (!delay.max_unlimited).then(|| std::time::Duration::from_micros(delay.max_us)),
		}
	}
}

#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
impl From<moq_mux::container::Delay> for moq_delay {
	fn from(delay: moq_mux::container::Delay) -> Self {
		Self {
			min_us: delay.min.map(micros).unwrap_or_default(),
			max_us: delay.max.map(micros).unwrap_or_default(),
			max_unlimited: delay.max.is_none(),
			min_stated: delay.min.is_some(),
		}
	}
}

/// A [moq_delay] from a pointer that may be null, for the defaults.
///
/// # Safety
/// - `delay` must be null or point to a valid [moq_delay].
pub(crate) unsafe fn parse_delay(delay: *const moq_delay) -> moq_mux::container::Delay {
	unsafe { delay.as_ref() }.copied().unwrap_or_default().into()
}

/// Subscriber-side raw track delivery preferences.
///
/// A null [moq_consume_track] or [moq_consume_track_update] `subscription`
/// pointer uses the moq-net defaults, and so does a zeroed struct, which
/// [moq_subscription_defaults] returns to change.
#[repr(C)]
pub struct moq_subscription {
	/// How far behind the live edge this subscriber plays: where a range with no start begins,
	/// and how late a non-latest group may fall before a read stops waiting for it.
	pub delay: moq_delay,

	/// The spans of the track to deliver, or NULL for one range with no start. A non-NULL
	/// pointer with `ranges_len` 0 asks for nothing.
	///
	/// A request to the publisher, aggregated across every subscriber, and this
	/// subscription's read filter: it reads only the groups its own ranges cover.
	pub ranges: *const moq_range,
	/// The number of entries in `ranges`.
	pub ranges_len: usize,
}

/// A span of a track to deliver: from the group containing `start` through the group containing
/// `end`. A zeroed one has neither: a range with no start that follows the live edge.
///
/// Every start is the first frame of its group, and every end includes its whole group. A time
/// names the group containing it, the newest one starting at or before it unless that group ended
/// whole at or before the time, so a group's start names exactly it. A start in the pause past a
/// whole group's end begins at the next group. Both are unscaled (`has_scale` false), with `value` in the track's
/// timescale; a scaled one is refused with a timestamp mismatch.
///
/// A range with no start is placed by the subscription's `delay`. A raw track consumer joins it
/// live: `delay.min_us` behind the live edge, or at the latest group when `delay.min_stated` is
/// false.
///
/// Over a session older than moq-lite-07, a start between two groups reaches the publisher as
/// the first group at or after it, missing the one containing it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_range {
	/// Where delivery starts, read only when `start_present` is true.
	pub start: moq_timestamp,
	/// Whether `start` is present. When false, the subscription's `delay` places the start.
	pub start_present: bool,
	/// Where delivery stops, including the group containing it, read only when `end_present`
	/// is true.
	pub end: moq_timestamp,
	/// Whether `end` is present. When false, the range follows the live edge.
	pub end_present: bool,

	/// Delivery priority of this range's groups. Higher values preempt lower ones under
	/// contention; the default 0 is the midpoint. Before moq-lite-07 the publisher sends every
	/// range at the highest priority any range asks.
	pub priority: i8,

	/// `moq_order` discriminant: which of this range's groups comes first, as the publisher
	/// sends them and a read in arrival order returns those held.
	pub order: u32,
}

/// Which of a range's groups comes first, as the publisher sends them and a read in arrival
/// order returns those held. Zero is the default. Before moq-lite-07 the publisher sends newest
/// first whatever this asks.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_order {
	/// Newest first, so congestion sheds the backlog rather than the live edge.
	MOQ_ORDER_DESCENDING = 0,
	/// Oldest first, draining a backlog in start order.
	MOQ_ORDER_ASCENDING = 1,
}

/// A range's time as moq-net reads it. It must be unscaled, in the track's timescale: the
/// timescale is unknown here, so a scaled one is refused rather than read in the wrong units.
fn parse_range_time(timestamp: &moq_timestamp) -> Result<u64, Error> {
	match timestamp.has_scale {
		false => Ok(timestamp.value),
		true => Err(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch).into()),
	}
}

/// The subscription without its delay, each range with no start still from the oldest group,
/// and that delay, whose `min` the caller places such ranges at.
///
/// # Safety
/// - `subscription->ranges` must be NULL or point to `subscription->ranges_len` ranges.
pub(crate) unsafe fn parse_subscription(
	subscription: &moq_subscription,
) -> Result<(moq_net::track::Subscription, moq_mux::container::Delay), Error> {
	let mut out = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	if subscription.ranges.is_null() {
		return Ok((out, subscription.delay.into()));
	}
	{
		let ranges = unsafe { ffi::parse_slice(subscription.ranges, subscription.ranges_len)? };
		let ranges = ranges
			.iter()
			.map(|range| {
				Ok(moq_net::track::Range::from(match range.start_present {
					true => moq_net::track::Start::Time(parse_range_time(&range.start)?),
					false => moq_net::track::Start::Oldest,
				})
				.with_end(range.end_present.then(|| parse_range_time(&range.end)).transpose()?)
				.with_priority(range.priority)
				.with_order(match range.order {
					v if v == moq_order::MOQ_ORDER_DESCENDING as u32 => moq_net::track::Order::Descending,
					v if v == moq_order::MOQ_ORDER_ASCENDING as u32 => moq_net::track::Order::Ascending,
					_ => return Err(Error::InvalidCode),
				}))
			})
			.collect::<Result<Vec<_>, Error>>()?;
		out = out.with_ranges(ranges);
	}
	Ok((out, subscription.delay.into()))
}

/// A borrowed UTF-8 string slice, NOT NULL terminated.
///
/// Used in both directions. As an output (e.g. a JSON document libmoq hands back) the
/// pointer borrows libmoq's own storage and is only valid until the owning resource is
/// freed; see the function that fills it for the exact lifetime. As an input (e.g. a
/// [moq_client_config] list) the pointer borrows the caller's storage and is only read
/// during the call.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_string {
	/// Pointer to `len` bytes of UTF-8, NOT NULL terminated.
	pub data: *const c_char,
	/// The string length in bytes.
	pub len: usize,
}

/// One untyped application catalog section: a name and its JSON value.
///
/// Both `name` and `json` are UTF-8, NOT NULL terminated, and borrow the catalog
/// snapshot's storage. They stay valid until the snapshot is freed with
/// [moq_consume_catalog_free]. `json` is the section's value serialized as JSON
/// (parse it yourself); a top-level catalog key beyond `video`/`audio`.
#[repr(C)]
pub struct moq_section {
	/// The section name, NOT NULL terminated.
	pub name: *const c_char,
	/// The length in bytes of `name`.
	pub name_len: usize,

	/// The section value as a JSON document, NOT NULL terminated.
	pub json: *const c_char,
	/// The length in bytes of `json`.
	pub json_len: usize,
}

/// A continuous stream and the publisher run serving it.
#[repr(C)]
pub struct moq_stable_identity {
	/// A live identity handle, borrowed for the call.
	pub id: u32,
	/// Only the highest epoch of this stream is eligible.
	pub epoch: u64,
}

/// How [moq_origin_create_with] builds an origin. Zeroed (or NULL) is the default.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_origin_config {
	/// Forward broadcasts between sessions, as a relay does: a moq-lite-07 peer also sees
	/// the broadcasts this origin learned from its other sessions. Off, a moq-lite-07 peer
	/// sees only broadcasts published on this origin. Older versions forward both either way.
	pub proxy: bool,
}

/// How a route advertises itself: its visibility at creation, a static cost and, optionally,
/// a stable identity.
///
/// Pass one to [moq_origin_route], [moq_origin_claim], or [moq_broadcast_request_route].
/// The hop chain is the origin's to build, so a local publisher cannot claim relay hops it
/// never took. Zeroed (or NULL) is the default: visible at once, cost 0, under a fresh
/// identity. A non-NULL `identity` must point to a readable record for the duration of the call.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct moq_route_options {
	/// Preference among routes covering the same prefix: lower wins. A publisher
	/// sets its production cost here: zero for content it is already producing,
	/// larger for content it would have to start producing on demand.
	pub cost: u64,
	/// NULL mints a fresh identity. Supply a stable identity only when forwarding a stream
	/// or continuing its group starts across publisher restarts with an increasing epoch.
	/// A route keeps its identity across withdraw and announce. Readers stitch routes of
	/// one identity together, so restarting group starts under it splices unrelated groups.
	pub identity: *const moq_stable_identity,
	/// Create the route or claim hidden: it exists for nobody until [moq_route_announce] or
	/// [moq_claim_announce]. For a publisher that fills its catalog first.
	pub hidden: bool,
}

/// The read-only facts on a received route: a static cost and the stream's identity.
///
/// Carried by [moq_announce_event]. Its pointers borrow the announcement's storage.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_route_info {
	/// Preference among routes covering the same prefix: lower wins.
	pub cost: u64,
	/// The stream the route serves, as an identity handle the announcement owns: valid until
	/// [moq_origin_announced_free], and never passed to [moq_identity_free]. Routes with one
	/// identity are one continuous stream.
	pub identity: u32,
	/// Whether a usable path reaches the route's origin; requests may fail while it is not.
	pub available: bool,
}

/// Parse [moq_route_options], treating NULL as the default.
///
/// # Safety
/// `options` may be NULL, or must point at a readable [moq_route_options] with a readable identity record if present.
unsafe fn parse_route_options(options: *const moq_route_options) -> Result<moq_net::origin::RouteOptions, Error> {
	let hidden = unsafe { options.as_ref() }.is_some_and(|options| options.hidden);
	unsafe { route_options(options, hidden) }
}

/// [parse_route_options] for an exact route: created hidden so [State::exact_route] attaches
/// the catalog track before anyone can find it, with whether the caller asked it visible.
///
/// # Safety
/// As [parse_route_options].
unsafe fn parse_exact_route_options(
	options: *const moq_route_options,
) -> Result<(moq_net::origin::RouteOptions, bool), Error> {
	let visible = unsafe { options.as_ref() }.is_none_or(|options| !options.hidden);
	Ok((unsafe { route_options(options, true)? }, visible))
}

/// # Safety
/// As [parse_route_options].
unsafe fn route_options(
	options: *const moq_route_options,
	hidden: bool,
) -> Result<moq_net::origin::RouteOptions, Error> {
	let mut out = match hidden {
		true => moq_net::origin::RouteOptions::hidden(),
		false => moq_net::origin::RouteOptions::default(),
	};
	let Some(options) = (unsafe { options.as_ref() }) else {
		return Ok(out);
	};
	out = out.with_cost(options.cost);
	if let Some(stable) = unsafe { options.identity.as_ref() } {
		let id = ffi::parse_id(stable.id)?;
		let identity = State::lock().origin.identity(id)?.clone();
		out = out.with_identity(identity, stable.epoch);
	}
	Ok(out)
}

/// Which broadcasts [moq_origin_announced] lists.
///
/// NULL or zeroed lists every visible path. Strings are borrowed for the
/// duration of the call. New fields always append, so a zeroed struct keeps
/// meaning the defaults.
#[repr(C)]
pub struct moq_announce_config {
	/// The prefix to list, covering it and every path beneath it, NOT NULL terminated.
	/// NULL when `prefix_len` is 0, which lists every path.
	pub prefix: *const c_char,
	/// The length in bytes of `prefix`.
	pub prefix_len: usize,

	/// Also list hidden paths: those with a segment starting with `.` below the prefix.
	pub hidden: bool,
}

/// Which announce event a [moq_announce_event] reports.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_announce_kind {
	/// A route now covers the path, which was absent. Another identity taking it over keeps it
	/// present: follow it with [moq_origin_follow] to see the broadcast change.
	MOQ_ANNOUNCE_KIND_PRESENT = 0,
	/// No route covers the path any more, whether its origin withdrew it or this origin let
	/// go of it.
	MOQ_ANNOUNCE_KIND_ABSENT = 1,
}

/// An announce event from an origin: a path becoming present or absent.
#[repr(C)]
pub struct moq_announce_event {
	/// The covered prefix, relative to the origin, NOT NULL terminated
	pub prefix: *const c_char,
	/// The length in bytes of `prefix`.
	pub prefix_len: usize,

	/// Which event this is.
	pub kind: moq_announce_kind,

	/// The route serving the prefix. On `MOQ_ANNOUNCE_KIND_ABSENT` it carries the last
	/// advertised route.
	pub route: moq_route_info,
}

/// Where a session is in its lifecycle, reported by [moq_connection_state].
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_connection_phase {
	/// No connection has been established yet.
	MOQ_CONNECTION_PHASE_CONNECTING = 0,
	/// A connection is serving: its peer accepted the credential, or on moq-lite 03/04, which
	/// never answer it, the session stayed up 1s. A refused session never reaches this phase.
	MOQ_CONNECTION_PHASE_CONNECTED = 1,
	/// No connection is serving while the session redials.
	MOQ_CONNECTION_PHASE_DISCONNECTED = 2,
	/// The old connection serves while its replacement dials.
	MOQ_CONNECTION_PHASE_MIGRATING = 3,
	/// The session has stopped for good: the terminal snapshot.
	MOQ_CONNECTION_PHASE_CLOSED = 4,
}

/// The data of a phase with no live connection: [moq_connection_phase_data]'s `connecting`,
/// `disconnected`, and `closed`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_connection_offline {
	/// Zero, or the negative code of the latest failed dial, dropped connection, or terminal
	/// error, which [moq_error] and [moq_error_protocol] describe during the callback. A
	/// terminal zero is a clean close.
	pub failure: i32,
}

/// The data of `MOQ_CONNECTION_PHASE_CONNECTED`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_connection_connected {
	/// The live connection's negotiated draft name, backed by static storage.
	pub version: moq_string,
}

/// The data of `MOQ_CONNECTION_PHASE_MIGRATING`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct moq_connection_migrating {
	/// The serving connection's negotiated draft name, backed by static storage.
	pub version: moq_string,
	/// Zero, or the negative code of the replacement's latest failed dial, which [moq_error]
	/// and [moq_error_protocol] describe during the callback.
	pub failure: i32,
}

/// A [moq_connection_state]'s phase data: read only the member its `phase` names.
#[repr(C)]
#[derive(Clone, Copy)]
pub union moq_connection_phase_data {
	/// Set by `MOQ_CONNECTION_PHASE_CONNECTING`.
	pub connecting: moq_connection_offline,
	/// Set by `MOQ_CONNECTION_PHASE_CONNECTED`.
	pub connected: moq_connection_connected,
	/// Set by `MOQ_CONNECTION_PHASE_DISCONNECTED`.
	pub disconnected: moq_connection_offline,
	/// Set by `MOQ_CONNECTION_PHASE_MIGRATING`.
	pub migrating: moq_connection_migrating,
	/// Set by `MOQ_CONNECTION_PHASE_CLOSED`.
	pub closed: moq_connection_offline,
}

/// One coherent snapshot of a session's lifecycle, delivered to its `moq_state_callback`.
///
/// The struct is valid only during the callback, so copy what you keep.
#[repr(C)]
pub struct moq_connection_state {
	/// The lifecycle phase, which names the `data` member to read.
	pub phase: moq_connection_phase,
	/// How many connections have been established, including reconnects.
	pub connects: u64,
	/// The phase's own data.
	pub data: moq_connection_phase_data,
}

/// Statistics and version sampled from the same connection by [moq_session_snapshot].
#[repr(C)]
pub struct moq_connection_snapshot {
	/// Transport statistics, with per-metric availability flags.
	pub stats: moq_connection_stats,
	/// Negotiated draft name, backed by static storage valid for the process lifetime.
	pub version: moq_string,
}

/// A snapshot of connection statistics, filled in by [moq_session_stats].
///
/// Each metric has a `*_valid` flag: when `false`, the matching value is meaningless because
/// the transport backend doesn't report it (a `false` flag is NOT the same as a zero value).
/// Native QUIC reports every metric; the browser WebTransport reports few or none. Initialize
/// the struct to zero before the call; [moq_session_stats] overwrites every field.
#[repr(C)]
pub struct moq_connection_stats {
	/// Smoothed round-trip time, in microseconds.
	pub rtt_us: u64,
	/// Whether `rtt_us` is available in this sample.
	pub rtt_valid: bool,

	/// Estimated send bandwidth from the congestion controller, in bits per second.
	pub estimated_send_rate_bps: u64,
	/// Whether `estimated_send_rate_bps` is available in this sample.
	pub estimated_send_rate_valid: bool,

	/// Total bytes sent, including retransmissions and overhead.
	pub bytes_sent: u64,
	/// Whether `bytes_sent` is available in this sample.
	pub bytes_sent_valid: bool,

	/// Total bytes received, including duplicates and overhead.
	pub bytes_received: u64,
	/// Whether `bytes_received` is available in this sample.
	pub bytes_received_valid: bool,

	/// Total bytes lost (detected via retransmission or acknowledgement).
	pub bytes_lost: u64,
	/// Whether `bytes_lost` is available in this sample.
	pub bytes_lost_valid: bool,

	/// Total datagrams sent.
	pub packets_sent: u64,
	/// Whether `packets_sent` is available in this sample.
	pub packets_sent_valid: bool,

	/// Total datagrams received.
	pub packets_received: u64,
	/// Whether `packets_received` is available in this sample.
	pub packets_received_valid: bool,

	/// Total datagrams detected as lost.
	pub packets_lost: u64,
	/// Whether `packets_lost` is available in this sample.
	pub packets_lost_valid: bool,

	/// Total datagrams received for a subscription with no datagram track: one the session
	/// doesn't know, has ended, or whose answer it hasn't received.
	pub datagrams_unrouted: u64,
	/// Whether `datagrams_unrouted` is available: false on a version without datagrams.
	pub datagrams_unrouted_valid: bool,
}

impl From<&moq_net::session::Stats> for moq_connection_stats {
	fn from(stats: &moq_net::session::Stats) -> Self {
		// An Option<u64> becomes a (value, valid) pair; absent metrics report 0/false.
		fn split(value: Option<u64>) -> (u64, bool) {
			(value.unwrap_or(0), value.is_some())
		}

		let (rtt_us, rtt_valid) = split(stats.rtt.map(|d| d.as_micros() as u64));
		let (estimated_send_rate_bps, estimated_send_rate_valid) =
			split(stats.estimated_send_rate.map(moq_net::bandwidth::Rate::as_bps));
		let (bytes_sent, bytes_sent_valid) = split(stats.bytes_sent);
		let (bytes_received, bytes_received_valid) = split(stats.bytes_received);
		let (bytes_lost, bytes_lost_valid) = split(stats.bytes_lost);
		let (packets_sent, packets_sent_valid) = split(stats.packets_sent);
		let (packets_received, packets_received_valid) = split(stats.packets_received);
		let (packets_lost, packets_lost_valid) = split(stats.packets_lost);
		let (datagrams_unrouted, datagrams_unrouted_valid) = split(stats.datagrams_unrouted);

		Self {
			rtt_us,
			rtt_valid,
			estimated_send_rate_bps,
			estimated_send_rate_valid,
			bytes_sent,
			bytes_sent_valid,
			bytes_received,
			bytes_received_valid,
			bytes_lost,
			bytes_lost_valid,
			packets_sent,
			packets_sent_valid,
			packets_received,
			packets_received_valid,
			packets_lost,
			packets_lost_valid,
			datagrams_unrouted,
			datagrams_unrouted_valid,
		}
	}
}

/// Initialize the library with a log level.
///
/// This should be called before any other functions.
/// The log_level is a string: "error", "warn", "info", "debug", "trace"
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that level is a valid pointer to level_len bytes of data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_log_level(level: *const c_char, level_len: usize) -> i32 {
	ffi::enter(move || {
		match unsafe { ffi::parse_str(level, level_len)? } {
			"" => moq_tokio::Log::default(),
			level => moq_tokio::Log::new(Level::from_str(level)?),
		}
		.init()?;

		Ok(())
	})
}

/// Human-readable reason for the most recent failed call on the calling thread.
///
/// libmoq functions return only a negative code; this exposes the matching message
/// (including detail the code can't carry, e.g. which URL failed to parse or why a
/// decode failed). The string is only meaningful after a call returned a negative
/// code; check the code first.
///
/// Returns a NUL-terminated, UTF-8 pointer valid until the next libmoq call **on the
/// same thread**, or NULL if no error has been recorded on this thread. Copy it if you
/// need it to outlive the next call. Errors delivered through status callbacks carry
/// their code directly; read this from inside the callback to get their reason.
#[unsafe(no_mangle)]
pub extern "C" fn moq_error() -> *const c_char {
	ffi::last_error_ptr()
}

/// Structured protocol details for the most recent failed call on the calling thread.
///
/// When that failure was a session close or stream reset, writes the scope, verbatim
/// wire code, and recognized kind into `out` and returns 0. Returns a negative code
/// (and leaves `out` untouched) when the last error was not a protocol failure
/// (transport, not-found, a bad handle, ...). Do not parse [moq_error] for this.
///
/// The values are only meaningful after a call returned a negative code; check the
/// code first. Same lifetime as [moq_error]: overwritten by the next libmoq call on
/// this thread. Errors delivered through status callbacks are recorded before the
/// callback runs, so read this from inside the callback.
///
/// # Safety
/// - The caller must ensure that `out` is a valid pointer to a [moq_protocol_error].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_error_protocol(out: *mut moq_protocol_error) -> i32 {
	// Do not go through `enter`: a miss must not overwrite the last error we are inspecting.
	// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
	let out = match unsafe { ffi::out_ptr(out) } {
		Ok(out) => out,
		Err(err) => return err.code(),
	};
	let Some(protocol) = ffi::last_protocol() else {
		return Error::NotFound.code();
	};
	// SAFETY: `out_ptr` validated `out`, and the caller guarantees it is writable.
	unsafe { out.write(protocol) };
	0
}

/// What to do after the most recent failed call on the calling thread: ask the same source
/// again, find another route, or give up.
///
/// Returns a positive [moq_retry](crate::moq_retry) discriminant, or `MOQ_ERROR_NOT_FOUND`
/// when no error has been recorded on this thread. Same lifetime as [moq_error]: only
/// meaningful after a call returned a negative code, and read from inside a status callback
/// for the error it delivers.
/// A session close answers `MOQ_RETRY_SAME` whatever its code, so check
/// [moq_error_protocol] for an unauthorized close before reconnecting. A dial refused as
/// `MOQ_ERROR_UNAUTHORIZED` or `MOQ_ERROR_FORBIDDEN` answers `MOQ_RETRY_NEVER`, as does one that
/// can never work: a URL none of the client's transports dials, a refused GOAWAY redirect, or an
/// HTTP status the server settled on (such as `404`).
#[unsafe(no_mangle)]
pub extern "C" fn moq_error_retry() -> i32 {
	// Do not go through `enter`: a miss must not overwrite the last error we are inspecting.
	match ffi::last_retry() {
		Some(retry) => retry as i32,
		None => Error::NotFound.code(),
	}
}

/// The protocol version names this build offers by default, spelled the way
/// [moq_client_config]'s `versions` expects. Built once; the slices are valid for the life of
/// the process.
static VERSION_NAMES: std::sync::LazyLock<Vec<String>> =
	std::sync::LazyLock::new(|| moq_net::Versions::default().iter().map(|v| v.to_string()).collect());

/// List the protocol versions offered during the handshake by default.
///
/// Writes up to `count` names into `dst` and returns the total number available, which
/// may be larger than `count`. Pass a NULL `dst` with a zero `count` to size the array
/// first. Each name borrows a static string valid for the life of the process, so a
/// caller building a menu can hold them indefinitely.
///
/// Work-in-progress versions are omitted, since they are not advertised unless pinned;
/// a dial still accepts them by name.
///
/// Returns the total count on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` is either NULL with a zero `count`, or a valid
///   pointer to `count` writable [moq_string] values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_versions(dst: *mut moq_string, count: usize) -> i32 {
	ffi::enter(move || {
		let dst = unsafe { ffi::out_array(dst, count)? };
		for (index, name) in VERSION_NAMES.iter().enumerate().take(count) {
			unsafe {
				dst.add(index).write(moq_string {
					data: name.as_ptr().cast::<c_char>(),
					len: name.len(),
				});
			}
		}

		Ok(VERSION_NAMES.len())
	})
}

/// A [moq_subscription] with moq-net's defaults, whose `delay` states no minimum and a zero
/// max, which starts at the newest group and never waits for an older one. A NULL
/// subscription pointer or a zeroed struct means the same; start from this struct to change a
/// field.
///
/// Returned by value because there is nothing to fail.
#[unsafe(no_mangle)]
pub extern "C" fn moq_subscription_defaults() -> moq_subscription {
	moq_subscription {
		delay: moq_mux::container::Delay::default().into(),
		ranges: std::ptr::null(),
		ranges_len: 0,
	}
}

/// A duration as microseconds, saturating rather than wrapping.
fn micros(duration: std::time::Duration) -> u64 {
	duration.as_micros().min(u64::MAX as u128) as u64
}

/// Settings for [moq_session_connect], or NULL to dial with the defaults.
///
/// Zero it (`memset`, or a `{0}` initializer) and set only what you need: a
/// zeroed struct means the defaults throughout. That is why the knobs whose
/// default is not zero carry a `has_*` flag rather than being read directly. The
/// WebSocket fallback is on by default and the reconnect backoff starts at 200 ms.
/// A zeroed struct without these flags would silently turn both off.
///
/// New settings are appended to the end of this struct, and a zeroed one keeps
/// the previous behavior, so adding one does not disturb existing callers.
#[repr(C)]
pub struct moq_client_config {
	/// Protocol versions to offer during the handshake, most preferred first.
	/// NULL/0 offers everything this build supports. Names are spelled the way
	/// the CLI spells them (`moq-lite-05`, `moq-transport-22`); [moq_versions]
	/// lists what is on offer.
	pub versions: *const moq_string,
	/// The number of entries in `versions`.
	pub versions_len: usize,

	/// Local socket address to bind, or NULL for the wildcard address.
	pub bind: *const c_char,
	/// The length in bytes of `bind`.
	pub bind_len: usize,

	/// How long a dial may take before it gives up, or zero to wait forever.
	pub connect_timeout_us: u64,
	/// Whether `connect_timeout_us` is present.
	pub has_connect_timeout: bool,

	/// Happy Eyeballs: how long before the next address is also dialed.
	pub failover_delay_us: u64,
	/// Whether `failover_delay_us` is present.
	pub has_failover_delay: bool,

	/// Happy Eyeballs: how long the first family waits for the AAAA answer.
	pub resolution_delay_us: u64,
	/// Whether `resolution_delay_us` is present.
	pub has_resolution_delay: bool,

	/// Whether the WebSocket fallback may be raced, for a UDP-blocked network.
	/// Enabled unless you turn it off, hence the flag.
	pub websocket_enabled: bool,
	/// Whether `websocket_enabled` is present.
	pub has_websocket_enabled: bool,

	/// How long QUIC gets before the WebSocket fallback is also dialed.
	pub websocket_delay_us: u64,
	/// Whether `websocket_delay_us` is present.
	pub has_websocket_delay: bool,

	/// Accept any certificate. Development only: prefer `tls_fingerprints`,
	/// and pairing this with a fingerprint or a root is rejected at dial.
	pub tls_disable_verify: bool,

	/// Whether to trust the platform root store. Its default depends on the
	/// backend, so it needs the flag to distinguish "off" from "unset".
	pub tls_system_roots: bool,
	/// Whether `tls_system_roots` is present.
	pub has_tls_system_roots: bool,

	/// Extra root certificate paths to trust.
	pub tls_roots: *const moq_string,
	/// The number of entries in `tls_roots`.
	pub tls_roots_len: usize,

	/// SHA-256 certificate fingerprints to pin, hex encoded. The native
	/// equivalent of the browser's `serverCertificateHashes`.
	pub tls_fingerprints: *const moq_string,
	/// The number of entries in `tls_fingerprints`.
	pub tls_fingerprints_len: usize,

	/// SNI override, or NULL to use the host from the URL.
	pub tls_host_name: *const c_char,
	/// The length in bytes of `tls_host_name`.
	pub tls_host_name_len: usize,

	/// Client certificate and key paths for mTLS, or NULL for none.
	pub tls_cert: *const c_char,
	/// The length in bytes of `tls_cert`.
	pub tls_cert_len: usize,
	/// The client private key path for mTLS, or NULL for none.
	pub tls_key: *const c_char,
	/// The length in bytes of `tls_key`.
	pub tls_key_len: usize,

	/// The first reconnect delay in microseconds; zero retries at once.
	pub backoff_initial_us: u64,
	/// Whether `backoff_initial_us` is present.
	pub has_backoff_initial: bool,
	/// The factor by which the reconnect delay increases; 0 or 1 keeps it constant.
	pub backoff_multiplier: u32,
	/// Whether `backoff_multiplier` is present.
	pub has_backoff_multiplier: bool,
	/// The maximum reconnect delay in microseconds; zero retries at once. Absent caps it
	/// at 5s, and `backoff_max_unlimited` lifts the cap.
	pub backoff_max_us: u64,
	/// Whether `backoff_max_us` is present.
	pub has_backoff_max: bool,
	/// How long reconnection keeps trying before giving up for good; zero gives up at the
	/// first failure. Absent never gives up.
	pub backoff_timeout_us: u64,
	/// Whether `backoff_timeout_us` is present.
	pub has_backoff_timeout: bool,

	/// QUIC transport tuning. The WebSocket fallback takes only the stream cap, idle
	/// timeout, and PING interval.
	pub quic_max_streams: u64,
	/// Whether `quic_max_streams` is present.
	pub has_quic_max_streams: bool,
	/// The idle timeout in microseconds; zero turns idle expiry off. Present, it
	/// governs the WebSocket fallback too; absent keeps each transport's own default,
	/// which [moq_idle_timeout_defaults] reports.
	pub quic_idle_timeout_us: u64,
	/// Whether `quic_idle_timeout_us` is present.
	pub has_quic_idle_timeout: bool,
	/// The QUIC PING interval in microseconds; zero or absent derives it from
	/// the effective idle timeout, so the defaults leave it absent.
	pub quic_ping_interval_us: u64,
	/// Whether `quic_ping_interval_us` is present.
	pub has_quic_ping_interval: bool,
	/// Generic segmentation offload and path MTU discovery. Both default to the
	/// backend's choice, so both need their flag.
	pub quic_gso: bool,
	/// Whether `quic_gso` is present.
	pub has_quic_gso: bool,
	/// Whether QUIC may discover the path MTU.
	pub quic_mtu_discovery: bool,
	/// Whether `quic_mtu_discovery` is present.
	pub has_quic_mtu_discovery: bool,

	/// Congestion control algorithm name (`kbr`, `bbr`, `cubic`, or `unlimited`), or NULL for the default, KBR.
	pub quic_congestion_control: *const c_char,
	/// The length in bytes of `quic_congestion_control`.
	pub quic_congestion_control_len: usize,

	/// Directory, which must exist, to write qlog traces into, or NULL for none.
	pub quic_qlog: *const c_char,
	/// The length in bytes of `quic_qlog`.
	pub quic_qlog_len: usize,

	/// Danger: write TLS session secrets to the file `SSLKEYLOGFILE` names, for
	/// decrypting a capture. Off when false; on without `SSLKEYLOGFILE` fails the dial.
	pub quic_keylog: bool,

	/// Your own `name/version` product tokens, space-separated, advertised in SETUP
	/// ahead of this library's (`my-app/1.0 libmoq/0.7.0 moq-net-rs/0.3.10`), or NULL for none.
	pub implementation: *const c_char,
	/// The length in bytes of `implementation`.
	pub implementation_len: usize,

	/// Credentials every dial presents, or NULL for none. The first is the connection
	/// credential, sent in SETUP and, while an offered version can't carry it there (lite
	/// before 07), as the URL's `?jwt=`; each other token widens the grant over in-band
	/// AUTH. A `?jwt=` already in the URL stays the connection credential, and then every
	/// token rides AUTH. An empty token fails the dial.
	pub tokens: *const moq_string,
	/// The number of entries in `tokens`.
	pub tokens_len: usize,

	/// Dial once instead of redialing with backoff whenever the transport drops; the
	/// transport's close then ends the session. False redials.
	pub once: bool,

	/// Lift the cap on the reconnect delay, which then grows without bound. Refused
	/// with `has_backoff_max`.
	pub backoff_max_unlimited: bool,
}

/// The settings [moq_session_connect] dials with when given NULL.
///
/// Behaviorally the same as a zeroed struct, so this is for display rather than
/// for dialing: a settings UI can show the real numbers instead of hardcoding
/// ones that go stale when a default is retuned. The knobs whose default depends
/// on the backend (GSO, path MTU discovery, congestion control, the TLS root
/// store) come back with their `has_*` flag false, since there is no single value
/// to report. The idle timeout comes back absent too, since its default differs per
/// transport and a present value governs both; [moq_idle_timeout_defaults] reports
/// each.
///
/// Returned by value because there is nothing to fail: no handle to look up and
/// no pointer to reject. Prefer a zeroed struct when you only mean to set a knob
/// or two, and this when you want to read the numbers.
#[unsafe(no_mangle)]
pub extern "C" fn moq_client_defaults() -> moq_client_config {
	// SAFETY: every field is a scalar or a raw pointer, so all-zero is a valid
	// value, and it is the one that means "unset" throughout.
	let mut dst: moq_client_config = unsafe { std::mem::zeroed() };

	// A panic here would have no way to report itself, so fall back to the zeroed
	// struct: it is what "the defaults" means to a dial anyway, and only the
	// reported numbers would be wrong.
	let filled = std::panic::catch_unwind(|| {
		let mut dst: moq_client_config = unsafe { std::mem::zeroed() };
		let config = crate::client::Config::default();

		let connect = config.connect.resolve();
		dst.connect_timeout_us = micros(connect.timeout.unwrap_or_default());
		dst.has_connect_timeout = true;
		dst.failover_delay_us = micros(connect.race);
		dst.has_failover_delay = true;
		dst.resolution_delay_us = micros(connect.resolution_delay);
		dst.has_resolution_delay = true;

		let websocket = config.connect.websocket.resolve();
		dst.websocket_enabled = websocket.enabled;
		dst.has_websocket_enabled = true;
		dst.websocket_delay_us = micros(websocket.delay);
		dst.has_websocket_delay = true;

		dst.backoff_initial_us = micros(config.connect.backoff.initial());
		dst.has_backoff_initial = true;
		dst.backoff_multiplier = config.connect.backoff.multiplier;
		dst.has_backoff_multiplier = true;
		match config.connect.backoff.max() {
			Some(max) => {
				dst.backoff_max_us = micros(max);
				dst.has_backoff_max = true;
			}
			None => dst.backoff_max_unlimited = true,
		}
		if let Some(timeout) = config.connect.backoff.timeout() {
			dst.backoff_timeout_us = micros(timeout);
			dst.has_backoff_timeout = true;
		}

		let quic = config.quic.resolve();
		dst.quic_max_streams = quic.max_streams;
		dst.has_quic_max_streams = true;
		// The idle timeout stays absent: QUIC and the WebSocket fallback each keep their own.
		if let Some(interval) = quic.ping_interval {
			dst.quic_ping_interval_us = micros(interval);
			dst.has_quic_ping_interval = true;
		}

		dst
	});

	if let Ok(value) = filled {
		dst = value;
	}

	dst
}

/// The idle timeout each transport uses while `has_quic_idle_timeout` is false.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct moq_idle_timeouts {
	/// Over QUIC, in microseconds.
	pub quic_us: u64,
	/// Over QMux (WebSocket, TCP, TLS, and Unix sockets), in microseconds.
	pub qmux_us: u64,
}

/// The idle timeout each transport defaults to, for a settings UI to show without
/// setting `quic_idle_timeout_us`, which would apply one value to both.
#[unsafe(no_mangle)]
pub extern "C" fn moq_idle_timeout_defaults() -> moq_idle_timeouts {
	moq_idle_timeouts {
		quic_us: micros(moq_tokio::quic::DEFAULT_IDLE_TIMEOUT),
		qmux_us: micros(moq_tokio::quic::DEFAULT_QMUX_IDLE_TIMEOUT),
	}
}

/// Resolve handles under the global lock, prepare the client without it, then insert
/// the ready session under a short second lock.
unsafe fn connect_session(
	url: *const c_char,
	url_len: usize,
	config: *const moq_client_config,
	origin_publish: u32,
	origin_consume: u32,
	on_state: ffi::moq_state_callback,
	user_data: *mut c_void,
) -> Result<crate::Id, Error> {
	let url = ffi::parse_url(url, url_len)?;
	let origin_publish = ffi::parse_id_optional(origin_publish)?;
	let origin_consume = ffi::parse_id_optional(origin_consume)?;

	// Parse before taking the lock: it validates, and a rejected value should not
	// have blocked every other call while it was being read.
	let config = unsafe { crate::parse_client(config.as_ref())? };

	let (publish, consume) = {
		let state = State::lock();
		let publish = origin_publish.map(|id| state.origin.get(id)).transpose()?.cloned();
		let consume = origin_consume.map(|id| state.origin.get(id)).transpose()?.cloned();
		(publish, consume)
	};

	let callback = unsafe { ffi::OnState::new(user_data, on_state)? };
	let request = Connect {
		config,
		url,
		publish,
		consume,
		callback,
	}
	.prepare()?;

	State::lock().session.connect(request)
}

/// Start establishing a connection to a MoQ server.
///
/// Takes origin handles, which are used for publishing and consuming broadcasts respectively.
/// - Any broadcasts in `origin_publish` will be announced to the server.
/// - Any broadcasts announced by the server will be available in `origin_consume`.
/// - If an origin handle is 0, that functionality is completely disabled.
///
/// This may be called multiple times to connect to different servers.
/// Origins can be shared across sessions, useful for fanout or relaying.
///
/// Pass NULL for `config` to dial with the defaults. Fill in a
/// [moq_client_config] to pin a protocol version, adjust TLS trust, or tune the
/// transport; it is read during the call and not retained, so the same one can
/// dial any number of sessions.
///
/// Returns a non-zero handle to the session on success, or a negative code on (immediate) failure.
/// You should call [moq_session_close], even on error, to free up resources.
///
/// Once connected, the session reconnects automatically with exponential backoff if the
/// connection drops. Until the peer has accepted a session's credential or drained a session with a GOAWAY
/// (or, on moq-lite 03/04, which never answer it, a session stayed up 1s), a
/// failed dial or a closed session, such as a refused credential, ends it instead, with that error as the terminal
/// snapshot's failure. Published broadcasts are re-announced and consumers re-subscribed on
/// each reconnect, since the origins outlive the underlying connection.
///
/// `on_state` receives a [moq_connection_state] whenever the lifecycle changes: each
/// connect, drop, migration, and failed dial, carrying the phase with its data and the
/// connect count. Changes that land together arrive as one snapshot.
///
/// The last call has phase `MOQ_CONNECTION_PHASE_CLOSED`, with `data.closed.failure` zero after
/// [moq_session_close], or the negative code of the failed first dial or of the failure that
/// made reconnecting give up. By then the
/// session handle is already released, and `on_state` and `user_data` are never touched
/// again, so that terminal snapshot is the point to release `user_data`. It fires even
/// after [moq_session_close], so do not free `user_data` on the close call itself.
///
/// # Safety
/// - The caller must ensure that url is a valid pointer to url_len bytes of data.
/// - `config` must be NULL, or an aligned, readable [moq_client_config]. Every
///   non-NULL pointer inside it must be valid for its paired length, and all of
///   them must stay alive for the duration of this call: the config is read
///   here, not copied by whoever filled it in.
/// - The caller must keep `user_data` valid until the terminal `on_state` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_connect(
	url: *const c_char,
	url_len: usize,
	config: *const moq_client_config,
	origin_publish: u32,
	origin_consume: u32,
	on_state: ffi::moq_state_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || unsafe {
		connect_session(
			url,
			url_len,
			config,
			origin_publish,
			origin_consume,
			on_state,
			user_data,
		)
	})
}

/// Request that a session shut down.
///
/// Returns immediately: zero on success, or a negative code if the session is
/// unknown or already closing. Does NOT free `user_data`. The session's
/// `on_state` callback still fires once more with its terminal snapshot once the
/// close has reached the peer, after at most a second of draining, and that final
/// callback is where `user_data` should be released. Safe to call from any thread,
/// including from within `on_state`.
#[unsafe(no_mangle)]
pub extern "C" fn moq_session_close(session: u32) -> i32 {
	ffi::enter(move || {
		let session = ffi::parse_id(session)?;
		State::lock().session.close(session)
	})
}

/// Snapshot the current connection statistics for a session.
///
/// Fills `dst` with a point-in-time view of the underlying QUIC/WebTransport connection
/// (RTT, bandwidth estimates, byte/packet counters). Each metric carries a `*_valid` flag
/// since availability depends on the transport backend; see [moq_connection_stats].
///
/// Returns zero on success, or a negative code on failure: the session handle is unknown, or
/// the session is currently reconnecting and has no live connection (in which case `dst` is
/// left untouched). Safe to call repeatedly to poll stats over the life of the session.
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_connection_stats] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_stats(session: u32, dst: *mut moq_connection_stats) -> i32 {
	ffi::enter(move || {
		let session = ffi::parse_id(session)?;
		let dst = unsafe { ffi::out_ptr(dst)? };
		let stats = State::lock().session.stats(session)?;
		unsafe { dst.write(moq_connection_stats::from(&stats)) };
		Ok(())
	})
}

/// Snapshot statistics and the negotiated version from the same live connection.
///
/// Returns zero on success, or a negative code when the handle is unknown or offline
/// between reconnects. On failure, `dst` is untouched. The version string points at
/// static storage valid for the process lifetime and must not be freed.
///
/// # Safety
/// - `dst` must point at a writable [moq_connection_snapshot] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_snapshot(session: u32, dst: *mut moq_connection_snapshot) -> i32 {
	ffi::enter(move || {
		let session = ffi::parse_id(session)?;
		let dst = unsafe { ffi::out_ptr(dst)? };
		let (stats, version) = State::lock().session.snapshot(session)?;
		let name = version.as_str();
		unsafe {
			dst.write(moq_connection_snapshot {
				stats: moq_connection_stats::from(&stats),
				version: moq_string {
					data: name.as_ptr().cast::<c_char>(),
					len: name.len(),
				},
			})
		};
		Ok(())
	})
}

/// Settings for [moq_server_listen].
///
/// Zero it and set only what you need; new settings are appended, and a zeroed
/// one keeps the previous behavior. TLS is required: set `tls_cert` and `tls_key`,
/// or `tls_generate`.
#[repr(C)]
pub struct moq_server_config {
	/// Address to bind, e.g. `[::]:443`, `127.0.0.1:0`, or `localhost:4443`; NULL
	/// for `[::]:443`. A port of 0 picks one; read it back with [moq_server_addr].
	pub bind: *const c_char,
	/// The length in bytes of `bind`.
	pub bind_len: usize,

	/// Certificate chain paths (PEM), paired with `tls_key`.
	pub tls_cert: *const moq_string,
	/// The number of entries in `tls_cert`.
	pub tls_cert_len: usize,

	/// Private key paths (PEM), paired with `tls_cert`.
	pub tls_key: *const moq_string,
	/// The number of entries in `tls_key`.
	pub tls_key_len: usize,

	/// Hostnames to generate a self-signed certificate for. Clients must pin its
	/// fingerprint ([moq_server_fingerprints]) or disable verification.
	pub tls_generate: *const moq_string,
	/// The number of entries in `tls_generate`.
	pub tls_generate_len: usize,

	/// Danger: write TLS session secrets to the file `SSLKEYLOGFILE` names, for
	/// decrypting a capture. Off when false; on without `SSLKEYLOGFILE` fails the listen.
	pub quic_keylog: bool,

	/// Your own `name/version` product tokens, advertised in SETUP ahead of this
	/// library's, like [moq_client_config]'s `implementation`. NULL for none.
	pub implementation: *const c_char,
	/// The length in bytes of `implementation`.
	pub implementation_len: usize,

	/// Protocol versions to accept, spelled like [moq_versions]; empty accepts every supported one.
	pub versions: *const moq_string,
	/// The number of entries in `versions`.
	pub versions_len: usize,

	/// QUIC tuning, as in [moq_client_config]: each value applies only with its `has_*` flag,
	/// and a NULL string leaves its knob at the default.
	pub quic_max_streams: u64,
	/// Whether `quic_max_streams` is set.
	pub has_quic_max_streams: bool,
	/// The QUIC idle timeout in microseconds; zero turns idle expiry off, and absent
	/// uses 10s.
	pub quic_idle_timeout_us: u64,
	/// Whether `quic_idle_timeout_us` is set.
	pub has_quic_idle_timeout: bool,
	/// The QUIC PING interval in microseconds; zero derives it from the idle timeout.
	pub quic_ping_interval_us: u64,
	/// Whether `quic_ping_interval_us` is set.
	pub has_quic_ping_interval: bool,
	/// Whether to use UDP generic segmentation offload.
	pub quic_gso: bool,
	/// Whether `quic_gso` is set.
	pub has_quic_gso: bool,
	/// Whether to run path MTU discovery.
	pub quic_mtu_discovery: bool,
	/// Whether `quic_mtu_discovery` is set.
	pub has_quic_mtu_discovery: bool,
	/// The congestion controller, as in [moq_client_config], or NULL for the default.
	pub quic_congestion_control: *const c_char,
	/// The length in bytes of `quic_congestion_control`.
	pub quic_congestion_control_len: usize,
	/// A directory, which must exist, to write qlog traces into, or NULL for none.
	pub quic_qlog: *const c_char,
	/// The length in bytes of `quic_qlog`.
	pub quic_qlog_len: usize,
}

/// Build the listener `config` describes, binding its socket.
///
/// # Safety
/// - Every non-NULL pointer in `config` must be valid for its length.
pub(crate) unsafe fn parse_server(config: &moq_server_config) -> Result<moq_tokio::Server, Error> {
	let mut server = moq_tokio::server::Config::default();
	let prefix = unsafe { ffi::parse_str_optional(config.implementation, config.implementation_len)? };
	server.implementation = Some(crate::client::implementation(prefix)?);
	let listen = &mut server.listen;
	if let Some(bind) = unsafe { ffi::parse_str_optional(config.bind, config.bind_len)? } {
		let bind = moq_tokio::listen::Bind::from_str(bind)
			.map_err(|_| Error::InvalidConfig(format!("invalid bind address: {bind}")))?;
		listen.bind = Some(bind);
	}
	listen.tls.cert = unsafe { ffi::parse_strings(config.tls_cert, config.tls_cert_len)? }
		.into_iter()
		.map(Into::into)
		.collect();
	listen.tls.key = unsafe { ffi::parse_strings(config.tls_key, config.tls_key_len)? }
		.into_iter()
		.map(Into::into)
		.collect();
	listen.tls.generate = unsafe { ffi::parse_strings(config.tls_generate, config.tls_generate_len)? };
	listen.version =
		crate::client::parse_versions(&unsafe { ffi::parse_strings(config.versions, config.versions_len)? })?;

	server.quic = unsafe {
		crate::client::Quic {
			max_streams: config.has_quic_max_streams.then_some(config.quic_max_streams),
			idle_timeout_us: config.has_quic_idle_timeout.then_some(config.quic_idle_timeout_us),
			ping_interval_us: config.has_quic_ping_interval.then_some(config.quic_ping_interval_us),
			gso: config.has_quic_gso.then_some(config.quic_gso),
			mtu_discovery: config.has_quic_mtu_discovery.then_some(config.quic_mtu_discovery),
			congestion_control: ffi::parse_str_optional(
				config.quic_congestion_control,
				config.quic_congestion_control_len,
			)?,
			qlog: ffi::parse_str_optional(config.quic_qlog, config.quic_qlog_len)?,
			keylog: config.quic_keylog,
		}
	}
	.parse()?;
	server.init().map_err(|err| Error::InvalidConfig(err.to_string()))
}

/// Listen for incoming sessions.
///
/// Binds before returning, so a bad address or certificate fails here with a reason in
/// [moq_error]. Returns a non-zero server handle on success, or a negative code on failure.
///
/// `on_request` is called with a positive session request handle for each incoming
/// session, then exactly once more with a terminal code: `0` (stopped cleanly, including
/// after [moq_server_close]) or a negative error. After the terminal (`<= 0`) callback,
/// `user_data` is never touched again, so release it there. Answer each request with
/// [moq_session_request_accept], [moq_session_request_reject], or [moq_session_request_free].
///
/// # Safety
/// - `config` must point at a readable [moq_server_config] whose non-NULL pointers are
///   valid for their paired lengths during this call.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_request` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_server_listen(
	config: *const moq_server_config,
	on_request: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;
		let on_request = unsafe { ffi::OnStatus::new(user_data, on_request)? };
		// Bind without the global lock: resolving and loading certificates can be slow.
		let server = unsafe { parse_server(config)? };
		State::lock().server.listen(server, on_request)
	})
}

/// The address a server bound, e.g. `127.0.0.1:4443`.
///
/// The destination borrows the server's storage, valid until its terminal
/// `on_request` callback. Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable [moq_string].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_server_addr(server: u32, dst: *mut moq_string) -> i32 {
	ffi::enter(move || {
		let server = ffi::parse_id(server)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().server.addr(server)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// The SHA-256 fingerprints of the server's certificates, hex encoded.
///
/// Pin these on a client (`tls_fingerprints` in [moq_client_config], or a browser's
/// `serverCertificateHashes`) to trust a generated certificate. Writes up to `count`
/// into `dst` and returns the total number available; pass a NULL `dst` with a zero
/// `count` to size the array first. Each string borrows the server's storage, valid
/// until its terminal `on_request` callback.
///
/// Returns the total count on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must be NULL with a zero `count`, or point to `count` writable [moq_string] values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_server_fingerprints(server: u32, dst: *mut moq_string, count: usize) -> i32 {
	ffi::enter(move || {
		let server = ffi::parse_id(server)?;
		let dst = unsafe { ffi::out_array(dst, count)? };
		let fingerprints = State::lock().server.fingerprints(server)?;
		for (index, fingerprint) in fingerprints.iter().copied().enumerate().take(count) {
			unsafe { dst.add(index).write(fingerprint) };
		}
		Ok(fingerprints.len())
	})
}

/// Stop listening.
///
/// Returns immediately: zero on success, or a negative code if the server is unknown or
/// already closing. Sessions already accepted keep running. The `on_request` callback
/// still fires once more with a terminal `0` after the sockets are released, so the
/// address can be bound again from there; release `user_data` in that callback.
#[unsafe(no_mangle)]
pub extern "C" fn moq_server_close(server: u32) -> i32 {
	ffi::enter(move || {
		let server = ffi::parse_id(server)?;
		State::lock().server.close(server)
	})
}

/// The path of a session request, without the query, or empty for the root.
///
/// The destination borrows the request's storage: copy it out before accept,
/// reject, or [moq_session_request_free]. Returns a zero on success, or a negative
/// code on failure.
///
/// # Safety
/// - `dst` must point at a writable [moq_string].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_request_path(request: u32, dst: *mut moq_string) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().server.request_path(request)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// The query of a session request without the leading `?`, or a NULL `data` if it has none.
///
/// Where a token usually rides. The destination borrows the request's storage, like
/// [moq_session_request_path]. Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable [moq_string].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_request_query(request: u32, dst: *mut moq_string) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().server.request_query(request)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// The implementation the client advertised in its SETUP, such as
/// `libmoq/0.7.0 moq-net-rs/0.3.10`, or a NULL `data` if it advertised none.
///
/// Peer-controlled: use it for logs and rollout counts, never to authorize. The
/// destination borrows the request's storage, like [moq_session_request_path].
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable [moq_string].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_request_peer_implementation(request: u32, dst: *mut moq_string) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().server.request_peer_implementation(request)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Accept a session request, completing the MoQ handshake.
///
/// Takes origin handles like [moq_session_connect]: broadcasts in `origin_publish` are
/// announced to the peer, and broadcasts the peer announces land in `origin_consume`.
/// An origin handle of 0 disables that direction.
///
/// Consumes the request handle on success and returns a non-zero session handle, or a
/// negative code on failure (leaving the request unanswered). The session works with every
/// `moq_session_*` call; stats and bandwidth report offline until the handshake completes.
///
/// `on_state` reports the lifecycle like [moq_session_connect]'s: one connected snapshot
/// once the handshake completes, since an accepted session is a single connection that
/// never reconnects, then the terminal closed snapshot. Its `data.closed.failure` is zero only after
/// [moq_session_close], and otherwise the negative code of a failed handshake or the
/// peer's close; read [moq_error_protocol] during the callback for the peer's close code.
///
/// # Safety
/// - The caller must keep `user_data` valid until the terminal `on_state` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_request_accept(
	request: u32,
	origin_publish: u32,
	origin_consume: u32,
	on_state: ffi::moq_state_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let origin_publish = ffi::parse_id_optional(origin_publish)?;
		let origin_consume = ffi::parse_id_optional(origin_consume)?;
		let callback = unsafe { ffi::OnState::new(user_data, on_state)? };

		let mut state = State::lock();
		let publish = origin_publish.map(|id| state.origin.get(id)).transpose()?.cloned();
		let consume = origin_consume.map(|id| state.origin.get(id)).transpose()?.cloned();
		let request = state.server.request_take(request)?;
		state.session.accept(request, publish, consume, callback)
	})
}

/// Reject a session request with an HTTP-style status code.
///
/// 401 and 403 are sent as the protocol's unauthorized close; every other code is sent
/// as an application error. Consumes the request handle. Returns a zero on success, or
/// a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_session_request_reject(request: u32, code: u16) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let request = State::lock().server.request_take(request)?;
		let reject = match code {
			401 | 403 => moq_net::SessionError::Unauthorized,
			code => moq_net::SessionError::App(code),
		};
		request.reject(reject);
		Ok::<_, Error>(())
	})
}

/// Free a session request without accepting or rejecting it.
///
/// Dropping the request closes the session. Returns a zero on success, or a negative
/// code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_session_request_free(request: u32) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		State::lock().server.request_take(request)?;
		Ok(())
	})
}

/// Create an origin for publishing broadcasts.
///
/// Origins contain any number of broadcasts addressed by path.
/// The same broadcast can be published to multiple origins under different paths.
///
/// [moq_origin_announced] can be used to discover broadcasts published to this origin.
/// This is extremely useful for discovering what is available on the server to [moq_origin_request].
///
/// Returns a non-zero handle to the origin on success.
#[unsafe(no_mangle)]
pub extern "C" fn moq_origin_create() -> i32 {
	unsafe { moq_origin_create_with(std::ptr::null()) }
}

/// [moq_origin_create] with a config, such as `proxy` for an origin that relays between sessions.
///
/// Returns a non-zero handle to the origin on success.
///
/// # Safety
/// `config` may be NULL for the default, or must point at a readable [moq_origin_config].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_origin_create_with(config: *const moq_origin_config) -> i32 {
	ffi::enter(move || {
		let mut origin = moq_net::origin::Config::default();
		if let Some(config) = unsafe { config.as_ref() } {
			origin.proxy = config.proxy;
		}
		State::lock().origin.create(origin)
	})
}

/// Create a route at exactly `path` on an origin, owning a new broadcast to fill.
///
/// Returns a positive route handle, or a negative code on failure. [moq_route_broadcast]
/// gives the broadcast handle to fill with the `moq_publish_*` functions. The route is
/// visible at once unless `options` sets `hidden`: a hidden route is invisible and
/// unroutable, on this origin and its peers alike, until [moq_route_announce], so create
/// it hidden to fill the catalog first. NULL `options` is the default.
///
/// Hold the route while the broadcast should stay announced: [moq_route_free] retracts it,
/// and [moq_publish_close] ends both.
///
/// # Safety
/// - The caller must ensure that path is a valid pointer to path_len bytes of data.
/// - `options` may be NULL, or must point at a readable [moq_route_options] with a readable identity record if present.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_origin_route(
	origin: u32,
	path: *const c_char,
	path_len: usize,
	options: *const moq_route_options,
) -> i32 {
	ffi::enter(move || {
		let origin = ffi::parse_id(origin)?;
		let path = unsafe { ffi::parse_str(path, path_len)? };
		let (options, visible) = unsafe { parse_exact_route_options(options)? };
		let mut state = State::lock();
		let route = state.origin.route(origin, path, options)?;
		state.exact_route(route, visible)
	})
}

/// Claim `prefix` on an origin, serving the requests beneath it.
///
/// A claim covers `prefix` and every path beneath it (the empty prefix claims
/// every path). A service that only serves some of them advertises the
/// covering prefix and rejects the rest as they are requested. NULL `options` is the
/// default.
///
/// `on_request` is required: a NULL callback is refused before the claim is advertised.
/// It is invoked with a positive request handle for each pending broadcast (answer it with
/// [moq_broadcast_request_serve], [moq_broadcast_request_route], or
/// [moq_broadcast_request_reject]), then exactly once more with a terminal code: `0`
/// (stopped cleanly, after [moq_claim_free] or the origin closing) or a negative error.
/// After the terminal (`<= 0`) callback, `user_data` is never touched again.
///
/// Returns a positive claim handle on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that prefix is a valid pointer to prefix_len bytes of data.
/// - `options` may be NULL, or must point at a readable [moq_route_options] with a readable identity record if present.
/// - `on_request` must be non-NULL; a missing callback is refused before the claim is advertised.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_request` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_origin_claim(
	origin: u32,
	prefix: *const c_char,
	prefix_len: usize,
	options: *const moq_route_options,
	on_request: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let origin = ffi::parse_id(origin)?;
		let prefix = unsafe { ffi::parse_str(prefix, prefix_len)? };
		let options = unsafe { parse_route_options(options)? };
		let on_request = unsafe { ffi::OnStatus::new(user_data, on_request)? };
		State::lock().origin.claim(origin, prefix, options, on_request)
	})
}

/// The broadcast a route owns, to fill with the `moq_publish_*` functions.
///
/// Returns the same positive broadcast handle on every call, or a negative code:
/// `MOQ_ERROR_NOT_FOUND` once [moq_publish_close] ended the broadcast.
#[unsafe(no_mangle)]
pub extern "C" fn moq_route_broadcast(route: u32) -> i32 {
	ffi::enter(move || {
		let route = ffi::parse_id(route)?;
		State::lock().origin.route_broadcast(route)
	})
}

/// The stream a route serves, as a new identity handle the caller frees with
/// [moq_identity_free].
///
/// Minted at creation unless the options named one, including for a route from
/// [moq_broadcast_request_route]. Withdrawing and announcing again keep it.
///
/// Returns a non-zero identity handle on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_route_identity(route: u32) -> i32 {
	ffi::enter(move || {
		let route = ffi::parse_id(route)?;
		State::lock().origin.route_identity(route)
	})
}

/// Make a route visible, or keep it so.
///
/// A route from [moq_broadcast_request_route] also releases the requesters waiting on its
/// path through the claim, which resolve the route afresh. Fails once its broadcast closed,
/// and when a request's route can never announce because the request was released or its
/// claim retracted meanwhile, or would cost more than its visible claim at the claim's own
/// prefix.
///
/// Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_route_announce(route: u32) -> i32 {
	ffi::enter(move || {
		let route = ffi::parse_id(route)?;
		State::lock().origin.route_with(route, |route| route.announce())
	})
}

/// Hide a route from everyone, keeping its broadcast and identity.
///
/// Local consumers and peers alike stop discovering and requesting it; tracks already in
/// flight carry on, and [moq_route_announce] brings the same stream back.
/// Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_route_withdraw(route: u32) -> i32 {
	ffi::enter(move || {
		let route = ffi::parse_id(route)?;
		State::lock().origin.route_with(route, |route| {
			route.withdraw();
			Ok(())
		})
	})
}

/// Re-price a route in place: lower wins among routes covering the same prefix.
///
/// A hidden route keeps the price for when it next announces. Fails once its broadcast
/// closed, and when a job's route would cost more than its visible claim at the claim's own
/// prefix. Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_route_set_cost(route: u32, cost: u64) -> i32 {
	ffi::enter(move || {
		let route = ffi::parse_id(route)?;
		State::lock().origin.route_with(route, |route| route.set_cost(cost))
	})
}

/// Swap the credential a route's announcing request carries, renewing that request in place.
///
/// `credential` is a [crate::moq_session_credential] handle, or zero to announce under the
/// session's scope. Only the session it was minted on carries it, a dialed one across every
/// reconnect; any other session announces the route under its own scope. The route keeps
/// its own reference, so the handle can be freed after this call. Fails, keeping the
/// route's credential as it was, once its broadcast closed or the origin's background task
/// stopped. Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_route_set_auth(route: u32, credential: u32) -> i32 {
	ffi::enter(move || {
		let route = ffi::parse_id(route)?;
		let credential = ffi::parse_id_optional(credential)?;
		let state = State::lock();
		let credential = credential.map(|id| state.auth.credential(id)).transpose()?;
		state.origin.route_with(route, |route| route.set_auth(credential))
	})
}

/// Release a route handle, retracting the route.
///
/// The broadcast handle stays the caller's until [moq_publish_close].
///
/// Returns zero on success, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_route_free(route: u32) -> i32 {
	ffi::enter(move || {
		let route = ffi::parse_id(route)?;
		// Dropped outside the lock: retracting refuses a job's waiting requesters.
		let route = State::lock().origin.route_take(route)?;
		drop(route);
		Ok(())
	})
}

/// The stream a claim serves, as a new identity handle the caller frees with
/// [moq_identity_free].
///
/// Minted at creation unless the options named one, and kept whatever its jobs do.
///
/// Returns a non-zero identity handle on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_claim_identity(claim: u32) -> i32 {
	ffi::enter(move || {
		let claim = ffi::parse_id(claim)?;
		State::lock().origin.claim_identity(claim)
	})
}

/// Make a claim visible, or keep it so.
///
/// Fails, staying hidden, when the claim would cost less than a visible job's route at its
/// own prefix. Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_claim_announce(claim: u32) -> i32 {
	ffi::enter(move || {
		let claim = ffi::parse_id(claim)?;
		State::lock().origin.claim_with(claim, |claim| claim.announce())
	})
}

/// Hide a claim from everyone, keeping its identity.
///
/// Requests beneath it are rejected meanwhile, and [moq_claim_announce] brings it back.
/// Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_claim_withdraw(claim: u32) -> i32 {
	ffi::enter(move || {
		let claim = ffi::parse_id(claim)?;
		State::lock().origin.claim_with(claim, |claim| {
			claim.withdraw();
			Ok(())
		})
	})
}

/// Re-price a claim in place: lower wins among routes covering the same prefix.
///
/// A hidden claim keeps the price for when it next announces. Fails when the claim would cost
/// less than a visible job's route at its own prefix. Returns zero on success, or a negative
/// code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_claim_set_cost(claim: u32, cost: u64) -> i32 {
	ffi::enter(move || {
		let claim = ffi::parse_id(claim)?;
		State::lock().origin.claim_with(claim, |claim| claim.set_cost(cost))
	})
}

/// Swap the credential a claim's announcing request carries, renewing that request in place.
///
/// `credential` is a [crate::moq_session_credential] handle, or zero to announce under the
/// session's scope. Only the session it was minted on carries it, a dialed one across every
/// reconnect; any other session announces the claim under its own scope. The claim keeps
/// its own reference, so the handle can be freed after this call. Fails, keeping the
/// claim's credential as it was, once the origin's background task stopped. Returns zero on
/// success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_claim_set_auth(claim: u32, credential: u32) -> i32 {
	ffi::enter(move || {
		let claim = ffi::parse_id(claim)?;
		let credential = ffi::parse_id_optional(credential)?;
		let state = State::lock();
		let credential = credential.map(|id| state.auth.credential(id)).transpose()?;
		state.origin.claim_with(claim, |claim| claim.set_auth(credential))
	})
}

/// Release a claim handle, retracting the claim.
///
/// Requests not yet delivered are rejected, and its `on_request` callback fires once more
/// with a terminal `0`, which is where `user_data` should be released.
///
/// Returns zero on success, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_claim_free(claim: u32) -> i32 {
	ffi::enter(move || {
		let claim = ffi::parse_id(claim)?;
		// Dropped outside the lock: retracting refuses the requests still waiting.
		let claim = State::lock().origin.claim_take(claim)?;
		drop(claim);
		Ok(())
	})
}

/// The path of a broadcast request delivered to a [moq_origin_claim] callback.
///
/// The destination borrows the request's storage: copy it out before
/// [moq_broadcast_request_serve], [moq_broadcast_request_route],
/// [moq_broadcast_request_reject], or [moq_broadcast_request_free].
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable [moq_string].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_broadcast_request_path(request: u32, dst: *mut moq_string) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().origin.broadcast_request_path(request)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Serve a held consumer under the claim's identity without announcing an exact route.
///
/// Every answer at this path must continue the same group starts and bytes. Start a new
/// claim for different content, or route a job, a stream of its own.
/// Consumes the request handle; the consumer remains owned by the caller.
/// Returns zero on success, or a negative error.
#[unsafe(no_mangle)]
pub extern "C" fn moq_broadcast_request_serve(request: u32, broadcast: u32) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let broadcast = ffi::parse_id(broadcast)?;
		let mut state = State::lock();
		let broadcast = state.consume.broadcast(broadcast)?;
		let (request, driver) = state.origin.broadcast_request_take(request)?;
		driver.check()?;
		request.serve(broadcast);
		driver.check()?;
		Ok(())
	})
}

/// Answer a broadcast request with the path's own exact route, owning a new broadcast.
///
/// Consumes the request handle and returns a positive route handle, or a negative error.
/// The route mints its own identity unless `options` names one, so a job that restarts is a
/// new stream and the claim keeps its identity. A reader that resolved the path through the
/// claim meets the job's identity as a new stream. Created visible, it announces now and
/// releases the waiting requesters, which resolve the job; created hidden, they wait until
/// [moq_route_announce], so the job can fill its catalog first, and freeing the route before
/// then refuses them. Ending the route withdraws only this path. At the claim's own prefix
/// the job may cost no more than the claim: a pricier one fails, refusing the requesters.
/// Unreadable `options` fail without consuming the request.
///
/// # Safety
/// - `options` may be NULL, or must point at a readable [moq_route_options] with a readable identity record if present.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_broadcast_request_route(request: u32, options: *const moq_route_options) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let (options, visible) = unsafe { parse_exact_route_options(options)? };
		let mut state = State::lock();
		let (pending, driver) = state.origin.broadcast_request_take(request)?;
		driver.check()?;
		let result = pending.route(options);
		driver.check()?;
		state.exact_route((result?, driver), visible)
	})
}

/// Reject a broadcast request with an application error code.
///
/// Consumes the request handle. Returns a zero on success, or a negative code
/// on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_broadcast_request_reject(request: u32, error_code: u16) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let (pending, driver) = State::lock().origin.broadcast_request_take(request)?;
		driver.check()?;
		pending.reject(moq_net::Error::Stream(moq_net::StreamError::App(error_code)));
		driver.check()?;
		Ok(())
	})
}

/// Free a broadcast request without answering it.
///
/// Dropping the request rejects it. Returns a zero on success, or a negative
/// code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_broadcast_request_free(request: u32) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		State::lock().origin.broadcast_request_take(request)?;
		Ok(())
	})
}

/// Learn about broadcasts announced under a prefix of an origin.
///
/// `config` selects the prefix; NULL lists every visible path. Delivered
/// [moq_announce_event] prefixes remain relative to the origin.
///
/// `on_announce` is invoked with a positive announced ID for each event (see
/// [moq_announce_kind]), then exactly once more with a terminal code: `0` (stopped cleanly) or a
/// negative error. After the terminal (`<= 0`) callback, `on_announce` is never
/// called again and `user_data` is never touched again, so release `user_data`
/// there. The terminal callback fires even after [moq_origin_announced_cancel].
///
/// - [moq_origin_announced_info] is used to query information about the broadcast.
/// - [moq_origin_announced_free] releases each delivered announced ID once read.
/// - [moq_origin_announced_cancel] is used to stop receiving announcements.
///
/// Returns a non-zero handle on success, or a negative code on failure.
///
/// # Safety
/// - `config` may be NULL, or must point at a readable [moq_announce_config]
///   whose strings are valid for their lengths.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_announce` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_origin_announced(
	origin: u32,
	config: *const moq_announce_config,
	on_announce: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let origin = ffi::parse_id(origin)?;
		let (prefix, hidden) = match unsafe { config.as_ref() } {
			None => (moq_net::Prefix::all(), false),
			Some(config) => {
				let prefix = unsafe { ffi::parse_str(config.prefix, config.prefix_len)? };
				(prefix.parse()?, config.hidden)
			}
		};
		let on_announce = unsafe { ffi::OnStatus::new(user_data, on_announce)? };
		State::lock().origin.announced(origin, prefix, hidden, on_announce)
	})
}

/// Query information about a broadcast discovered by [moq_origin_announced].
///
/// The destination is filled with the route information. The `prefix` pointer borrows
/// the announcement's storage: copy it out before calling [moq_origin_announced_free],
/// which invalidates it.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_announce_event] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_origin_announced_info(announced: u32, dst: *mut moq_announce_event) -> i32 {
	ffi::enter(move || {
		let announced = ffi::parse_id(announced)?;
		let dst = unsafe { ffi::out_ptr(dst)? };
		let info = State::lock().origin.announced_info(announced)?;
		unsafe { dst.write(info) };
		Ok(())
	})
}

/// Free a single announcement delivered to a [moq_origin_announced] `on_announce` callback.
///
/// Each event hands the callback a distinct announcement handle (read
/// with [moq_origin_announced_info]); release it here once done to avoid leaking one per event
/// over the life of the listener. This is per-announcement and distinct from
/// [moq_origin_announced_cancel], which stops the listener itself. After freeing,
/// any pointer obtained from [moq_origin_announced_info] for this handle is dangling.
///
/// Returns zero on success, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_origin_announced_free(announced: u32) -> i32 {
	ffi::enter(move || {
		let announced = ffi::parse_id(announced)?;
		State::lock().origin.announced_free(announced)
	})
}

/// Stop receiving announcements for broadcasts published to an origin.
///
/// Returns immediately: zero on success, or a negative code if already closed.
/// Does NOT free `user_data`. The [moq_origin_announced] `on_announce` callback
/// still fires once more with a terminal `0` (or a negative error), and that
/// final callback is where `user_data` should be released.
#[unsafe(no_mangle)]
pub extern "C" fn moq_origin_announced_cancel(announced: u32) -> i32 {
	ffi::enter(move || {
		let announced = ffi::parse_id(announced)?;
		State::lock().origin.announced_close(announced)
	})
}

/// What a [moq_origin_follow] callback reports.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_follow_event {
	/// An identity now serves the path. `code` is its broadcast handle.
	MOQ_FOLLOW_EVENT_ONLINE = 0,
	/// The path went offline, or, for a pinned follow, another identity took it over. `code`
	/// is `0`.
	MOQ_FOLLOW_EVENT_OFFLINE = 1,
	/// The follow ended. `code` is `0` (after [moq_origin_follow_cancel], or the origin closing
	/// once a handle was delivered) or a negative error.
	MOQ_FOLLOW_EVENT_END = 2,
}

/// Follow a broadcast on an origin by path, delivering each publisher identity that serves it.
///
/// Resolves against future announcements: it waits for the announcement to arrive (e.g. over the
/// network) and then delivers the broadcast handle via `on_follow`. Use it right after
/// [moq_session_connect] to avoid racing announcement gossip. To resolve one publisher identity
/// instead, use [moq_origin_request]. A broadcast created on this origin resolves once it is
/// announced, like a remote one.
///
/// `identity` is an identity handle naming the only stream to follow, or 0 to follow every
/// identity serving the path; pass the one an announcement reported to follow that stream. A
/// pinned follow never delivers another identity taking over: that ends it, and its own
/// identity is delivered again when it returns.
///
/// `on_follow` receives a [moq_follow_event] and a code. `MOQ_FOLLOW_EVENT_ONLINE` carries a
/// broadcast handle once announced, and again a new one each time another publisher identity
/// takes over (a restarted publisher, or a replacement session) or the broadcast returns.
/// `MOQ_FOLLOW_EVENT_OFFLINE` reports the path going offline, before whatever serves it next.
/// Drop what was read from the previous handle on either: its tracks end when its session does.
/// The follow ends with exactly one `MOQ_FOLLOW_EVENT_END`, whose code is `0` or a negative
/// error that [moq_error] explains inside the callback. After it, `on_follow` is never called
/// again and `user_data` is never touched again, so release `user_data` there. Each broadcast
/// handle is usable with [moq_consume_catalog] / [moq_consume_track] and must be freed separately
/// with [moq_consume_close].
///
/// Returns a non-zero handle to the follow on success, or a negative code on (immediate) failure.
///
/// # Safety
/// - The caller must ensure that path is a valid pointer to path_len bytes of data.
/// - The caller must keep `user_data` valid until the `MOQ_FOLLOW_EVENT_END` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_origin_follow(
	origin: u32,
	path: *const c_char,
	path_len: usize,
	identity: u32,
	on_follow: ffi::moq_follow_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let origin = ffi::parse_id(origin)?;
		let path = unsafe { ffi::parse_str(path, path_len)? }.to_string();
		let identity = lookup_identity(identity)?;
		let on_follow = unsafe { ffi::OnFollow::new(user_data, on_follow)? };
		State::lock().origin.follow(origin, path, identity, on_follow)
	})
}

/// Stop a follow started by [moq_origin_follow].
///
/// Returns immediately: zero on success, or a negative code if already closed. Does NOT free
/// `user_data`. The [moq_origin_follow] `on_follow` callback still fires once more with
/// `MOQ_FOLLOW_EVENT_END` (code `0`, or a negative error), and that final callback is where
/// `user_data` should be released. Any broadcast handle already delivered is unaffected and must
/// still be freed with [moq_consume_close].
#[unsafe(no_mangle)]
pub extern "C" fn moq_origin_follow_cancel(task: u32) -> i32 {
	ffi::enter(move || {
		let task = ffi::parse_id(task)?;
		State::lock().origin.follow_close(task)
	})
}

/// Request a broadcast from an origin by path, resolving one publisher identity.
/// Unless pinned, the request waits for covering sessions' initial announcements.
///
/// Owns discovery of the path and retries route churn while resolving one publisher identity.
/// It fails as unroutable once discovery has synced without a covering route, including a
/// hidden route not announced yet. No separate announcement stream is needed.
/// Serve on-demand paths with [moq_origin_claim].
///
/// `identity` is an identity handle naming the only stream to accept, or 0 for any; pass the one
/// an announcement reported to pin that stream. A request pinned to an identity that does not
/// serve the path is unroutable.
///
/// `on_broadcast` is invoked with a positive broadcast handle once served, then exactly once more
/// with a terminal code: `0` (finished, including after [moq_origin_request_cancel]) or a negative
/// error. After the terminal (`<= 0`) callback, `user_data` is never touched again, so release it
/// there. The broadcast handle is usable with [moq_consume_catalog] / [moq_consume_track] and must
/// be freed separately with [moq_consume_close].
///
/// Returns a non-zero handle to the request on success, or a negative code on (immediate) failure.
///
/// # Safety
/// - The caller must ensure that path is a valid pointer to path_len bytes of data.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_broadcast` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_origin_request(
	origin: u32,
	path: *const c_char,
	path_len: usize,
	identity: u32,
	on_broadcast: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let origin = ffi::parse_id(origin)?;
		let path = unsafe { ffi::parse_str(path, path_len)? }.to_string();
		let identity = lookup_identity(identity)?;
		let on_broadcast = unsafe { ffi::OnStatus::new(user_data, on_broadcast)? };
		State::lock().origin.request(origin, path, identity, on_broadcast)
	})
}

/// Abort a request started by [moq_origin_request].
///
/// Returns immediately: zero on success, or a negative code if already closed. Does NOT free
/// `user_data`; the [moq_origin_request] `on_broadcast` callback fires once more with a terminal
/// code, which is where `user_data` should be released. Any broadcast handle already delivered is
/// unaffected and must still be freed with [moq_consume_close].
#[unsafe(no_mangle)]
pub extern "C" fn moq_origin_request_cancel(task: u32) -> i32 {
	ffi::enter(move || {
		let task = ffi::parse_id(task)?;
		State::lock().origin.resolve_close(task)
	})
}

/// The identity a handle names, or none for 0.
fn lookup_identity(identity: u32) -> Result<Option<moq_net::Identity>, Error> {
	if identity == 0 {
		return Ok(None);
	}
	let identity = ffi::parse_id(identity)?;
	Ok(Some(State::lock().origin.identity(identity)?.clone()))
}

/// Parse a named identity from `text`, refusing an empty one or one longer than 256 UTF-8 bytes.
///
/// Only a session mints an identity, for a route whose wire (moq-lite 06 or older, or
/// moq-transport) carries none, so text always names one: pass the handle a route or an
/// announcement reported to pin or forward a minted stream.
///
/// Returns a non-zero identity handle the caller frees with [moq_identity_free], or a negative
/// code on failure.
///
/// # Safety
/// - `text` must point at `text_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_identity_parse(text: *const c_char, text_len: usize) -> i32 {
	ffi::enter(move || {
		let identity = unsafe { ffi::parse_str(text, text_len)? }
			.parse()
			.map_err(|err: moq_net::InvalidIdentity| Error::InvalidConfig(err.to_string()))?;
		State::lock().origin.identity_insert(identity)
	})
}

/// The identity's text, which alone does not tell a minted identity from a named one.
///
/// The destination borrows the handle's storage until [moq_identity_free] (or, for an
/// announcement's, [moq_origin_announced_free]).
///
/// Returns zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable [moq_string].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_identity_text(identity: u32, dst: *mut moq_string) -> i32 {
	ffi::enter(move || {
		let identity = ffi::parse_id(identity)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let state = State::lock();
		let text = state.origin.identity(identity)?.as_str();
		let value = moq_string {
			data: text.as_ptr().cast::<c_char>(),
			len: text.len(),
		};
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Whether a session minted the identity for a route whose wire carries none: 1 if minted, 0 if
/// named, or a negative code on failure. A minted identity names the announcement, not the
/// publisher's stream, so signing refuses it.
#[unsafe(no_mangle)]
pub extern "C" fn moq_identity_minted(identity: u32) -> i32 {
	ffi::enter(move || {
		let identity = ffi::parse_id(identity)?;
		Ok(i32::from(State::lock().origin.identity(identity)?.is_minted()))
	})
}

/// Whether two identity handles name the same stream: 1 when their text and whether a session
/// minted them both match, 0 otherwise, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_identity_equal(a: u32, b: u32) -> i32 {
	ffi::enter(move || {
		let (a, b) = (ffi::parse_id(a)?, ffi::parse_id(b)?);
		let state = State::lock();
		Ok(i32::from(state.origin.identity(a)? == state.origin.identity(b)?))
	})
}

/// Free an identity handle the caller owns: one from [moq_identity_parse], [moq_route_identity],
/// or [moq_claim_identity]. An announcement's identity goes with [moq_origin_announced_free].
///
/// Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_identity_free(identity: u32) -> i32 {
	ffi::enter(move || {
		let identity = ffi::parse_id(identity)?;
		State::lock().origin.identity_free(identity)
	})
}

/// Close an origin and clean up its resources.
///
/// The origin keeps running while a route created on it lives; free those to end it.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_origin_close(origin: u32) -> i32 {
	ffi::enter(move || {
		let origin = ffi::parse_id(origin)?;
		State::lock().origin.close(origin)
	})
}

/// End a broadcast for good and release its handle.
///
/// The origin retracts the path immediately and serves no new tracks. Every media, raw track,
/// container, encoder, and JSON handle still open on the broadcast ends with `UNROUTABLE`
/// (an internal error to a moq-transport reader), and is released; finish a track first to end
/// it cleanly. The handles are invalid afterwards, so closing it again fails like any unknown handle, and so
/// does any later call on a released child.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_close(broadcast: u32) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		// Bound first, so the global lock is released before the encoders end.
		let closing = State::lock().publish_close(broadcast)?;
		closing.run()
	})
}

/// Read the broadcast clock's current time into `dst`.
///
/// Every track in a broadcast shares this clock's epoch, so stamp media frames and JSON writes
/// from it. Reading it fixes the clock: a container importer whose first frame arrives later
/// shifts onto it rather than moving it.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_catalog_now(broadcast: u32, dst: *mut moq_timestamp) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let dst = unsafe { ffi::out_ptr(dst)? };
		unsafe { dst.write(State::lock().publish.catalog_now(broadcast)?.into()) };
		Ok(())
	})
}

/// Finish a broadcast's catalog, which ends its content.
///
/// Finish every track first. The broadcast stays announced and serves the tracks still in
/// its final catalog until [moq_publish_close].
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_catalog_finish(broadcast: u32) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		State::lock().publish.catalog_finish(broadcast)
	})
}

/// Publish one audio codec as a new media track.
///
/// The track is named after the format (`0.opus`), so a subscriber finds it
/// through the catalog rather than by a name you choose.
/// [moq_audio_init::init] is required: audio resolves its whole rendition from
/// those bytes. Frames written with [moq_publish_media_frame] must be in decode
/// order.
///
/// Returns a non-zero handle to the track on success, or a negative code on failure.
///
/// # Safety
/// - `config` must be NULL, or point to an aligned, readable [moq_audio_init].
///   Every non-NULL pointer inside it must be valid for its paired length and
///   stay alive for the duration of this call. A NULL config is rejected with an
///   ordinary error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_audio(broadcast: u32, config: *const moq_audio_init) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let (audio, interval) = unsafe { parse_audio_init(config)? };
		State::lock().publish.audio(broadcast, audio, interval)
	})
}

/// Returns the init and the track's group duration hint.
///
/// # Safety
/// - As [moq_publish_audio], for `config`.
unsafe fn parse_audio_init(
	config: *const moq_audio_init,
) -> Result<(moq_mux::import::AudioInit, Option<std::time::Duration>), Error> {
	let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;
	let init = unsafe { ffi::parse_slice(config.init, config.init_len)? };
	let label = unsafe { ffi::parse_str_optional(config.label, config.label_len)? };

	let mut audio = moq_mux::import::AudioInit::new(audio_format_from_u32(config.format)?, init.to_vec());
	audio.label = label.map(str::to_string);
	config.hint.apply(&mut audio)?;
	Ok((audio, config.hint.join()?))
}

/// Publish one video codec as a new media track.
///
/// Named as in [moq_publish_audio]. [moq_video_init::init] may be NULL for a
/// format that resolves in band.
///
/// Returns a non-zero handle to the track on success, or a negative code on failure.
///
/// # Safety
/// - As [moq_publish_audio], for a [moq_video_init].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_video(broadcast: u32, config: *const moq_video_init) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let (video, interval) = unsafe { parse_video_init(config)? };
		State::lock().publish.video(broadcast, video, interval)
	})
}

/// Returns the init and the track's group duration hint.
///
/// # Safety
/// - As [moq_publish_audio], for a [moq_video_init].
unsafe fn parse_video_init(
	config: *const moq_video_init,
) -> Result<(moq_mux::import::VideoInit, Option<std::time::Duration>), Error> {
	let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;
	let init = unsafe { ffi::parse_slice(config.init, config.init_len)? };
	let label = unsafe { ffi::parse_str_optional(config.label, config.label_len)? };

	let mut video = moq_mux::import::VideoInit::new(video_format_from_u32(config.format)?, init.to_vec());
	video.label = label.map(str::to_string);
	video.hint = config.hint.resolve()?;
	if config.lower != 0 {
		video.priority = State::lock()
			.publish
			.media_video_priority(ffi::parse_id(config.lower)?)?
			.saturating_sub(1);
	}
	Ok((video, config.hint.join()?))
}

/// Publish a container, which demuxes and publishes its own tracks.
///
/// Feed it whole chunks with [moq_publish_container_write]. Unlike the codec
/// entry points there is no label: a container describes each track it publishes
/// from its own metadata.
///
/// Returns a non-zero handle to the container on success, or a negative code on failure.
///
/// # Safety
/// - As [moq_publish_audio], for a [moq_container_init].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_container(broadcast: u32, config: *const moq_container_init) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;
		let init = unsafe { ffi::parse_slice(config.init, config.init_len)? };

		let timebase = ffi::parse_id_optional(config.timebase)?;

		let container = moq_mux::import::ContainerInit::new(container_format_from_u32(config.format)?, init.to_vec());
		State::lock().publish.container(broadcast, container, timebase)
	})
}

/// Create a source timebase on a broadcast, so containers publishing one source share its
/// timestamp offset.
///
/// Pass it as [moq_container_init]'s `timebase` to each container importing the same source,
/// such as a camera's video and audio in separate files, so their tracks stay aligned. The
/// broadcast owns it: it ends with [moq_publish_close]. Returns a positive handle, or a
/// negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_timebase(broadcast: u32) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		State::lock().publish.timebase(broadcast)
	})
}

/// Release a timebase handle; containers already sharing it keep their offset.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_timebase_free(timebase: u32) -> i32 {
	ffi::enter(move || {
		let timebase = ffi::parse_id(timebase)?;
		State::lock().publish.timebase_free(timebase)
	})
}

/// Draw a group boundary on a media importer.
///
/// For a codec track this ends the open group; the next frame written starts a new one. Audio
/// closes a group on its own once it holds about 100 ms, and video at its keyframes, so this only
/// closes one early, such as at a segment boundary.
///
/// A container has its own [moq_publish_container_cut], since it rolls a group on every track it
/// publishes rather than ending one group.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_media_cut(media: u32) -> i32 {
	ffi::enter(move || {
		let media = ffi::parse_id(media)?;
		State::lock().publish.media_cut(media)
	})
}

/// Finish a media track, flushing any buffered frames. No more frames can be written.
///
/// With a known end the track and its demand last until catalog history eviction (max age or
/// 64 tracks). Otherwise the broadcast keeps it until close. A failed finish drops the track
/// unfinished instead.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_media_finish(export: u32) -> i32 {
	ffi::enter(move || {
		let export = ffi::parse_id(export)?;
		State::lock().publish.media_finish(export)
	})
}

/// Watch whether a media track has subscribers.
///
/// A track publishes whatever you write, subscribed or not, so a late subscriber can fetch
/// the recent past. Running an encoder only while someone watches is an opt-in: it saves
/// the encode, but leaves nothing from before the first subscriber.
///
/// `on_demand` fires right away with the current [moq_demand] state, again on every
/// change, then exactly once more with a terminal code: `0` (the track ended or the watcher was
/// stopped with [moq_publish_demand_cancel]) or a negative error. After the terminal
/// (`<= 0`) callback, `user_data` is never touched again. Reporting the current state
/// first means a track that went unused before the watcher existed still reports it.
///
/// A container handle is refused: it publishes several tracks and has no single demand.
///
/// Returns a non-zero watcher handle on success, or a negative code on failure.
///
/// # Safety
/// - `on_demand` must be non-NULL.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_demand` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_media_demand(
	media: u32,
	on_demand: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let media = ffi::parse_id(media)?;
		let on_demand = unsafe { ffi::OnStatus::new(user_data, on_demand)? };
		let mut state = State::lock();
		let demand = state.publish.media_demand(media)?;
		state.publish.demand(demand, on_demand)
	})
}

/// Release a media track handle without finishing it.
///
/// This is how an on-demand publisher ends a track once its [moq_publish_media_demand] watcher
/// reports `MOQ_DEMAND_UNWANTED`: see [moq_publish_track_free]. A container handle is refused.
/// Returns zero, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_media_free(media: u32) -> i32 {
	ffi::enter(move || {
		let media = ffi::parse_id(media)?;
		State::lock().publish.media_free(media)
	})
}

/// Stop a demand watcher from [moq_publish_track_demand], [moq_publish_media_demand],
/// [`crate::moq_encode_video_demand`], or [`crate::moq_encode_audio_demand`].
///
/// Returns immediately: zero on success, or a negative code if already closed. The
/// watcher's `on_demand` callback still fires once more with a terminal `0`, and
/// that final callback is where `user_data` should be released.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_demand_cancel(watcher: u32) -> i32 {
	ffi::enter(move || {
		let watcher = ffi::parse_id(watcher)?;
		State::lock().publish.demand_close(watcher)
	})
}

/// Read whether anyone consumes a demand watcher's track right now: a subscription, fetch, or a
/// group one of them was handed and has not finished reading.
///
/// Returns zero on success, or a negative code once the watcher's terminal callback fired.
///
/// # Safety
/// - `wanted` must be a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_demand_wanted(watcher: u32, wanted: *mut bool) -> i32 {
	ffi::enter(move || {
		let watcher = ffi::parse_id(watcher)?;
		let wanted = unsafe { ffi::out_ptr(wanted)? };
		unsafe { wanted.write(State::lock().publish.demand_wanted(watcher)?) };
		Ok(())
	})
}

/// Wait until a subscriber of a demand watcher's track asks for a new group: the first group of
/// a track with none, or a join judged by the [moq_track_info] `refresh` fields once the
/// interval passed.
///
/// `on_refresh` fires exactly once: `MOQ_DEMAND_REFRESH` once a new group is asked for, at once
/// while a request is pending; `0` when the watcher ended first (cancelled, or the track ended);
/// or a negative code when the track aborted. The next group written answers the request, so a
/// publisher writes a group starting with a keyframe or a snapshot, then waits again.
///
/// Returns zero once the wait started, or a negative code, in which case `on_refresh` never
/// fires.
///
/// # Safety
/// - `on_refresh` must be non-NULL, and `user_data` valid until it fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_demand_refresh(
	watcher: u32,
	on_refresh: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let watcher = ffi::parse_id(watcher)?;
		let on_refresh = unsafe { ffi::OnStatus::new(user_data, on_refresh)? };
		State::lock().publish.demand_refresh(watcher, on_refresh)
	})
}

/// Write a whole chunk of container bytes.
///
/// No timestamp: a container carries its tracks' timing itself, and the importer
/// reads it out rather than taking the caller's word for it.
///
/// Returns zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `payload` is valid for `payload_size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_container_write(container: u32, payload: *const u8, payload_size: usize) -> i32 {
	ffi::enter(move || {
		let container = ffi::parse_id(container)?;
		let payload = unsafe { ffi::parse_slice(payload, payload_size)? };
		State::lock().publish.container_write(container, payload)
	})
}

/// Declare that the next chunk starts a new segment, rolling a group on every
/// track the container publishes.
///
/// An fMP4 source carrying `styp` atoms declares its own segments, so this is
/// only needed when it doesn't. Formats with no segment concept (MKV, TS, FLV)
/// ignore it.
///
/// Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_container_cut(container: u32) -> i32 {
	ffi::enter(move || {
		let container = ffi::parse_id(container)?;
		State::lock().publish.container_cut(container)
	})
}

/// Finish every track the container publishes and release the handle.
///
/// Each track with a known end and its demand last until catalog history eviction (max age or
/// 64 tracks). The broadcast keeps the others until close. A failed finish drops the
/// tracks unfinished instead.
/// A text track whose last cue the input never ended fails on its own, returning a mux error
/// while the other tracks stay finished.
///
/// Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_container_finish(container: u32) -> i32 {
	ffi::enter(move || {
		let container = ffi::parse_id(container)?;
		State::lock().publish.container_finish(container)
	})
}

/// Write data to a track.
///
/// The encoding of `data` depends on the track `format`.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that payload is a valid pointer to payload_size bytes of data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_media_frame(
	media: u32,
	payload: *const u8,
	payload_size: usize,
	timestamp: moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let media = ffi::parse_id(media)?;
		let payload = unsafe { ffi::parse_slice(payload, payload_size)? };
		State::lock().publish.media_frame(media, payload, timestamp.try_into()?)
	})
}

/// Enable or disable a pre-encoded media rendition in its catalog.
///
/// Disabling publishes a discontinuity and stops frames; resume video on a keyframe.
/// Audio importers reject this operation.
/// Returns zero on success or a negative error.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_media_set_enabled(media: u32, enabled: bool) -> i32 {
	ffi::enter(move || State::lock().publish.media_set_enabled(ffi::parse_id(media)?, enabled))
}

/// Mark a timeline break without lowering the advertised jitter or delay.
///
/// Publishes a discontinuity marker; resumed frames must continue the broadcast media clock,
/// and video must resume on a keyframe.
/// Returns zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_media_discontinuity(media: u32) -> i32 {
	ffi::enter(move || {
		let media = ffi::parse_id(media)?;
		State::lock().publish.media_discontinuity(media)
	})
}

/// Replace the catalog properties shared by every video rendition.
///
/// Rotation is clockwise and normalized to the nearest quarter turn. A field whose matching `has_*` flag is false is removed from the next catalog update.
///
/// Returns zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `properties` points to a valid [moq_video_properties].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_video_properties(broadcast: u32, properties: *const moq_video_properties) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let properties = unsafe { properties.as_ref() }.ok_or(Error::InvalidPointer)?;

		let mut value = hang::catalog::VideoProperties::default();
		value.display = properties.has_display.then_some(hang::catalog::Display {
			width: properties.display_width,
			height: properties.display_height,
		});
		value.rotation = properties.has_rotation.then_some(properties.rotation);
		value.flip = properties.has_flip.then_some(properties.flip);

		State::lock().publish.video_properties(broadcast, value)
	})
}

/// Add or replace a video rendition in a broadcast's catalog.
///
/// This is the producer counterpart to [moq_consume_video_config]: instead of
/// reading a rendition out of a catalog, it writes one into the catalog of a
/// broadcast from [moq_route_broadcast]. The rendition is keyed by
/// `config.name`; calling this again with the same name replaces the rendition
/// you declared, so a config can be refined in place. It fails when a
/// [moq_publish_video] track owns the name, since that track publishes and
/// retires its own rendition, and when the replacement changes the track's
/// identity (`codec`, `description`, or `container`), since a track name always
/// means the same content: publish the changed media under a new name instead.
/// The updated catalog is published to subscribers automatically.
///
/// The struct fields are read as inputs:
/// - `name` / `codec` are required (NOT NULL terminated) string slices.
/// - `label` may be NULL to omit the human-readable rendition name.
/// - `description` may be NULL to omit it.
/// - `coded_width` / `coded_height` may be zero to omit them.
/// - `container` describes how the frames written to the track are wrapped. A
///   zeroed one declares the legacy container, which is what [moq_publish_video]
///   writes; declare CMAF, LOC, or raw for a [moq_publish_track] whose frames
///   you already encode that way (raw needs a timed track). CTS can only be read
///   for now: declaring it fails with `MOQ_ERROR_UNSUPPORTED_CONFIG`.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `config` points to a valid [moq_video_config].
/// - The caller must ensure each non-NULL pointer inside `config` is valid for its length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_video_config(broadcast: u32, config: *const moq_video_config) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;

		let name = unsafe { ffi::parse_str(config.name, config.name_len)? };
		let label = unsafe { ffi::parse_str_optional(config.label, config.label_len)? };
		let codec = unsafe { ffi::parse_str(config.codec, config.codec_len)? };
		let codec = hang::catalog::VideoCodec::from_str(codec).map_err(Error::Hang)?;

		let mut video = hang::catalog::VideoConfig::new(codec);
		video.label = label.map(str::to_string);
		video.preference = config.preference;
		if !config.description.is_null() {
			let description = unsafe { ffi::parse_slice(config.description, config.description_len)? };
			video.description = Some(bytes::Bytes::copy_from_slice(description));
		}
		video.coded_width = (config.coded_width > 0).then_some(config.coded_width);
		video.coded_height = (config.coded_height > 0).then_some(config.coded_height);
		video.container = unsafe { parse_container(&config.container)? };
		(video.broadcast, video.track) = unsafe {
			parse_reference(
				(config.broadcast, config.broadcast_len),
				(config.track, config.track_len),
			)?
		};

		State::lock().publish.video_config(broadcast, name, video)
	})
}

/// A rendition's broadcast reference and track name.
type Reference = (Option<moq_net::path::Relative>, Option<String>);

/// A rendition's reference fields, as [moq_video_config] and [moq_audio_config] carry them.
///
/// # Safety
/// - Each non-NULL pointer must be valid for its length.
unsafe fn parse_reference(
	broadcast: (*const c_char, usize),
	track: (*const c_char, usize),
) -> Result<Reference, Error> {
	let broadcast = unsafe { ffi::parse_str_optional(broadcast.0, broadcast.1)? }
		.filter(|broadcast| !broadcast.is_empty())
		.map(moq_net::path::Relative::new)
		.transpose()
		.map_err(|err| Error::InvalidConfig(err.to_string()))?;
	let track = unsafe { ffi::parse_str_optional(track.0, track.1)? }
		.filter(|track| !track.is_empty())
		.map(str::to_string);
	Ok((broadcast, track))
}

/// Add or replace an audio rendition in a broadcast's catalog.
///
/// This is the producer counterpart to [moq_consume_audio_config]. The rendition
/// is keyed by `config.name`, on the same terms as [moq_publish_video_config]:
/// a repeat call replaces your own rendition, a name a [moq_publish_audio]
/// track owns is refused, and so is a replacement that changes the track's
/// identity (`codec`, `description`, `container`, `sample_rate`, or
/// `channel_count`). The updated catalog is published to subscribers
/// automatically.
///
/// The struct fields are read as inputs:
/// - `name` / `codec` are required (NOT NULL terminated) string slices.
/// - `label` may be NULL to omit the human-readable rendition name.
/// - `sample_rate` / `channel_count` are required.
/// - `description` may be NULL to omit it.
/// - `container` describes how the frames written to the track are wrapped, the
///   same as for [moq_publish_video_config].
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `config` points to a valid [moq_audio_config].
/// - The caller must ensure each non-NULL pointer inside `config` is valid for its length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_audio_config(broadcast: u32, config: *const moq_audio_config) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;

		let name = unsafe { ffi::parse_str(config.name, config.name_len)? };
		let label = unsafe { ffi::parse_str_optional(config.label, config.label_len)? };
		let codec = unsafe { ffi::parse_str(config.codec, config.codec_len)? };
		let codec = hang::catalog::AudioCodec::from_str(codec).map_err(Error::Hang)?;

		let mut audio = hang::catalog::AudioConfig::new(codec, config.sample_rate, config.channel_count);
		audio.label = label.map(str::to_string);
		audio.container = unsafe { parse_container(&config.container)? };
		if !config.description.is_null() {
			let description = unsafe { ffi::parse_slice(config.description, config.description_len)? };
			audio.description = Some(bytes::Bytes::copy_from_slice(description));
		}
		audio.jitter = config
			.has_jitter
			.then(|| std::time::Duration::from_micros(config.jitter_us));
		audio.warmup = config
			.has_warmup
			.then(|| std::time::Duration::from_micros(config.warmup_us));
		(audio.broadcast, audio.track) = unsafe {
			parse_reference(
				(config.broadcast, config.broadcast_len),
				(config.track, config.track_len),
			)?
		};

		State::lock().publish.audio_config(broadcast, name, audio)
	})
}

/// Remove a video rendition from a broadcast's catalog by name.
///
/// Removes a rendition added by [moq_publish_video_config]. Any other name is a
/// no-op, including one a [moq_publish_video] track owns, which is retired by
/// [moq_publish_media_finish] instead. The updated catalog is published to
/// subscribers automatically.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_video_remove(broadcast: u32, name: *const c_char, name_len: usize) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		State::lock().publish.video_remove(broadcast, name)
	})
}

/// Remove an audio rendition from a broadcast's catalog by name.
///
/// Same rules as [moq_publish_video_remove].
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_audio_remove(broadcast: u32, name: *const c_char, name_len: usize) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		State::lock().publish.audio_remove(broadcast, name)
	})
}

/// Set (or replace) a top-level application catalog section by name.
///
/// This is the producer counterpart to [moq_consume_catalog_section] /
/// [moq_consume_catalog_section_at]: it writes an arbitrary top-level JSON key into the
/// catalog of a broadcast from [moq_route_broadcast], beyond the
/// `video`/`audio` keys owned by the media pipeline. Calling it again with the
/// same name replaces the section. The updated catalog is published to
/// subscribers automatically.
///
/// `json` is a JSON document (object, array, string, ...) as `json_len` bytes of
/// UTF-8. Returns a zero on success, or a negative code on failure: invalid JSON
/// yields a Json error (-37); a reserved `name` (`video`/`audio`) yields a mux error.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
/// - The caller must ensure that json is a valid pointer to json_len bytes of data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_catalog_section(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	json: *const c_char,
	json_len: usize,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let json = unsafe { ffi::parse_str(json, json_len)? };
		let value: serde_json::Value = serde_json::from_str(json)?;
		State::lock().publish.catalog_section_set(broadcast, name, value)
	})
}

/// Remove a top-level application catalog section by name.
///
/// This is a no-op if no section with that name exists. The updated catalog is
/// published to subscribers automatically.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_catalog_section_remove(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		State::lock().publish.catalog_section_remove(broadcast, name)
	})
}

/// Create a raw track on a broadcast for arbitrary byte payloads.
///
/// Unlike [moq_publish_audio] and [moq_publish_video], this is the bare moq-net primitive: no
/// codec, container, or catalog framing. Frames written to it are delivered
/// as-is to subscribers using [moq_consume_track]. Use it for non-media tracks
/// (control channels, JSON metadata, etc.), or pair it with
/// [moq_publish_video_config] / [moq_publish_audio_config] to also describe the
/// track in the catalog. Pass NULL for `info` to use the [moq_track_info] defaults.
///
/// Returns a non-zero handle to the track on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
/// - The caller must ensure that info is either NULL or a valid pointer to a [moq_track_info] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_track(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	info: *const moq_track_info,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let info = unsafe { parse_track_info(info)? };
		State::lock().publish.track(broadcast, name, Some(info))
	})
}

/// Raw track info from an optional C struct, NULL meaning the defaults.
///
/// # Safety
/// - `info` must be NULL or a valid pointer to a [moq_track_info] struct.
pub(crate) unsafe fn parse_track_info(info: *const moq_track_info) -> Result<moq_net::track::Info, Error> {
	match unsafe { info.as_ref() } {
		Some(info) => moq_net::track::Info::try_from(info),
		None => Ok(moq_net::track::Info::default()),
	}
}

/// Append the next group to a raw track, whose first frame is `payload` at `timestamp`,
/// returning a group producer.
///
/// The group starts at `timestamp`, converted to the track's timescale as a frame's is; a
/// scale-less track takes the unscaled group key (`has_scale` false). A timestamp at or before
/// a group the track holds, or one that doesn't match the track, fails. Write the group's later
/// frames with [moq_publish_group_frame], and read its start in the track's timescale with
/// [moq_publish_group_start]. NULL fails with `MOQ_ERROR_INVALID_POINTER`.
///
/// Returns a non-zero handle to the group on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that payload is a valid pointer to payload_size bytes of data.
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_track_group(
	track: u32,
	payload: *const u8,
	payload_size: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		let payload = unsafe { ffi::parse_slice(payload, payload_size)? };
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.track_group(track, timestamp, payload)
	})
}

/// Write a single-frame group to a raw track with a timestamp.
///
/// Convenience for the common one-frame-per-group pattern. Equivalent to
/// appending a group, writing one frame, and finishing it. The timestamp is
/// converted to the track's timescale and starts the group. A scale-less track has
/// no time, so there it is the unscaled key of the group to write (`has_scale`
/// false). NULL fails with `MOQ_ERROR_INVALID_POINTER`.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that payload is a valid pointer to payload_size bytes of data.
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_track_frame(
	track: u32,
	payload: *const u8,
	payload_size: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		let payload = unsafe { ffi::parse_slice(payload, payload_size)? };
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.track_frame(track, timestamp, payload)
	})
}

/// Write a datagram to a producer from [crate::moq_publish_datagrams], keyed by its timestamp.
///
/// Keep the payload well below the path MTU. No stream fallback is available. The
/// timestamp must match the track; a scale-less track has no time, so there it is a bare
/// unscaled key (`has_scale` false). The same timestamp must always carry the same payload:
/// new content takes a fresh one. NULL fails with `MOQ_ERROR_INVALID_POINTER`.
///
/// # Safety
/// `payload` must point to `payload_size` bytes and `timestamp` must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_datagrams_write(
	datagrams: u32,
	payload: *const u8,
	payload_size: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let datagrams = ffi::parse_id(datagrams)?;
		let payload = unsafe { ffi::parse_slice(payload, payload_size)? };
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.datagrams_write(datagrams, timestamp, payload)
	})
}

/// Finish a raw track and release its handle. No more groups or frames can be written.
///
/// The broadcast keeps the finished track until it closes, so a late subscriber can still
/// drain it. The end lands past any group [moq_publish_requests_drop] gave up above the newest
/// one.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_track_finish(track: u32) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		State::lock().publish.track_finish(track)
	})
}

/// Declare a raw track's exclusive final group start.
///
/// Groups below `final_start` may still be created. Groups at or above it
/// are rejected, and a boundary at or below a group [moq_publish_requests_drop] gave up fails.
/// The track remains open for groups below the boundary. Call
/// [moq_publish_track_finish] after producing the remaining groups.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_track_finish_at(track: u32, final_start: u64) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		State::lock().publish.track_finish_at(track, final_start)
	})
}

/// The newest content a raw track holds: its newest group, at that group's newest frame.
///
/// `present` is false before any group was written; `frame` is 0 while the newest group is
/// empty. Returns zero, or a negative code on failure.
///
/// # Safety
/// - `group`, `frame`, and `present` must point at writable values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_track_largest(
	track: u32,
	group: *mut u64,
	frame: *mut u64,
	present: *mut bool,
) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		let group = unsafe { ffi::out_ptr(group)? };
		let frame = unsafe { ffi::out_ptr(frame)? };
		let present = unsafe { ffi::out_ptr(present)? };
		let largest = State::lock().publish.track_largest(track)?;
		unsafe {
			group.write(largest.map_or(0, |largest| largest.group));
			frame.write(largest.map_or(0, |largest| largest.frame));
			present.write(largest.is_some());
		}
		Ok(())
	})
}

/// Release a raw track handle without finishing it.
///
/// This is how an on-demand publisher ends a track once its [moq_publish_track_demand] watcher
/// reports `MOQ_DEMAND_UNWANTED`: a track nobody wants ends cleanly, and a subscriber that joined
/// since fails, unless this handle served a track request ([moq_track_request_accept]) and a
/// [moq_publish_requests] handler is live: then the broadcast's next track request serves it, once
/// per join so a handler failing every time cannot loop. A [moq_publish_track_requests] handler on
/// the track keeps nothing live: it goes on serving the groups below where the track ended until
/// the broadcast closes, or that next track request renews it, either ending it with code 0.
/// Returns zero, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_track_free(track: u32) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		State::lock().publish.track_free(track)
	})
}

/// Watch whether a raw track has subscribers. See [moq_publish_media_demand] for the
/// callback contract.
///
/// Returns a non-zero watcher handle on success, or a negative code on failure.
///
/// # Safety
/// - `on_demand` must be non-NULL.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_demand` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_track_demand(
	track: u32,
	on_demand: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		let on_demand = unsafe { ffi::OnStatus::new(user_data, on_demand)? };
		let mut state = State::lock();
		let demand = state.publish.track_demand(track)?;
		state.publish.demand(demand, on_demand)
	})
}

/// Serve subscriber requests for tracks the broadcast has not declared.
///
/// Without a live handler a subscription to an unknown track name is refused. While one
/// is live, `on_request` is invoked with a positive request handle for each pending
/// track, then exactly once more with a terminal code: `0` (the broadcast finished, or
/// [moq_publish_requests_cancel] was called) or a negative error. After the terminal
/// (`<= 0`) callback, `user_data` is never touched again. Answer each request with
/// [moq_track_request_accept], [moq_track_request_video], [moq_track_request_audio],
/// or [moq_track_request_abort]; the subscriber waits until you do.
///
/// Returns a non-zero handle on success, or a negative code on failure.
///
/// # Safety
/// - `on_request` must be non-NULL.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_request` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_requests(
	broadcast: u32,
	on_request: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let on_request = unsafe { ffi::OnStatus::new(user_data, on_request)? };
		State::lock().publish.dynamic(broadcast, on_request)
	})
}

/// Serve fetches of groups a raw track no longer has cached.
///
/// Without a live handler a fetch that misses the cache fails as not found. While one is
/// live, `on_group` is invoked with a positive group-request handle for each miss, then
/// exactly once more with a terminal code: `0` (the broadcast closed, a reader still on the track
/// renewed it, or [moq_publish_requests_cancel] was called) or a negative error. A track freed or
/// finished meanwhile keeps the handler serving the groups below where it ended. After the terminal
/// (`<= 0`) callback, `user_data` is never touched again. Cached groups never reach the
/// handler. Answer each request with [moq_group_request_accept] or [moq_group_request_abort].
/// A request whose group nobody reads any more is withdrawn: answering it then fails as not
/// found, so move on to the next request.
///
/// Returns a non-zero handle on success, or a negative code on failure.
///
/// # Safety
/// - `on_group` must be non-NULL.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_group` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_track_requests(
	track: u32,
	on_group: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		let on_group = unsafe { ffi::OnStatus::new(user_data, on_group)? };
		State::lock().publish.track_dynamic(track, on_group)
	})
}

/// Stop a request handler from [moq_publish_requests], [moq_publish_track_requests], or
/// [moq_track_request_requests]. Requests not yet delivered are rejected.
///
/// Returns immediately: zero on success, or a negative code if already closed. The
/// handler's callback still fires once more with a terminal `0`, and that final
/// callback is where `user_data` should be released.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_requests_cancel(dynamic: u32) -> i32 {
	ffi::enter(move || {
		let dynamic = ffi::parse_id(dynamic)?;
		State::lock().publish.dynamic_close(dynamic)
	})
}

/// Create a raw group through a handler from [moq_publish_track_requests] or
/// [moq_track_request_requests], whose first frame is `payload` at `timestamp`, where the group
/// starts, below the track's newest group or not: for out-of-order or replayed tracks.
///
/// A group below it the track never produced stays owed while a handler lives, so a reader waits
/// on it; once the last handler is cancelled or ends, those groups are skipped. A group already
/// skipped fails. A handler of another kind, or one that ended, fails with `MOQ_ERROR_NOT_FOUND`.
/// NULL fails with `MOQ_ERROR_INVALID_POINTER`.
///
/// Returns a non-zero group handle on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that payload is a valid pointer to payload_size bytes of data.
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_requests_create_group(
	dynamic: u32,
	payload: *const u8,
	payload_size: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let dynamic = ffi::parse_id(dynamic)?;
		let payload = unsafe { ffi::parse_slice(payload, payload_size)? };
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.requests_create_group(dynamic, timestamp, payload)
	})
}

/// Declare through a handler from [moq_publish_track_requests] or [moq_track_request_requests]
/// that its track will never produce groups `start` up to the exclusive `end`, below the newest
/// group or not.
///
/// Readers waiting on them move past without ending. A fresh skip is protected through the
/// publisher's finite Max Age, then up to 1,024 retired skip runs are retained. Once both indexes
/// forget it, an old group may be admitted again. Keep a sufficiently long history handler
/// authoritative for retired read verdicts and preserve skipped keys across replay. A group already
/// written stays.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_requests_skip(dynamic: u32, start: u64, end: u64) -> i32 {
	ffi::enter(move || {
		let dynamic = ffi::parse_id(dynamic)?;
		State::lock().publish.requests_skip(dynamic, start, end)
	})
}

/// Declare through a handler from [moq_publish_track_requests] or [moq_track_request_requests]
/// that its track will not produce groups `start` up to the exclusive `end`, below the newest
/// group or not: each drops as not found.
///
/// Readers waiting on them move past without ending. Unlike a skip it says nothing of whether a
/// group ever existed, and the drop is not final: [moq_publish_requests_create_group] may create
/// one again, though a reader the drop already moved past never sees it. A group already written
/// stays. Once the track's end is declared, naming a group at or past it fails and records
/// nothing.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_requests_drop(dynamic: u32, start: u64, end: u64) -> i32 {
	ffi::enter(move || {
		let dynamic = ffi::parse_id(dynamic)?;
		State::lock().publish.requests_drop(dynamic, start, end)
	})
}

/// The name of a track request delivered to a [moq_publish_requests] callback.
///
/// The destination borrows the request's storage: copy it out before accepting,
/// aborting, or freeing the request.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable [moq_string].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_track_request_name(request: u32, dst: *mut moq_string) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().publish.track_request_name(request)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Serve fetches of uncached groups on a requested track, before accepting it.
///
/// A track requested by a fetch has that group pending from birth. Register the
/// handler here, before [moq_track_request_accept], so the request survives the
/// transition; the callback contract is that of [moq_publish_track_requests].
///
/// Returns a non-zero handle on success, or a negative code on failure.
///
/// # Safety
/// - `on_group` must be non-NULL.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_group` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_track_request_requests(
	request: u32,
	on_group: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let on_group = unsafe { ffi::OnStatus::new(user_data, on_group)? };
		State::lock().publish.track_request_dynamic(request, on_group)
	})
}

/// Accept a track request as a raw track, resolving the waiting subscribers.
///
/// Consumes the request handle. `info` is as in [moq_publish_track]: NULL or zeroed is an
/// untimed track, so set `timescale` for a timed one. Returns a non-zero track handle usable with every
/// `moq_publish_track_*` function, or a negative code on failure. Once the request's
/// broadcast closed, the track ends with `UNROUTABLE` and the call fails with
/// `MOQ_ERROR_NOT_FOUND`.
///
/// A track asked for again, because its handle was freed while read, must be accepted with the
/// `info` it was published with, which its readers hold: another ends the track, and writes
/// through the returned handle fail. It keeps the groups its last handle finished, so number
/// new groups past them rather than from zero again.
///
/// # Safety
/// - `info` must be NULL or a valid pointer to a [moq_track_info] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_track_request_accept(request: u32, info: *const moq_track_info) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let info = unsafe { parse_track_info(info)? };
		State::lock().publish.track_request_accept(request, info)
	})
}

/// Accept a track request as an audio track, the importer picking the timescale.
///
/// Consumes the request handle. Returns the same kind of media handle as
/// [moq_publish_audio], or a negative code on failure.
///
/// # Safety
/// - As [moq_publish_audio], for `config`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_track_request_audio(request: u32, config: *const moq_audio_init) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let (audio, interval) = unsafe { parse_audio_init(config)? };
		State::lock().publish.track_request_audio(request, audio, interval)
	})
}

/// Accept a track request as a video track, the importer picking the timescale.
///
/// Consumes the request handle. Returns the same kind of media handle as
/// [moq_publish_video], or a negative code on failure.
///
/// # Safety
/// - As [moq_publish_audio], for a [moq_video_init].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_track_request_video(request: u32, config: *const moq_video_init) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		let (video, interval) = unsafe { parse_video_init(config)? };
		State::lock().publish.track_request_video(request, video, interval)
	})
}

/// Reject a track request with an application error code, failing the waiting subscribers.
///
/// Consumes the request handle. Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_track_request_abort(request: u32, error_code: u16) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		State::lock().publish.track_request_abort(request, error_code)
	})
}

/// Free a track request without accepting it, which rejects it.
///
/// Returns a zero on success, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_track_request_free(request: u32) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		State::lock().publish.track_request_free(request)
	})
}

/// The group start a group request asks for.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_group_request_start(request: u32, dst: *mut u64) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().publish.group_request_info(request)?.0;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// The delivery priority the fetching consumer asked for.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable `int8_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_group_request_priority(request: u32, dst: *mut i8) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().publish.group_request_info(request)?.1;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// The first frame of the group the fetch wants; 0 is the whole group.
///
/// [moq_group_request_accept] positions the returned producer here, so frames you
/// write keep the indices they have in the group rather than restarting at 0. Read
/// this to know which frames to fetch from storage.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must point at a writable `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_group_request_frame_start(request: u32, dst: *mut u64) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().publish.group_request_info(request)?.2;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Accept a group request, resolving the waiting fetches with the group you then fill.
///
/// Consumes the request handle. The returned producer starts at
/// [moq_group_request_frame_start], so the first frame you write lands at that
/// index. On a timed track, frame 0 must be stamped at [moq_group_request_start], the
/// group's name, or its write fails. Returns a non-zero group handle usable with
/// [moq_publish_group_frame] and [moq_publish_group_finish], or a negative code on
/// failure, including when the group is already cached.
#[unsafe(no_mangle)]
pub extern "C" fn moq_group_request_accept(request: u32) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		State::lock().publish.group_request_accept(request)
	})
}

/// Reject a group request, as serving it failed, failing the readers waiting on it now as not
/// found.
///
/// A later reader of the group asks again. A request for a reader's time start, a time no
/// cached group places, fails that reader until its ranges change; free it instead when you
/// have no group there. The error code is not delivered. Consumes the request handle. Returns
/// a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_group_request_abort(request: u32, error_code: u16) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		State::lock().publish.group_request_abort(request, error_code)
	})
}

/// Free a group request without accepting it, as you have no such group, which rejects it like
/// [moq_group_request_abort].
///
/// A request for a reader's time start says instead that no group starts at that time, so the
/// reader starts at the group held below it, or at the time when none is, rather than failing.
///
/// Returns a zero on success, or a negative code if the handle is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn moq_group_request_free(request: u32) -> i32 {
	ffi::enter(move || {
		let request = ffi::parse_id(request)?;
		State::lock().publish.group_request_free(request)
	})
}

/// Write a frame into a raw group created by [moq_publish_track_group].
///
/// The timestamp is converted to the track's timescale. A scale-less track has no
/// time, so there it is the group's unscaled key (`has_scale` false). A group's
/// timestamps never decrease, so one below the previous frame's fails; a reordered
/// (B-frame) stream publishes through a media container whose payload carries its
/// presentation time. NULL fails with `MOQ_ERROR_INVALID_POINTER`.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that payload is a valid pointer to payload_size bytes of data.
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_group_frame(
	group: u32,
	payload: *const u8,
	payload_size: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let group = ffi::parse_id(group)?;
		let payload = unsafe { ffi::parse_slice(payload, payload_size)? };
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.group_frame(group, timestamp, payload)
	})
}

/// Read the start of a raw group, which names it within its track.
///
/// On a scale-less track this is the key every [moq_publish_group_frame] timestamp carries
/// (unscaled, `has_scale` false).
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `dst` must be a valid pointer to a writable `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_group_start(group: u32, dst: *mut u64) -> i32 {
	ffi::enter(move || {
		let group = ffi::parse_id(group)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().publish.group_start(group)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Finish a raw group. No more frames can be written.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_group_finish(group: u32) -> i32 {
	ffi::enter(move || {
		let group = ffi::parse_id(group)?;
		State::lock().publish.group_finish(group)
	})
}

/// Finish a raw group with its exclusive `end` in its track's timescale. No more frames can be
/// written, and no other group may start before `end`.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_group_finish_at(group: u32, end: u64) -> i32 {
	ffi::enter(move || {
		let group = ffi::parse_id(group)?;
		State::lock().publish.group_finish_at(group, end)
	})
}

/// Wait until a raw group can take a frame of `size` bytes without outrunning its fastest
/// reader, for backpressure.
///
/// `on_ready` fires exactly once: `0` once a reader holds the group and the frame fits, at
/// once while a reader has taken every frame, and once the group is finished or aborted, so
/// the next write reports why; or a negative code. Wait before each [moq_publish_group_frame]
/// and that reader paces the writer, instead of the group shedding frames it has not taken;
/// slower readers are not waited on. Writing without waiting never fails; the group sheds its
/// front instead. Closing the broadcast ends the group, and so the wait, unless its track
/// declared an end with [moq_publish_track_finish_at]: such a track still takes groups below
/// its end, so the wait lasts until a reader takes the group or the group ends.
///
/// Returns zero once the wait started, or a negative code, in which case `on_ready` never fires.
///
/// # Safety
/// - `on_ready` must be non-NULL, and `user_data` valid until it fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_group_ready(
	group: u32,
	size: u64,
	on_ready: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let group = ffi::parse_id(group)?;
		let callback = unsafe { ffi::OnStatus::new(user_data, on_ready)? };
		let wait = group_ready(group, size)?;
		tokio::spawn(async move {
			let res = ffi::run(async {
				wait.await;
				Ok(())
			})
			.await;
			callback.call(res);
		});
		Ok(())
	})
}

/// The wait behind [moq_publish_group_ready]: resolves once raw `group` can take a frame of
/// `size` bytes, or its handle ends.
pub(crate) fn group_ready(group: crate::Id, size: u64) -> Result<impl Future<Output = ()> + Send + 'static, Error> {
	let (group, mut ended) = State::lock().publish.group(group)?;
	Ok(async move {
		let ready = kio::wait(|waiter| match group.lock().as_ref() {
			Some(group) => {
				// Only the size paces the write; the timestamp is a placeholder at the group's key.
				let timestamp = moq_net::Timestamp::unscaled(group.start);
				group.poll_ready(waiter, &moq_net::frame::Info { size, timestamp })
			}
			// Finished or aborted: the next write reports why.
			None => std::task::Poll::Ready(()),
		});
		// The handle ending also resolves it: a finish does not wake `poll_ready`.
		tokio::select! {
			() = ready => {}
			_ = ended.changed() => {}
		}
	})
}

/// Give up a raw group for now: its readers end with a cancel, and a reader still owed it asks
/// the track's request handler for it again. Use [moq_publish_group_skip] for a group that will
/// never exist. Consumes the handle.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_group_abort(group: u32) -> i32 {
	ffi::enter(move || {
		let group = ffi::parse_id(group)?;
		State::lock().publish.group_abort(group)
	})
}

/// Give up a raw group for good: it will never be produced. Its readers end with a skip, and
/// creating it again fails while fresh Max Age and the bounded retired skip history retain the
/// verdict. Once both indexes forget it, an old group may be admitted again. Keep a sufficiently
/// long history handler authoritative for retired read verdicts and preserve skipped keys across
/// replay. Consumes the handle.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_group_skip(group: u32) -> i32 {
	ffi::enter(move || {
		let group = ffi::parse_id(group)?;
		State::lock().publish.group_skip(group)
	})
}

/// Create a JSON snapshot track (lossy latest-value) on a broadcast.
///
/// Values published via [moq_publish_json_snapshot_update] reach subscribers as a single latest
/// state; a late joiner only sees the newest. The track is advertised in the broadcast's catalog
/// under `json.tracks.<name>` with `mode: snapshot`, and the entry is retired when the track
/// finishes or fails, so consumers discover it with no extra call. The track is compressed.
///
/// Returns a non-zero handle to the JSON producer on success, or a negative code on failure,
/// including a mux error when the catalog already carries an entry named `name`.
///
/// # Safety
/// - The caller must ensure `name` is a valid pointer to `name_len` bytes and `config` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_json_snapshot(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	config: *const moq_json_snapshot_config,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;
		let entry = moq_mux::json::Config::default().with_deltas(config.deltas);
		State::lock().publish.json_snapshot(broadcast, name, entry)
	})
}

/// Publish a new value to a JSON snapshot track. `value` is a UTF-8 JSON document. A no-op if
/// unchanged from the previous update.
///
/// `timestamp` is when the value was captured on the broadcast clock (see
/// [moq_publish_catalog_now]), converted to the track's millisecond timescale. NULL fails with
/// `MOQ_ERROR_INVALID_POINTER`, and a timestamp too large for milliseconds with `MOQ_ERROR_MOQ`;
/// either publishes nothing.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `value` is a valid pointer to `value_len` bytes.
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_json_snapshot_update(
	json: u32,
	value: *const c_char,
	value_len: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let json = ffi::parse_id(json)?;
		let value = unsafe { ffi::parse_slice(value.cast::<u8>(), value_len)? };
		let value = serde_json::from_slice(value)?;
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.json_snapshot_update(json, value, timestamp)
	})
}

/// Finish a JSON snapshot track. No more values can be published.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_json_snapshot_finish(json: u32) -> i32 {
	ffi::enter(move || {
		let json = ffi::parse_id(json)?;
		State::lock().publish.json_snapshot_finish(json)
	})
}

/// Create a JSON stream track (lossless append-log) on a broadcast.
///
/// Every record appended via [moq_publish_json_stream_append] is preserved and delivered in order.
/// The track is advertised in the broadcast's catalog under `json.tracks.<name>` with
/// `mode: stream`, for as long as the track lives. The track is compressed.
///
/// Returns a non-zero handle to the JSON stream producer on success, or a negative code on failure,
/// including a mux error when the catalog already carries an entry named `name`.
///
/// # Safety
/// - The caller must ensure `name` is a valid pointer to `name_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_json_stream(broadcast: u32, name: *const c_char, name_len: usize) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		State::lock()
			.publish
			.json_stream(broadcast, name, moq_mux::json::Config::default())
	})
}

/// Append one record to a JSON stream track. `value` is a UTF-8 JSON document.
///
/// `timestamp` is when the value was captured on the broadcast clock (see
/// [moq_publish_catalog_now]), converted to the track's millisecond timescale. NULL fails with
/// `MOQ_ERROR_INVALID_POINTER`, and a timestamp too large for milliseconds with `MOQ_ERROR_MOQ`;
/// either appends nothing.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `value` is a valid pointer to `value_len` bytes.
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_json_stream_append(
	stream: u32,
	value: *const c_char,
	value_len: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let stream = ffi::parse_id(stream)?;
		let value = unsafe { ffi::parse_slice(value.cast::<u8>(), value_len)? };
		let value = serde_json::from_slice(value)?;
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.json_stream_append(stream, value, timestamp)
	})
}

/// Finish a JSON stream track. No more records can be appended.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_json_stream_finish(stream: u32) -> i32 {
	ffi::enter(move || {
		let stream = ffi::parse_id(stream)?;
		State::lock().publish.json_stream_finish(stream)
	})
}

/// Create a JSON window track (a sliding run of records) on a broadcast.
///
/// Records are pushed at the back with [moq_publish_json_window_push] and popped from the front
/// with [moq_publish_json_window_pop]. Unlike a stream, which keeps every record in one group
/// forever, a window rolls to a new group that restates the retained records, so a reader can join
/// at any point and the producer's memory stays bounded by what it pops or by
/// `config.checkpoint_records`. A join after more than eight headers' worth of edits asks for the
/// window restated in a fresh group, which a task answers until the track is finished.
///
/// Not advertised in the broadcast's catalog, which has no window mode; a reader names the track
/// itself.
///
/// Returns a non-zero handle to the JSON window producer on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `name` is a valid pointer to `name_len` bytes and `config` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_json_window(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	config: *const moq_json_window_config,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let config = unsafe { config.as_ref() }.ok_or(Error::InvalidPointer)?;
		let mut producer = moq_json::window::Config::default();
		let records = usize::try_from(config.checkpoint_records)
			.map_err(|_| Error::InvalidConfig(format!("checkpoint_records {}", config.checkpoint_records)))?;
		// Zero is the C ABI's "unbounded".
		producer.checkpoint_records = std::num::NonZeroUsize::new(records);
		State::lock().publish.json_window(broadcast, name, producer)
	})
}

/// Append one record to the back of a JSON window. `value` is a UTF-8 JSON document.
///
/// `timestamp` is when the edit occurred on the broadcast clock (see [moq_publish_catalog_now]),
/// converted to the track's millisecond timescale. NULL fails with `MOQ_ERROR_INVALID_POINTER`,
/// and a timestamp too large for milliseconds with `MOQ_ERROR_MOQ`; either publishes nothing.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `value` is a valid pointer to `value_len` bytes.
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_json_window_push(
	window: u32,
	value: *const c_char,
	value_len: usize,
	timestamp: *const moq_timestamp,
) -> i32 {
	ffi::enter(move || {
		let window = ffi::parse_id(window)?;
		let value = unsafe { ffi::parse_slice(value.cast::<u8>(), value_len)? };
		let value = serde_json::from_slice(value)?;
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.json_window_push(window, value, timestamp)
	})
}

/// Drop `count` records from the front of a JSON window, clamped to what it holds.
///
/// `timestamp` is when the edit occurred on the broadcast clock (see [moq_publish_catalog_now]),
/// converted to the track's millisecond timescale. NULL fails with `MOQ_ERROR_INVALID_POINTER`,
/// and a timestamp too large for milliseconds with `MOQ_ERROR_MOQ`; either publishes nothing.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - `timestamp` must be a valid pointer to a [moq_timestamp].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_publish_json_window_pop(window: u32, count: u64, timestamp: *const moq_timestamp) -> i32 {
	ffi::enter(move || {
		let window = ffi::parse_id(window)?;
		let timestamp = unsafe { ffi::parse_timestamp(timestamp)? };
		State::lock().publish.json_window_pop(window, count, timestamp)
	})
}

/// Close a JSON window's open group, so the next push or pop opens a new one whose header
/// restates the retained window. A no-op when no group is open.
///
/// Cut at a natural boundary (the end of an utterance, say) so every edit so far sits in a group
/// no later frame extends.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_json_window_cut(window: u32) -> i32 {
	ffi::enter(move || {
		let window = ffi::parse_id(window)?;
		State::lock().publish.json_window_cut(window)
	})
}

/// Finish a JSON window track, closing any open group. No more records can be pushed or popped.
///
/// The broadcast keeps serving the finished track until [moq_publish_close].
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_publish_json_window_finish(window: u32) -> i32 {
	ffi::enter(move || {
		let window = ffi::parse_id(window)?;
		State::lock().publish.json_window_finish(window)
	})
}

/// Create a catalog consumer for a broadcast, for a reader playing `delay_us` microseconds
/// behind the live edge.
///
/// `on_catalog` is invoked with a positive catalog ID for each catalog update
/// (usable to query video/audio track information), then exactly once more with
/// a terminal code: `0` (closed cleanly) or a negative error. After the terminal
/// (`<= 0`) callback, `on_catalog` is never called again and `user_data` is never
/// touched again, so release `user_data` there. The terminal callback fires even
/// after [moq_consume_catalog_cancel].
///
/// Each update takes effect at its [moq_consume_catalog_timestamp]. A zero `delay_us` delivers
/// only the newest catalog, for a reader that applies each on arrival. A reader that holds each
/// update until its media reaches the update's timestamp passes its playout delay instead, and
/// receives in order every update it may still need: one stays deliverable until it falls
/// `delay_us` behind the live edge.
///
/// Returns a non-zero handle on success, or a negative code on failure.
///
/// # Safety
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_catalog` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_catalog(
	broadcast: u32,
	delay_us: u64,
	on_catalog: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let delay = std::time::Duration::from_micros(delay_us);
		let on_catalog = unsafe { ffi::OnStatus::new(user_data, on_catalog)? };
		State::lock().consume.catalog(broadcast, delay, on_catalog)
	})
}

/// Query the media timestamp a catalog snapshot takes effect at.
///
/// A reader holds a snapshot it receives before its media reaches this time, and applies one
/// received late, or the first it receives, at once. On a scale-less catalog track `has_scale` is
/// false and `value` is a group key with no time, so the snapshot applies on arrival.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_timestamp] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_catalog_timestamp(catalog: u32, dst: *mut moq_timestamp) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let timestamp = State::lock().consume.catalog_timestamp(catalog)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(timestamp) };
		Ok(())
	})
}

/// Stop a catalog consumer's background subscription.
///
/// Returns immediately: zero on success, or a negative code if already closed.
/// Does NOT free `user_data`; the [moq_consume_catalog] callback still fires once
/// more with a terminal `0` (or a negative error), which is where `user_data`
/// should be released. Catalog snapshots previously delivered via the callback
/// remain valid until freed with [moq_consume_catalog_free].
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_catalog_cancel(catalog: u32) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		State::lock().consume.catalog_close(catalog)
	})
}

/// Free a catalog snapshot received via the [moq_consume_catalog] callback.
///
/// This releases the snapshot and invalidates any borrowed references (e.g. pointers
/// returned by [moq_consume_video_config] or [moq_consume_audio_config]).
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_catalog_free(catalog: u32) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		State::lock().consume.catalog_free(catalog)
	})
}

/// Query information about a video track in a catalog.
///
/// The destination is filled with the video track information. `dst->container`
/// says how the track's frames are wrapped; skip a rendition whose kind is
/// `MOQ_CONTAINER_KIND_UNKNOWN`, since this build cannot parse it.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_video_config] struct.
/// - The caller must ensure that `dst` is not used after [moq_consume_catalog_free] is called.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_video_config(catalog: u32, index: u32, dst: *mut moq_video_config) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let index = index as usize;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().consume.video_config(catalog, index)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Query whether a video rendition may be selected.
///
/// False means no frames are coming and the rendition must not be selected: [moq_consume_video]
/// and `moq_decode_video` refuse it with `MOQ_ERROR_NOT_FOUND`. A catalog that omits the optional
/// field reads as true.
///
/// Returns zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` points to properly aligned, writable storage for a `bool`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_video_enabled(catalog: u32, index: u32, dst: *mut bool) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let enabled = State::lock().consume.video_enabled(catalog, index as usize)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(enabled) };
		Ok(())
	})
}

/// Query the catalog properties shared by every video rendition.
///
/// The destination is filled by value and remains valid after the catalog snapshot is freed.
/// Inspect each `has_*` flag before reading its value.
///
/// Returns zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` points to a valid [moq_video_properties].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_video_properties(catalog: u32, dst: *mut moq_video_properties) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let dst = unsafe { ffi::out_ptr(dst)? };
		let properties = State::lock().consume.video_properties(catalog)?;
		unsafe { dst.write(properties) };
		Ok(())
	})
}

/// Query information about an audio track in a catalog.
///
/// The destination is filled with the audio track information. `dst->container`
/// says how the track's frames are wrapped; skip a rendition whose kind is
/// `MOQ_CONTAINER_KIND_UNKNOWN`, since this build cannot parse it.
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_audio_config] struct.
/// - The caller must ensure that `dst` is not used after [moq_consume_catalog_free] is called.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_audio_config(catalog: u32, index: u32, dst: *mut moq_audio_config) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let index = index as usize;
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().consume.audio_config(catalog, index)?;
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Query whether an audio rendition may be selected.
///
/// False means no frames are coming and the rendition must not be selected: [moq_consume_audio]
/// and `moq_decode_audio` refuse it with `MOQ_ERROR_NOT_FOUND`. A catalog that omits the optional
/// field reads as true.
///
/// Returns zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` points to properly aligned, writable storage for a `bool`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_audio_enabled(catalog: u32, index: u32, dst: *mut bool) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let enabled = State::lock().consume.audio_enabled(catalog, index as usize)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(enabled) };
		Ok(())
	})
}

/// Number of untyped application catalog sections in a catalog snapshot.
///
/// These are the top-level catalog keys beyond `video`/`audio`, carried through
/// verbatim. Iterate them by index with [moq_consume_catalog_section_at], or look one up
/// directly by name with [moq_consume_catalog_section].
///
/// Returns the count (>= 0) on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_catalog_section_count(catalog: u32) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		State::lock().consume.catalog_section_count(catalog)
	})
}

/// Query an application catalog section by index, keyed by name.
///
/// Fills `dst` with the section's name and JSON value at `index`, in the range
/// `[0, moq_consume_catalog_section_count)`. Both pointers borrow the snapshot's storage
/// and stay valid until it is freed with [moq_consume_catalog_free].
///
/// Returns a zero on success, or a negative code on failure (e.g. `index` out of
/// range).
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_section] struct.
/// - The caller must ensure that `dst` is not used after [moq_consume_catalog_free] is called.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_catalog_section_at(catalog: u32, index: u32, dst: *mut moq_section) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let index = index as usize;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().consume.catalog_section_at(catalog, index)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Look up an application catalog section by name.
///
/// Fills `dst` with the section's JSON value (the document to parse yourself).
/// The pointer borrows the snapshot's storage and stays valid until it is freed
/// with [moq_consume_catalog_free].
///
/// Returns a zero on success, or a negative code on failure: no section with that
/// name yields a not-found error.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
/// - The caller must ensure that `dst` is a valid pointer to a [moq_string] struct.
/// - The caller must ensure that `dst` is not used after [moq_consume_catalog_free] is called.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_catalog_section(
	catalog: u32,
	name: *const c_char,
	name_len: usize,
	dst: *mut moq_string,
) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().consume.catalog_section_get(catalog, name)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Consume a video track from a broadcast, delivering encoded frames, gaps, and encoder ends in order.
///
/// - `delay` is how far behind the live edge to play: where a cold join starts and when a
///   stalled GoP is skipped. NULL uses the defaults (see [moq_delay]).
/// - `on_read` is called with a positive read ID per item, then exactly once
///   more with a terminal code: `0` (closed cleanly) or a negative error. After
///   the terminal (`<= 0`) callback, `on_read` is never called again and
///   `user_data` is never touched again, so release `user_data` there. The
///   terminal callback fires even after [moq_consume_video_cancel].
///
/// Returns a non-zero handle to the track on success, or a negative code on failure.
///
/// # Safety
/// - `delay` must be NULL or point to a valid [moq_delay].
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_read` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_video(
	catalog: u32,
	index: u32,
	delay: *const moq_delay,
	on_read: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let index = index as usize;
		let delay = unsafe { parse_delay(delay) };
		let on_read = unsafe { ffi::OnStatus::new(user_data, on_read)? };
		State::lock()
			.consume
			.media::<hang::catalog::VideoConfig>(catalog, index, delay, on_read)
	})
}

/// Stop a video track consumer's background task.
///
/// Returns immediately: zero on success, or a negative code if already closed.
/// Does NOT free `user_data`; the [moq_consume_video] `on_read` callback
/// still fires once more with a terminal `0` (or a negative error), which is
/// where `user_data` should be released.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_video_cancel(track: u32) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		State::lock().consume.track_close(track)
	})
}

/// Consume an audio track from a broadcast, delivering encoded frames, gaps, and encoder ends in order.
///
/// `on_read` is called with a positive read ID per item, then exactly once
/// more with a terminal code: `0` (closed cleanly) or a negative error. After
/// the terminal (`<= 0`) callback, `on_read` is never called again and
/// `user_data` is never touched again, so release `user_data` there. The
/// terminal callback fires even after [moq_consume_audio_cancel].
/// `delay` is how far behind the live edge to play: where a cold join starts and when
/// frames are skipped. NULL uses the defaults (see [moq_delay]).
///
/// The catalog rendition's `warmup` reaches that much further back for decoder history and
/// increases the subscription's max delay by the same amount. The steady-state skip budget
/// stays at `delay.max`; the caller's decoder must consume the warmup before presenting output.
///
/// Returns a non-zero handle to the track on success, or a negative code on failure.
///
/// # Safety
/// - `delay` must be NULL or point to a valid [moq_delay].
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_read` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_audio(
	catalog: u32,
	index: u32,
	delay: *const moq_delay,
	on_read: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let catalog = ffi::parse_id(catalog)?;
		let index = index as usize;
		let delay = unsafe { parse_delay(delay) };
		let on_read = unsafe { ffi::OnStatus::new(user_data, on_read)? };
		State::lock()
			.consume
			.media::<hang::catalog::AudioConfig>(catalog, index, delay, on_read)
	})
}

/// Stop an audio track consumer's background task.
///
/// Returns immediately: zero on success, or a negative code if already closed.
/// Does NOT free `user_data`; the [moq_consume_audio] `on_read` callback
/// still fires once more with a terminal `0` (or a negative error), which is
/// where `user_data` should be released.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_audio_cancel(track: u32) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		State::lock().consume.track_close(track)
	})
}

/// Read an encoded media frame, gap, or encoder end delivered by a media callback.
/// Payload and timestamp pointers borrow the read until [`moq_consume_read_free`].
///
/// # Safety
/// - `dst` must point to a writable [`moq_media_read`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_read(read: u32, dst: *mut moq_media_read) -> i32 {
	ffi::enter(move || {
		let read = ffi::parse_id(read)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let read = State::lock().consume.read(read)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(read) };
		Ok(())
	})
}

/// Free an encoded media read delivered by [`moq_consume_video`] or [`moq_consume_audio`].
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_read_free(read: u32) -> i32 {
	ffi::enter(move || {
		let read = ffi::parse_id(read)?;
		State::lock().consume.read_free(read)
	})
}

/// Wait until a broadcast ends: its publisher closed it, or every producer of it left.
///
/// `on_closed` fires exactly once: `0` when the broadcast ended or [moq_consume_closed_cancel]
/// stopped the wait, or a negative error when the session driving it failed first. Release
/// `user_data` there. Returns a positive watcher handle, or a negative code on failure.
///
/// # Safety
/// - `on_closed` must be non-NULL, and `user_data` valid until it fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_closed(
	broadcast: u32,
	on_closed: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let on_closed = unsafe { ffi::OnStatus::new(user_data, on_closed)? };
		State::lock().consume.closed(broadcast, on_closed)
	})
}

/// Stop a wait started by [moq_consume_closed]; its callback still fires once with `0`.
///
/// Returns zero, or a negative code if the wait already ended.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_closed_cancel(watcher: u32) -> i32 {
	ffi::enter(move || {
		let watcher = ffi::parse_id(watcher)?;
		State::lock().consume.closed_cancel(watcher)
	})
}

/// Close a broadcast consumer and clean up its resources.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_close(consume: u32) -> i32 {
	ffi::enter(move || {
		let consume = ffi::parse_id(consume)?;
		State::lock().consume.close(consume)
	})
}

/// Subscribe to a raw track by name, delivering each frame's payload as-is.
///
/// This is the counterpart to [moq_publish_track]: no catalog lookup or
/// container parsing. `on_read` is called with a positive read ID for each
/// frame in start order, and for each gap: groups the reader read past, whether
/// skipped or failed partway through, after which the track reads on. It is then
/// called exactly once more with a terminal code: `0` (closed cleanly) or a
/// negative error, which means only that the track itself ended. After the
/// terminal (`<= 0`) callback, `on_read` is never called again and `user_data` is
/// never touched again, so release `user_data` there. The terminal callback fires
/// even after [moq_consume_track_cancel]. Read each with [moq_consume_track_read] and
/// release it with [moq_consume_track_read_free]. Pass NULL for `subscription`
/// to use moq-net defaults.
///
/// Returns a non-zero handle to the track on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
/// - The caller must ensure that subscription is either NULL or a valid pointer to a [moq_subscription] struct,
///   whose `ranges` is NULL or points to `ranges_len` ranges.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_read` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_track(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	subscription: *const moq_subscription,
	on_read: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let subscription = unsafe { subscription.as_ref() }
			.map(|subscription| unsafe { parse_subscription(subscription) })
			.transpose()?;
		let on_read = unsafe { ffi::OnStatus::new(user_data, on_read)? };
		State::lock().consume.raw_track(broadcast, name, subscription, on_read)
	})
}

/// Update a raw track subscription's delivery preferences.
///
/// Pass NULL for `subscription` to reset to moq-net defaults.
///
/// A range with no start that the subscription already asks, with the same end, keeps the live
/// join it was subscribed with: a changed `delay.min_us` joins only the ranges the update adds.
///
/// Returns a zero on success, or a negative code on failure, such as a range time on an
/// untimed track, which leaves the subscription as it was. An update made before the
/// subscription is established applies once it is, so a refusal then ends the consumer
/// through its callback instead.
///
/// # Safety
/// - The caller must ensure that subscription is either NULL or a valid pointer to a [moq_subscription] struct,
///   whose `ranges` is NULL or points to `ranges_len` ranges.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_track_update(track: u32, subscription: *const moq_subscription) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		let subscription = unsafe { subscription.as_ref() }
			.map(|subscription| unsafe { parse_subscription(subscription) })
			.transpose()?;
		State::lock().consume.raw_track_update(track, subscription)
	})
}

/// Read a frame or gap delivered via the [moq_consume_track] callback.
///
/// A frame fills `dst.frame`: its payload, and its timestamp, the group's unscaled key on a
/// scale-less track. `dst.frame.keyframe` is reported as false because raw tracks do not parse
/// codec metadata. A gap fills `dst.gap`: the groups read past and why. Every pointer is valid
/// until the read is released with [moq_consume_track_read_free].
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_raw_read] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_track_read(read: u32, dst: *mut moq_raw_read) -> i32 {
	ffi::enter(move || {
		let read = ffi::parse_id(read)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let read = State::lock().consume.raw_read(read)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(read) };
		Ok(())
	})
}

/// Free a read delivered via the [moq_consume_track] callback, releasing its payload.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_track_read_free(read: u32) -> i32 {
	ffi::enter(move || {
		let read = ffi::parse_id(read)?;
		State::lock().consume.raw_read_free(read)
	})
}

/// Ask a raw track's publisher for a group starting after the newest one held, judged by the
/// track's [moq_track_info] `refresh` fields. The new group arrives through the
/// [moq_consume_track] callback like any other.
///
/// The request is sent once the newest group is old enough, when whatever serves the track
/// reads it: the session forwarding it upstream, or a local publisher waiting in
/// [moq_publish_demand_refresh]. Concurrent calls share one request.
///
/// `on_refresh` fires exactly once: `MOQ_REFRESH_SENT` once the request is sent, or at once
/// when there is nothing to send (a track that does not refresh, a ratio the newest group is
/// under, a subscription with no group yet, or a request already sent), or when a newer group
/// lands first; `0` once [moq_consume_track_refresh_cancel] withdrew it or the subscription
/// ended first; or a negative code when the track aborted.
///
/// Returns a non-zero handle to the wait, or a negative code, in which case `on_refresh` never
/// fires.
///
/// # Safety
/// - `on_refresh` must be non-NULL, and `user_data` valid until it fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_track_refresh(
	track: u32,
	on_refresh: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		let on_refresh = unsafe { ffi::OnStatus::new(user_data, on_refresh)? };
		State::lock().consume.raw_track_refresh(track, on_refresh)
	})
}

/// Withdraw a [moq_consume_track_refresh] request not yet sent. One already sent stays sent.
///
/// Returns zero on success, or a negative code if the wait already ended. Its `on_refresh`
/// still fires once, with `0` unless the request was sent first.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_track_refresh_cancel(refresh: u32) -> i32 {
	ffi::enter(move || {
		let refresh = ffi::parse_id(refresh)?;
		State::lock().consume.raw_track_refresh_close(refresh)
	})
}

/// Stop a raw track consumer's background task.
///
/// Returns immediately: zero on success, or a negative code if already closed.
/// Does NOT free `user_data`; the [moq_consume_track] `on_read` callback still
/// fires once more with a terminal `0` (or a negative error), which is where
/// `user_data` should be released. Reads already delivered via the callback
/// remain valid until released with [moq_consume_track_read_free].
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_track_cancel(track: u32) -> i32 {
	ffi::enter(move || {
		let track = ffi::parse_id(track)?;
		State::lock().consume.raw_track_close(track)
	})
}

/// Subscribe to a track's metadata by name: each frame's header, without its payload.
///
/// A subscription of its own beside any [moq_consume_track] of the same track. Over moq-lite-07
/// no payload crosses a hop for it; over an older version it rides the track's payload
/// subscription and drops the payload. To read the payload after all, subscribe to the track
/// from the group reached.
///
/// `on_read` is called with a [moq_meta_read] for each frame's header, group by group in start
/// order as [moq_consume_track] delivers frames, and with a `MOQ_RAW_READ_GAP` for groups the read
/// gave up on: a group that failed partway, one stalled past `delay.max` behind newer groups, or
/// ones the publisher dropped. The track reads on after a gap. Each read is borrowed only for the call: copy what you keep. It is then
/// called exactly once more with a NULL read and a terminal code: `0` (closed cleanly) or a
/// negative error, which means only that the track itself ended. After the terminal callback,
/// `on_read` is never called again and `user_data` is never touched again, so release
/// `user_data` there. The terminal callback fires even after [moq_consume_meta_cancel]. Pass
/// NULL for `subscription` to use the [moq_consume_track] defaults.
///
/// Returns a non-zero handle to the subscription on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
/// - The caller must ensure that subscription is either NULL or a valid pointer to a [moq_subscription] struct,
///   whose `ranges` is NULL or points to `ranges_len` ranges.
/// - The caller must keep `user_data` valid until the terminal (NULL read) `on_read` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_meta(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	subscription: *const moq_subscription,
	on_read: ffi::moq_meta_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let subscription = unsafe { subscription.as_ref() }
			.map(|subscription| unsafe { parse_subscription(subscription) })
			.transpose()?;
		let on_read = unsafe { ffi::OnMeta::new(user_data, on_read)? };
		State::lock().consume.meta_track(broadcast, name, subscription, on_read)
	})
}

/// Update a metadata subscription's delivery preferences, as [moq_consume_track_update] does.
///
/// # Safety
/// - The caller must ensure that subscription is either NULL or a valid pointer to a [moq_subscription] struct,
///   whose `ranges` is NULL or points to `ranges_len` ranges.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_meta_update(meta: u32, subscription: *const moq_subscription) -> i32 {
	ffi::enter(move || {
		let meta = ffi::parse_id(meta)?;
		let subscription = unsafe { subscription.as_ref() }
			.map(|subscription| unsafe { parse_subscription(subscription) })
			.transpose()?;
		State::lock().consume.meta_track_update(meta, subscription)
	})
}

/// Stop a metadata subscription's background task.
///
/// Returns immediately: zero on success, or a negative code if already closed. Does NOT free
/// `user_data`; the [moq_consume_meta] `on_read` callback still fires once more with a NULL
/// read and a terminal `0` (or a negative error), which is where `user_data` should be released.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_meta_cancel(meta: u32) -> i32 {
	ffi::enter(move || {
		let meta = ffi::parse_id(meta)?;
		State::lock().consume.meta_track_close(meta)
	})
}

/// Subscribe to a live datagram track by name, at the given subscriber priority.
///
/// The datagram counterpart to [moq_consume_track], on its own subscription, delivering the
/// datagrams sent once the publisher answered it. `on_datagram`
/// is called with a positive datagram ID for each datagram in arrival order, then exactly
/// once more with a terminal code: `0` (closed cleanly) or a negative error. After the
/// terminal (`<= 0`) callback, `on_datagram` is never called again and `user_data` is never
/// touched again, so release `user_data` there. The terminal callback fires even after
/// [moq_consume_datagrams_cancel]. Read each datagram with [moq_consume_datagram] and release
/// it with [moq_consume_datagram_free]. Datagrams arrive only over datagram-capable
/// transports on lite-05 and newer moq-lite; there is no stream fallback.
///
/// Returns a non-zero handle to the subscription on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that name is a valid pointer to name_len bytes of data.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_datagram` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_datagrams(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	priority: i8,
	on_datagram: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let on_datagram = unsafe { ffi::OnStatus::new(user_data, on_datagram)? };
		State::lock()
			.consume
			.datagram_track(broadcast, name, priority, on_datagram)
	})
}

/// Read a datagram delivered via the [moq_consume_datagrams] callback.
///
/// Fills `dst.payload` / `dst.payload_size` (valid until the datagram is released with
/// [moq_consume_datagram_free]), plus `dst.timestamp` (a bare unscaled key on a scale-less
/// track, and valid as long as the payload).
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure that `dst` is a valid pointer to a [moq_datagram] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_datagram(datagram: u32, dst: *mut moq_datagram) -> i32 {
	ffi::enter(move || {
		let datagram = ffi::parse_id(datagram)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().consume.datagram(datagram)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Free a datagram delivered via the [moq_consume_datagrams] callback, releasing its payload.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_datagram_free(datagram: u32) -> i32 {
	ffi::enter(move || {
		let datagram = ffi::parse_id(datagram)?;
		State::lock().consume.datagram_close(datagram)
	})
}

/// Stop a datagram subscription's background task.
///
/// Returns immediately: zero on success, or a negative code if already closed. Does NOT free
/// `user_data`; the [moq_consume_datagrams] `on_datagram` callback still fires once more with a
/// terminal `0` (or a negative error), which is where `user_data` should be released. Datagrams
/// already delivered via the callback remain valid until released with [moq_consume_datagram_free].
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_datagrams_cancel(task: u32) -> i32 {
	ffi::enter(move || {
		let task = ffi::parse_id(task)?;
		State::lock().consume.datagram_track_close(task)
	})
}

/// Subscribe to a JSON snapshot track (lossy latest-value) by name.
///
/// `on_value` is called with a positive value ID for each state, in order; a group superseded by
/// a newer one before it is read is skipped, so a slow reader stays bounded. It is called exactly once more
/// with a terminal `0` (track ended / closed) or a negative error, after which `user_data` is
/// never touched again, so release it there. Read each value with [moq_consume_json_value] and
/// release it with [moq_consume_json_value_free]. A compressed track reads like a plain one.
///
/// Returns a non-zero handle to the task on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `name` is a valid pointer to `name_len` bytes.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_value` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_json_snapshot(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	on_value: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let on_value = unsafe { ffi::OnStatus::new(user_data, on_value)? };
		State::lock().consume.json_snapshot(broadcast, name, on_value)
	})
}

/// Subscribe to a JSON stream track (lossless append-log) by name.
///
/// `on_value` is called with a positive value ID for each record, in order, then once more with
/// a terminal `0` or negative error where `user_data` should be released. Read each value with
/// [moq_consume_json_value] and release it with [moq_consume_json_value_free].
///
/// Returns a non-zero handle to the task on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `name` is a valid pointer to `name_len` bytes.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_value` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_json_stream(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	on_value: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let on_value = unsafe { ffi::OnStatus::new(user_data, on_value)? };
		State::lock().consume.json_stream(broadcast, name, on_value)
	})
}

/// Subscribe to a JSON window track (a sliding run of records) by name.
///
/// `on_event` is called with a positive event ID for each push, pop, and skip, in order, then once
/// more with a terminal `0` or negative error where `user_data` should be released. Group rolls
/// never surface: a restated record this reader already has yields nothing. Read each event with
/// [moq_consume_json_window_event] and release it with [moq_consume_json_window_event_free]. Stop
/// with [moq_consume_json_cancel].
///
/// Returns a non-zero handle to the task on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `name` is a valid pointer to `name_len` bytes.
/// - The caller must keep `user_data` valid until the terminal (`<= 0`) `on_event` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_json_window(
	broadcast: u32,
	name: *const c_char,
	name_len: usize,
	on_event: ffi::moq_status_callback,
	user_data: *mut c_void,
) -> i32 {
	ffi::enter(move || {
		let broadcast = ffi::parse_id(broadcast)?;
		let name = unsafe { ffi::parse_str(name, name_len)? };
		let on_event = unsafe { ffi::OnStatus::new(user_data, on_event)? };
		State::lock().consume.json_window(broadcast, name, on_event)
	})
}

/// Read a JSON window event delivered via a [moq_consume_json_window] callback.
///
/// Fills `dst` with the change and its frame timestamp; `dst.json` is valid until the event is
/// released with [moq_consume_json_window_event_free].
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `dst` is a valid pointer to a [moq_json_window_event] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_json_window_event(event: u32, dst: *mut moq_json_window_event) -> i32 {
	ffi::enter(move || {
		let event = ffi::parse_id(event)?;
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().consume.json_window_event(event)?;
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Release a JSON window event delivered via a [moq_consume_json_window] callback.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_json_window_event_free(event: u32) -> i32 {
	ffi::enter(move || {
		let event = ffi::parse_id(event)?;
		State::lock().consume.json_window_event_close(event)
	})
}

/// Read a JSON value delivered via a [moq_consume_json_snapshot] or [moq_consume_json_stream] callback.
///
/// Fills `dst.json` / `dst.json_len` and the frame timestamp; both pointers are valid until the value is released
/// with [moq_consume_json_value_free].
///
/// Returns a zero on success, or a negative code on failure.
///
/// # Safety
/// - The caller must ensure `dst` is a valid pointer to a [moq_json_value] struct.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_consume_json_value(value: u32, dst: *mut moq_json_value) -> i32 {
	ffi::enter(move || {
		let value = ffi::parse_id(value)?;
		// SAFETY: this only validates the pointer; the caller provides writable storage for one value.
		let dst = unsafe { ffi::out_ptr(dst)? };
		let value = State::lock().consume.json_value(value)?;
		// SAFETY: `out_ptr` validated `dst`, and the caller guarantees it is writable.
		unsafe { dst.write(value) };
		Ok(())
	})
}

/// Release a JSON value delivered via a consumer callback.
///
/// Returns a zero on success, or a negative code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_json_value_free(value: u32) -> i32 {
	ffi::enter(move || {
		let value = ffi::parse_id(value)?;
		State::lock().consume.json_value_close(value)
	})
}

/// Stop a JSON consumer's background task (snapshot, stream, or window).
///
/// Returns immediately: zero on success, or a negative code if already closed. Does NOT free
/// `user_data`; the callback still fires once more with a terminal `0` (or a negative error),
/// which is where `user_data` should be released. Values and window events already delivered
/// remain valid until released with [moq_consume_json_value_free] or
/// [moq_consume_json_window_event_free].
#[unsafe(no_mangle)]
pub extern "C" fn moq_consume_json_cancel(task: u32) -> i32 {
	ffi::enter(move || {
		let task = ffi::parse_id(task)?;
		State::lock().consume.json_close(task)
	})
}
