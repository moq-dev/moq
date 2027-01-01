//! Publish and consume media catalogs and encoded frames.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::task::{Poll, ready};

use bytes::Buf;
use moq_mux::catalog::hang::Extra;

use crate::consumer::{MoqBroadcastConsumer, MoqFetchGroupOptions, MoqGroupConsumer, MoqSubscription};
use crate::demand::MoqTrackDemand;
use crate::error::MoqError;
use crate::ffi::{Poisonable, Polled};
use crate::producer::{Child, Hold, MoqBroadcastProducer, MoqTrackRequest, Owner};

/// A width and height in pixels.
#[derive(Clone, uniffi::Record)]
pub struct MoqDimensions {
	/// The width in pixels.
	pub width: u32,
	/// The height in pixels.
	pub height: u32,
}

/// Where an audio or video decoder starts on a track that already holds groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum MoqDecodeStart {
	/// Reach back by the maximum delay (zero by default) plus any audio warmup.
	/// Pass a delay with both `min` and `max` unset
	/// to decode every cached group.
	#[default]
	Oldest,
	/// The group covering the live edge less the playout delay (and an audio track's warmup),
	/// as far back as the max delay and the track's max age keep groups, skipping the older
	/// cached backlog. What a live player wants. A reopened decoder reaches back over media it
	/// may already have played, which a player switching renditions trims at what it played
	/// last. Opening waits for the track's live edge, or its end.
	Latest,
}

/// Catalog properties shared by every video rendition.
///
/// Passing an absent field clears it from the next catalog snapshot rather than preserving the
/// previous value.
#[derive(Clone, Default, uniffi::Record)]
pub struct MoqVideoProperties {
	/// Final rendered size after rotation, or absent to clear the explicit display size.
	#[uniffi(default = None)]
	pub display: Option<MoqDimensions>,

	/// Clockwise rotation in degrees, or absent to clear the explicit rotation.
	#[uniffi(default = None)]
	pub rotation: Option<f64>,

	/// Whether to flip horizontally after rotation, or absent to clear the explicit value.
	#[uniffi(default = None)]
	pub flip: Option<bool>,
}

/// How a track's frames are packaged, as advertised in the catalog.
#[derive(Clone, uniffi::Enum)]
pub enum MoqContainer {
	/// The legacy hang container.
	Legacy,
	/// CMAF (fMP4), carrying the initialization segment.
	Cmaf {
		/// The CMAF initialization segment.
		init: Vec<u8>,
	},
	/// LOC, the low-overhead container.
	Loc,
	/// Zero-byte header: raw codec payload timed by the MoQ transport timestamp (DTS == PTS).
	Raw,
	/// QUIC varint composition time offset (in track timescale) followed by the raw codec payload.
	Cts,
	/// A container this version of the bindings cannot name yet. Subscribing to it fails.
	Unknown,
}

impl MoqContainer {
	/// Convert a catalog container, or `None` if its `kind` is not recognized.
	///
	/// A rendition we can't parse is dropped from the catalog we hand to bindings, per the
	/// hang spec: a consumer must ignore a rendition whose container it doesn't recognize.
	fn from_catalog(container: &hang::catalog::Container) -> Option<Self> {
		match container {
			hang::catalog::Container::Legacy => Some(Self::Legacy),
			hang::catalog::Container::Cmaf { init, .. } => Some(Self::Cmaf { init: init.to_vec() }),
			hang::catalog::Container::Loc => Some(Self::Loc),
			hang::catalog::Container::Raw => Some(Self::Raw),
			hang::catalog::Container::Cts => Some(Self::Cts),
			hang::catalog::Container::Unknown(unknown) => {
				tracing::warn!(kind = unknown.kind(), "ignoring unknown container");
				None
			}
			// Not `{other:?}`: an unknown container keeps every JSON field, so it can be megabytes.
			_ => {
				tracing::warn!("ignoring unsupported container");
				None
			}
		}
	}
}

impl TryFrom<MoqContainer> for hang::catalog::Container {
	type Error = MoqError;

	fn try_from(container: MoqContainer) -> Result<Self, MoqError> {
		Ok(match container {
			MoqContainer::Legacy => Self::Legacy,
			MoqContainer::Cmaf { init } => Self::Cmaf { init: init.into() },
			MoqContainer::Loc => Self::Loc,
			MoqContainer::Raw => Self::Raw,
			MoqContainer::Cts => Self::Cts,
			MoqContainer::Unknown => {
				return Err(MoqError::UnsupportedConfig {
					reason: "unknown container".into(),
				});
			}
		})
	}
}

/// A catalog snapshot describing the available media renditions.
#[derive(uniffi::Record)]
pub struct MoqCatalog {
	/// Video renditions keyed by their catalog IDs.
	pub video: HashMap<String, MoqVideo>,
	/// Audio renditions keyed by their catalog IDs.
	pub audio: HashMap<String, MoqAudio>,
	/// The final rendered size after rotation, when specified.
	pub display: Option<MoqDimensions>,
	/// The clockwise rotation in degrees, when specified.
	pub rotation: Option<f64>,
	/// Whether to flip horizontally after rotation, when specified.
	pub flip: Option<bool>,
	/// Application extensions only, keyed by section name, each value a JSON string.
	/// Republish these with
	/// [`set_section`](MoqMediaCatalogProducer::set_section).
	pub sections: HashMap<String, String>,
	/// Read-only standard sections as JSON strings, present only when non-empty:
	/// `text`, `thumbnail`, `sync`, `json`, `binary`, `stats`, `echo`, and `include`.
	/// Dedicated producers such as [`MoqJsonSnapshotProducer`](crate::json::MoqJsonSnapshotProducer)
	/// and [`MoqJsonStreamProducer`](crate::json::MoqJsonStreamProducer) publish these.
	pub standard_sections: HashMap<String, String>,
	/// When this catalog takes effect on the broadcast's media timeline: it describes media at
	/// and after this timestamp. On a scale-less catalog track this is the
	/// [unscaled](MoqTimestamp::unscaled) group key, and the catalog applies on arrival.
	pub timestamp: MoqTimestamp,
}

/// A video rendition and the configuration needed to decode it.
#[derive(Clone, uniffi::Record)]
pub struct MoqVideo {
	/// Inclusive presentation start in `timescale` units.
	#[uniffi(default = None)]
	pub start: Option<u64>,
	/// Exclusive presentation end in `timescale` units.
	#[uniffi(default = None)]
	pub end: Option<u64>,
	/// Presentation units per second, defaulting to 1000.
	#[uniffi(default = 1000)]
	pub timescale: u32,
	/// Human-readable rendition name for track pickers.
	#[uniffi(default = None)]
	pub label: Option<String>,
	/// The broadcast serving this rendition's track, relative to the catalog's own broadcast
	/// (e.g. `./source`). Absent or empty means the catalog's broadcast.
	#[uniffi(default = None)]
	pub broadcast: Option<String>,
	/// The track's name in its broadcast, when it differs from the rendition's ID. Absent means
	/// the ID is the track name.
	#[uniffi(default = None)]
	pub track: Option<String>,
	/// The codec string identifying this rendition's encoded format.
	pub codec: String,
	/// The codec initialization bytes, when required.
	pub description: Option<Vec<u8>>,
	/// The encoded pixel dimensions.
	pub coded: Option<MoqDimensions>,
	/// The aspect ratio the whole picture is displayed at; absent means the decoded shape.
	pub display_aspect: Option<MoqDimensions>,
	/// The maximum encoded bitrate in bits per second.
	pub bitrate: Option<u64>,
	/// Whether this rendition may be selected; when false, no frames are coming.
	#[uniffi(default = true)]
	pub enabled: bool,
	/// Higher values are preferred; compatibility transcodes use -1 and the default is 0.
	#[uniffi(default = 0)]
	pub preference: i32,
	/// The frame rate in frames per second, when specified.
	pub framerate: Option<f64>,
	/// The publisher's worst-case delay between a frame being ready and its flush, which
	/// floors an estimated playout delay. Absent means frames flush at once.
	#[uniffi(default = None)]
	pub jitter: Option<std::time::Duration>,
	/// The framing used to carry this rendition.
	pub container: MoqContainer,
}

/// An audio rendition and the configuration needed to decode it.
#[derive(Clone, uniffi::Record)]
pub struct MoqAudio {
	/// Inclusive presentation start in `timescale` units.
	#[uniffi(default = None)]
	pub start: Option<u64>,
	/// Exclusive presentation end in `timescale` units.
	#[uniffi(default = None)]
	pub end: Option<u64>,
	/// Presentation units per second, defaulting to 1000.
	#[uniffi(default = 1000)]
	pub timescale: u32,
	/// Human-readable rendition name for track pickers.
	#[uniffi(default = None)]
	pub label: Option<String>,
	/// The broadcast serving this rendition's track, relative to the catalog's own broadcast
	/// (e.g. `./source`). Absent or empty means the catalog's broadcast.
	#[uniffi(default = None)]
	pub broadcast: Option<String>,
	/// The track's name in its broadcast, when it differs from the rendition's ID. Absent means
	/// the ID is the track name.
	#[uniffi(default = None)]
	pub track: Option<String>,
	/// The codec string identifying this rendition's encoded format.
	pub codec: String,
	/// The codec initialization bytes, when required.
	pub description: Option<Vec<u8>>,
	/// The number of samples per second.
	pub sample_rate: u32,
	/// The number of audio channels.
	pub channel_count: u32,
	/// The maximum encoded bitrate in bits per second.
	pub bitrate: Option<u64>,
	/// Whether this rendition may be selected; when false, no frames are coming.
	#[uniffi(default = true)]
	pub enabled: bool,
	/// Whether this rendition may be selected automatically. Explicit viewers may still select it.
	#[uniffi(default = true)]
	pub autoselect: bool,
	/// Higher values are preferred after explicit viewer track or language choices.
	#[uniffi(default = 0)]
	pub preference: i32,
	/// The framing used to carry this rendition.
	pub container: MoqContainer,
	/// The publisher's worst-case delay between a frame being ready and its flush, which
	/// floors an estimated playout delay. Absent means frames flush at once.
	#[uniffi(default = None)]
	pub jitter: Option<std::time::Duration>,
	/// How much media a decoder needs before its output is clean: after a join, decode from the
	/// group start, present at the start plus this, and join that much earlier. Absent means none.
	/// [`MoqMediaTrackConsumer::subscribe`] and the decoding consumers start this much earlier.
	#[uniffi(default = None)]
	pub warmup: Option<std::time::Duration>,
}

/// An exact timestamp, `value` units at `scale` units per second, mirroring [`moq_net::Timestamp`].
///
/// Reads carry the scale the publisher wrote, so a tick such as 90 kHz survives a read and
/// republish exactly. Writing one past the bounds below is refused with [`MoqError::TimeOverflow`].
///
/// A scale-less track has no time, so there `scale` is null and `value` is the frame's group
/// key (a datagram's key), as [`moq_net::Timestamp::unscaled`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct MoqTimestamp {
	/// The time in `scale` units, at most `2^61 - 1`, or the group key when unscaled.
	pub value: u64,
	/// Units per second, non-zero and at most `2^62 - 1`, or null on a scale-less track.
	pub scale: Option<u64>,
}

impl MoqTimestamp {
	/// The scale-less timestamp at group key `key`.
	pub fn unscaled(key: u64) -> Self {
		Self {
			value: key,
			scale: None,
		}
	}

	/// This as the exclusive end of a media track, which always has a time.
	pub(crate) fn end(self) -> Result<moq_net::Timestamp, MoqError> {
		if self.scale.is_none() {
			return Err(MoqError::Invalid {
				reason: "a media track's end needs a scaled timestamp".into(),
			});
		}
		Ok(self.try_into()?)
	}
}

impl From<moq_net::Timestamp> for MoqTimestamp {
	fn from(timestamp: moq_net::Timestamp) -> Self {
		Self {
			value: timestamp.value(),
			scale: timestamp.scale().map(moq_net::Timescale::as_u64),
		}
	}
}

impl TryFrom<MoqTimestamp> for moq_net::Timestamp {
	type Error = moq_net::TimeOverflow;

	fn try_from(timestamp: MoqTimestamp) -> Result<Self, Self::Error> {
		match timestamp.scale {
			Some(scale) => Self::from_scale(timestamp.value, scale),
			None => Ok(Self::unscaled(timestamp.value)),
		}
	}
}

/// A payload and the time it should be presented.
///
/// The unit of both writing and raw reading: every producer write takes one of these, and a
/// raw (non-media) read returns one. Media reads carry a [`MoqMediaFrame`] in their frame
/// variant, which adds the codec-derived keyframe flag.
#[derive(Clone, uniffi::Record)]
pub struct MoqFrame {
	/// The frame payload.
	pub payload: Vec<u8>,
	/// Presentation timestamp, or the [unscaled](MoqTimestamp::unscaled) group key on a
	/// scale-less track, on both publish and receive.
	pub timestamp: MoqTimestamp,
}

/// A frame's header without its payload, as a metadata subscription reads it
/// ([`MoqMetaGroup::next_header`](crate::consumer::MoqMetaGroup::next_header)).
#[derive(Clone, Copy, uniffi::Record)]
pub struct MoqFrameHeader {
	/// The frame's declared plain payload size in bytes; 0 for a real empty frame.
	pub size: u64,
	/// Presentation timestamp, or the [unscaled](MoqTimestamp::unscaled) group key on a
	/// scale-less track.
	pub timestamp: MoqTimestamp,
}

/// A [`MoqFrame`] plus the codec metadata a media track carries.
#[derive(Clone, uniffi::Record)]
pub struct MoqMediaFrame {
	/// The frame payload.
	pub payload: Vec<u8>,
	/// Presentation timestamp.
	pub timestamp: MoqTimestamp,
	/// Whether this frame opens a group or is a video keyframe; audio is true only at a group start.
	pub keyframe: bool,
}

/// A datagram payload keyed by its timestamp.
#[derive(uniffi::Record)]
pub struct MoqDatagram {
	/// The datagram's key: its presentation timestamp, or a bare
	/// [unscaled](MoqTimestamp::unscaled) key on a scale-less track, on both publish and
	/// receive. The same key always carries the same payload.
	pub timestamp: MoqTimestamp,
	/// Datagram payload; keep it well below the path MTU so each hop can carry it.
	pub payload: Vec<u8>,
}

/// Caller-provided video catalog fields for [`MoqVideoInit`].
///
/// Every field is optional and fills only a gap the stream leaves; a value the stream detects wins.
/// The catalog declares a bitrate or frame rate only when it is hinted here.
/// Publishing the catalog before the first keyframe needs at least the codec, which comes from the
/// [`MoqVideoInit`] format. Audio has no equivalent: it resolves entirely from its init bytes.
#[derive(Clone, Default, uniffi::Record)]
pub struct MoqVideoHint {
	/// The encoded pixel dimensions.
	#[uniffi(default = None)]
	pub coded: Option<MoqDimensions>,
	/// The aspect ratio the whole picture is displayed at, not the sample aspect. Absent means the
	/// decoded shape.
	#[uniffi(default = None)]
	pub display_aspect: Option<MoqDimensions>,
	/// The maximum bitrate in bits per second.
	#[uniffi(default = None)]
	pub bitrate: Option<u64>,
	/// The frame rate in frames per second.
	#[uniffi(default = None)]
	pub framerate: Option<f64>,
	/// Whether the decoder should optimize for latency.
	#[uniffi(default = None)]
	pub optimize_for_latency: Option<bool>,
}

/// A single audio codec an importer can parse.
///
/// An immutable object so adding a format later does not break callers
/// switching over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqAudioFormat(moq_mux::import::AudioFormat);

#[uniffi::export]
impl MoqAudioFormat {
	/// Advanced Audio Coding, configured by an AudioSpecificConfig.
	#[uniffi::constructor]
	pub fn aac() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::AudioFormat::Aac))
	}

	/// Opus, configured by an OpusHead.
	#[uniffi::constructor]
	pub fn opus() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::AudioFormat::Opus))
	}

	/// FLAC, configured by the `fLaC` marker plus its STREAMINFO block.
	#[uniffi::constructor]
	pub fn flac() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::AudioFormat::Flac))
	}

	/// MPEG-1/2 Audio Layer III.
	#[uniffi::constructor]
	pub fn mp3() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::AudioFormat::Mp3))
	}

	/// The format's lowercase name, such as `opus`.
	pub fn name(&self) -> String {
		self.0.to_string()
	}
}

/// A single video codec an importer can parse.
///
/// H.264 and H.265 appear twice each because the input framing differs: `avc1`/`hvc1` are
/// length-prefixed with an out-of-band config record, while `h264`/`h265` are a raw Annex B
/// elementary stream with the parameter sets inline.
///
/// An immutable object so adding a format later does not break callers
/// switching over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqVideoFormat(moq_mux::import::VideoFormat);

#[uniffi::export]
impl MoqVideoFormat {
	/// H.264, length-prefixed NALUs with an out-of-band avcC.
	#[uniffi::constructor]
	pub fn avc1() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::VideoFormat::Avc1))
	}

	/// H.264, a raw Annex B elementary stream with inline SPS/PPS.
	#[uniffi::constructor]
	pub fn h264() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::VideoFormat::H264))
	}

	/// H.265, length-prefixed NALUs with an out-of-band hvcC.
	#[uniffi::constructor]
	pub fn hvc1() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::VideoFormat::Hvc1))
	}

	/// H.265, a raw Annex B elementary stream with inline parameter sets.
	#[uniffi::constructor]
	pub fn h265() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::VideoFormat::H265))
	}

	/// AV1.
	#[uniffi::constructor]
	pub fn av01() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::VideoFormat::Av01))
	}

	/// VP8.
	#[uniffi::constructor]
	pub fn vp8() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::VideoFormat::Vp8))
	}

	/// VP9.
	#[uniffi::constructor]
	pub fn vp9() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::VideoFormat::Vp9))
	}

	/// The format's lowercase name, such as `avc1`.
	pub fn name(&self) -> String {
		self.0.to_string()
	}
}

/// A container that publishes its own tracks, which may be more than one.
///
/// An immutable object so adding a format later does not break callers
/// switching over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqContainerFormat(moq_mux::import::ContainerFormat);

#[uniffi::export]
impl MoqContainerFormat {
	/// Fragmented MP4 / CMAF, split into one frame per sample.
	#[uniffi::constructor]
	pub fn fmp4() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::ContainerFormat::Fmp4))
	}

	/// Matroska / WebM.
	#[uniffi::constructor]
	pub fn mkv() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::ContainerFormat::Mkv))
	}

	/// MPEG-2 transport stream.
	#[uniffi::constructor]
	pub fn ts() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::ContainerFormat::Ts))
	}

	/// Flash Video, as used by RTMP.
	#[uniffi::constructor]
	pub fn flv() -> Arc<Self> {
		Arc::new(Self(moq_mux::import::ContainerFormat::Flv))
	}

	/// The format's lowercase name, such as `fmp4`.
	pub fn name(&self) -> String {
		self.0.to_string()
	}
}

/// What an audio publish needs: a format, its codec init bytes, and an optional label.
///
/// `data` is required: an audio importer cannot resolve its config from frames, so it needs the
/// OpusHead / AudioSpecificConfig / STREAMINFO up front.
#[derive(Clone, uniffi::Record)]
pub struct MoqAudioInit {
	/// The audio codec.
	pub format: Arc<MoqAudioFormat>,
	/// Codec init bytes. Required: audio has no in-band config.
	pub data: Vec<u8>,
	/// Human-readable rendition name for a track picker.
	#[uniffi(default = None)]
	pub label: Option<String>,
}

/// What a video publish needs: a format, optional init bytes, a label, and hints.
///
/// `data` may be empty for a format that resolves in band. A [`hint`](Self::hint) pins catalog
/// fields the stream never reveals (bitrate) or publishes the catalog before the first keyframe.
#[derive(Clone, uniffi::Record)]
pub struct MoqVideoInit {
	/// The video codec.
	pub format: Arc<MoqVideoFormat>,
	/// Codec init bytes (an avcC, an hvcC, ...). May be empty for a format that resolves in band.
	pub data: Vec<u8>,
	/// Human-readable rendition name for a track picker.
	#[uniffi(default = None)]
	pub label: Option<String>,
	/// Catalog fields the stream cannot reveal itself.
	#[uniffi(default = None)]
	pub hint: Option<MoqVideoHint>,
	/// The next lower video rendition of the same source, when this one is published beside
	/// it. This track then sits one priority below it, so a bandwidth allocator funds the
	/// lower rendition first.
	#[uniffi(default = None)]
	pub lower: Option<MoqMediaProducer>,
}

/// A single-track media producer of either kind, such as a rendition's [`lower`](MoqVideoInit::lower).
#[derive(Clone, uniffi::Enum)]
pub enum MoqMediaProducer {
	/// Imports complete encoded frames.
	Track {
		/// The frame producer.
		producer: Arc<MoqMediaTrackProducer>,
	},
	/// Imports a byte stream.
	Stream {
		/// The byte-stream producer.
		producer: Arc<MoqMediaTrackStreamProducer>,
	},
}

impl MoqMediaProducer {
	/// The priority of the video track this producer publishes.
	fn video_priority(&self) -> Result<i8, MoqError> {
		match self {
			Self::Track { producer } => {
				let guard = producer.inner.lock().checked()?;
				guard
					.as_ref()
					.ok_or(MoqError::Closed)?
					.video
					.ok_or_else(|| MoqError::Codec {
						reason: "the lower rendition is not a video track".into(),
					})
			}
			Self::Stream { producer } => Ok(producer
				.inner
				.lock()
				.checked()?
				.as_ref()
				.ok_or(MoqError::Closed)?
				.priority),
		}
	}
}

/// Shares one source's timestamp offset across containers without keeping its broadcast open.
#[derive(uniffi::Object)]
pub struct MoqMediaTimebase {
	owner: Weak<Owner>,
	// Stable identity even when a Rust caller unwraps the outer Arc and moves the handle.
	key: Arc<()>,
}

#[uniffi::export]
impl MoqMediaTimebase {
	/// Create a source timebase owned by this broadcast.
	#[uniffi::constructor]
	pub fn new(broadcast: Arc<MoqBroadcastProducer>) -> Result<Arc<Self>, MoqError> {
		let handle = Arc::new(Self {
			owner: Arc::downgrade(&broadcast.owner),
			key: Arc::new(()),
		});
		broadcast.with_state(|state| {
			state
				.timebases
				.insert(Arc::as_ptr(&handle.key) as usize, state.catalog.timebase());
			Ok(())
		})?;
		Ok(handle)
	}

	/// Release this timebase, as dropping the handle does but without waiting for a garbage
	/// collector. Existing imports keep their offset, a later import naming it fails with
	/// `Closed`, and closing again is a no-op.
	pub fn close(&self) {
		if let Some(owner) = self.owner.upgrade()
			&& let Some(state) = owner.state.lock().recover().open()
		{
			state.timebases.remove(&(Arc::as_ptr(&self.key) as usize));
		}
	}
}

impl MoqMediaTimebase {
	/// The timebase this handle names, which must belong to `broadcast`.
	fn timebase(
		&self,
		broadcast: &MoqBroadcastProducer,
		state: &crate::producer::BroadcastProducer,
	) -> Result<moq_mux::catalog::Timebase<Extra>, MoqError> {
		if !std::ptr::eq(self.owner.as_ptr(), &*broadcast.owner) {
			return Err(MoqError::Codec {
				reason: "timebase belongs to another broadcast".into(),
			});
		}
		let timebase = state
			.timebases
			.get(&(Arc::as_ptr(&self.key) as usize))
			.ok_or(MoqError::Closed)?;
		Ok(timebase.clone())
	}
}

impl Drop for MoqMediaTimebase {
	fn drop(&mut self) {
		self.close();
	}
}

/// A container format, its leading bytes, and an optional shared source timebase.
///
/// A container publishes and describes its own tracks, so there is no label or hint here: a
/// rendition field would have no single track to land on.
#[derive(Clone, uniffi::Record)]
pub struct MoqContainerInit {
	/// The container format.
	pub format: Arc<MoqContainerFormat>,
	/// The leading chunk of the container, decoded immediately. May be empty.
	pub data: Vec<u8>,
	/// A shared source timebase, or absent for an independent offset.
	#[uniffi(default = None)]
	pub timebase: Option<Arc<MoqMediaTimebase>>,
}

impl From<MoqVideoHint> for moq_mux::catalog::VideoHint {
	fn from(hint: MoqVideoHint) -> Self {
		let mut out = moq_mux::catalog::VideoHint::default();
		out.coded_width = hint.coded.as_ref().map(|d| d.width);
		out.coded_height = hint.coded.as_ref().map(|d| d.height);
		out.display_aspect_width = hint.display_aspect.as_ref().map(|d| d.width);
		out.display_aspect_height = hint.display_aspect.as_ref().map(|d| d.height);
		out.bitrate = hint.bitrate;
		out.framerate = hint.framerate;
		out.optimize_for_latency = hint.optimize_for_latency;
		out
	}
}

impl From<MoqAudioInit> for moq_mux::import::AudioInit {
	fn from(init: MoqAudioInit) -> Self {
		let mut out = moq_mux::import::AudioInit::new(init.format.0, init.data);
		out.label = init.label;
		out
	}
}

impl MoqVideoInit {
	/// The importer's init, at one priority below the [`lower`](Self::lower) rendition's.
	fn resolve(self) -> Result<moq_mux::import::VideoInit, MoqError> {
		let mut out = moq_mux::import::VideoInit::new(self.format.0, self.data);
		out.label = self.label;
		if let Some(hint) = self.hint {
			out.hint = hint.into();
		}
		if let Some(lower) = self.lower {
			out.priority = lower.video_priority()?.saturating_sub(1);
		}
		Ok(out)
	}
}

pub(crate) fn convert_catalog(
	mut catalog: hang::Catalog<Extra>,
	at: moq_net::Timestamp,
) -> Result<MoqCatalog, MoqError> {
	// Leave only the other standard sections for Hang's serializer. It owns both
	// the omission of empty sections and the version tags on individual entries.
	let video_section = std::mem::take(&mut catalog.video);
	let audio_section = std::mem::take(&mut catalog.audio);
	let ext = std::mem::take(&mut catalog.ext);
	let serde_json::Value::Object(standard) = serde_json::to_value(catalog)? else {
		unreachable!("a Hang catalog serializes as an object");
	};
	let standard_sections = standard
		.into_iter()
		.map(|(name, value)| (name, value.to_string()))
		.collect();

	let video = video_section
		.renditions
		.into_iter()
		.filter_map(|(name, config)| {
			Some((
				name,
				MoqVideo {
					start: config.start,
					end: config.end,
					timescale: config.timescale,
					label: config.label.clone(),
					broadcast: config.broadcast.as_ref().map(|path| path.as_str().to_string()),
					track: config.track,
					codec: config.codec.to_string(),
					description: config.description.as_ref().map(|d| d.to_vec()),
					coded: match (config.coded_width, config.coded_height) {
						(Some(w), Some(h)) => Some(MoqDimensions { width: w, height: h }),
						_ => None,
					},
					display_aspect: match (config.display_aspect_width, config.display_aspect_height) {
						(Some(w), Some(h)) => Some(MoqDimensions { width: w, height: h }),
						_ => None,
					},
					bitrate: config.bitrate,
					enabled: config.enabled,
					preference: config.preference,
					framerate: config.framerate,
					jitter: config.jitter.map(crate::ffi::duration),
					container: MoqContainer::from_catalog(&config.container)?,
				},
			))
		})
		.collect();

	let audio = audio_section
		.renditions
		.into_iter()
		.filter_map(|(name, config)| {
			Some((
				name,
				MoqAudio {
					start: config.start,
					end: config.end,
					timescale: config.timescale,
					label: config.label.clone(),
					broadcast: config.broadcast.as_ref().map(|path| path.as_str().to_string()),
					track: config.track,
					codec: config.codec.to_string(),
					description: config.description.as_ref().map(|d| d.to_vec()),
					sample_rate: config.sample_rate,
					channel_count: config.channel_count,
					bitrate: config.bitrate,
					enabled: config.enabled,
					autoselect: config.autoselect,
					preference: config.preference,
					container: MoqContainer::from_catalog(&config.container)?,
					jitter: config.jitter.map(crate::ffi::duration),
					warmup: config.warmup.map(crate::ffi::duration),
				},
			))
		})
		.collect();

	let display = video_section.display.map(|d| MoqDimensions {
		width: d.width,
		height: d.height,
	});

	let sections = ext
		.iter()
		.map(|(name, value)| (name.clone(), value.to_string()))
		.collect();

	Ok(MoqCatalog {
		video,
		audio,
		display,
		rotation: video_section.rotation,
		flip: video_section.flip,
		sections,
		standard_sections,
		timestamp: at.into(),
	})
}

#[cfg(test)]
mod test {
	use super::*;

	/// A catalog reader whose waker resumes inline and calls back into the broadcast.
	struct Reentrant {
		broadcast: Arc<MoqBroadcastProducer>,
		woken: std::sync::Mutex<Vec<bool>>,
	}

	impl std::task::Wake for Reentrant {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}

		fn wake_by_ref(self: &Arc<Self>) {
			// `try_lock`, so a regression fails the test rather than deadlocking it.
			let free = self.broadcast.owner.state.try_lock().is_ok();
			if free {
				let _ = self.broadcast.with_state(|state| Ok(state.catalog.snapshot()));
			}
			self.woken.lock().unwrap_or_else(|p| p.into_inner()).push(free);
		}
	}

	fn park_reentrant(broadcast: &Arc<MoqBroadcastProducer>) -> (Arc<Reentrant>, impl Sized) {
		use moq_mux::catalog::Stream as _;
		let wake = Arc::new(Reentrant {
			broadcast: broadcast.clone(),
			woken: Default::default(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(wake.clone()));
		let mut reader = broadcast.with_state(|state| Ok(state.catalog.consume()?)).unwrap();
		// Read past anything already published, parking on the next change.
		while reader.poll_next(&waiter).is_ready() {}
		(wake, (reader, waiter))
	}

	fn assert_woken_unlocked(wake: &Reentrant) {
		let woken = wake.woken.lock().unwrap();
		assert!(!woken.is_empty(), "the reader was never woken");
		assert!(woken.iter().all(|&free| free), "woken under the broadcast lock");
	}

	/// A catalog edit wakes its readers only after the broadcast unlocks.
	#[test]
	fn catalog_commit_wakes_readers_after_unlocking() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		let (wake, _reader) = park_reentrant(&broadcast);
		catalog.set_section("note".into(), "1".into()).unwrap();
		assert_woken_unlocked(&wake);
	}

	/// Finishing the catalog wakes its readers only after the broadcast unlocks.
	#[test]
	fn catalog_finish_wakes_readers_after_unlocking() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		catalog.set_section("note".into(), "1".into()).unwrap();
		let (wake, _reader) = park_reentrant(&broadcast);
		catalog.finish().unwrap();
		assert_woken_unlocked(&wake);
	}

	/// Each format is equal and hashes equal only to itself, and its name parses back to it, so a
	/// binding can log, compare, and key a map by format.
	#[test]
	fn formats_name_compare_and_hash_by_value() {
		use std::collections::HashSet;

		let audio = [
			MoqAudioFormat::aac,
			MoqAudioFormat::opus,
			MoqAudioFormat::flac,
			MoqAudioFormat::mp3,
		];
		let names: HashSet<_> = audio.iter().map(|format| format().name()).collect();
		assert_eq!(names.len(), audio.len());
		for format in audio {
			assert_eq!(
				format().name().parse::<moq_mux::import::AudioFormat>().unwrap(),
				format().0
			);
			assert_eq!(HashSet::from([format(), format()]).len(), 1);
		}

		let video = [
			MoqVideoFormat::avc1,
			MoqVideoFormat::h264,
			MoqVideoFormat::hvc1,
			MoqVideoFormat::h265,
			MoqVideoFormat::av01,
			MoqVideoFormat::vp8,
			MoqVideoFormat::vp9,
		];
		let names: HashSet<_> = video.iter().map(|format| format().name()).collect();
		assert_eq!(names.len(), video.len());
		for format in video {
			assert_eq!(
				format().name().parse::<moq_mux::import::VideoFormat>().unwrap(),
				format().0
			);
			assert_eq!(HashSet::from([format(), format()]).len(), 1);
		}

		let container = [
			MoqContainerFormat::fmp4,
			MoqContainerFormat::mkv,
			MoqContainerFormat::ts,
			MoqContainerFormat::flv,
		];
		let names: HashSet<_> = container.iter().map(|format| format().name()).collect();
		assert_eq!(names.len(), container.len());
		for format in container {
			assert_eq!(
				format().name().parse::<moq_mux::import::ContainerFormat>().unwrap(),
				format().0
			);
			assert_eq!(HashSet::from([format(), format()]).len(), 1);
		}
	}

	/// A container the bindings cannot name refuses a subscription as an unsupported rendition.
	#[test]
	fn unknown_container_is_unsupported() {
		for kind in [moq_mux::container::Kind::Audio, moq_mux::container::Kind::Video] {
			assert!(matches!(
				media_container(MoqContainer::Unknown, kind),
				Err(MoqError::UnsupportedConfig { .. })
			));
		}
	}

	#[test]
	fn catalog_preserves_video_preference() {
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		for preference in [i32::MIN, -1, 0, 1, i32::MAX] {
			let mut video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
			video.preference = preference;
			catalog.video.renditions.insert(preference.to_string(), video);
		}
		let converted = convert_catalog(catalog.clone(), moq_net::Timestamp::ZERO).unwrap();
		for (id, video) in &catalog.video.renditions {
			assert_eq!(converted.video[id].preference, video.preference);
		}
	}

	#[test]
	fn catalog_exposes_disabled_renditions() {
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		let active = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		catalog.video.renditions.insert("active".to_string(), active);
		let mut video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		video.enabled = false;
		catalog.video.renditions.insert("video".to_string(), video);
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.enabled = false;
		catalog.audio.renditions.insert("audio".to_string(), audio);

		let converted = convert_catalog(catalog, moq_net::Timestamp::ZERO).unwrap();
		assert!(converted.standard_sections.is_empty());
		assert!(converted.video["active"].enabled);
		assert!(!converted.video["video"].enabled);
		assert!(!converted.audio["audio"].enabled);
	}

	/// A rendition may name a sibling broadcast, and the track then lives there. Dropping the
	/// reference here loses it for every binding, which then opens the track on the wrong
	/// broadcast: `NotFound`, or a same-named local track with mismatched metadata.
	#[test]
	fn catalog_exposes_rendition_broadcast_references() {
		let mut catalog = moq_mux::catalog::hang::Catalog::default();

		let mut video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		video.broadcast = Some(moq_net::path::Relative::new("./source").unwrap());
		catalog.video.renditions.insert("video".to_string(), video);
		let local = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		catalog.video.renditions.insert("local".to_string(), local);

		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.broadcast = Some(moq_net::path::Relative::new("../elsewhere").unwrap());
		catalog.audio.renditions.insert("audio".to_string(), audio);

		let converted = convert_catalog(catalog, moq_net::Timestamp::ZERO).unwrap();
		// `path::Relative` strips redundant `.` segments on creation, so the reference crosses as
		// the normalized form the catalog itself holds. It round-trips: rebuilding a
		// `path::Relative` from it is a no-op.
		assert_eq!(converted.video["video"].broadcast.as_deref(), Some("source"));
		assert_eq!(converted.video["local"].broadcast, None);
		assert_eq!(converted.audio["audio"].broadcast.as_deref(), Some("../elsewhere"));
	}

	#[test]
	fn catalog_exposes_rendition_labels() {
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		let mut video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		video.label = Some("Main camera".to_string());
		catalog.video.renditions.insert("video".to_string(), video);

		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.label = Some("English".to_string());
		catalog.audio.renditions.insert("audio".to_string(), audio);

		let converted = convert_catalog(catalog, moq_net::Timestamp::ZERO).unwrap();
		assert_eq!(converted.video["video"].label.as_deref(), Some("Main camera"));
		assert_eq!(converted.audio["audio"].label.as_deref(), Some("English"));
	}
}

/// Where an importer publishes its single track.
#[derive(Clone, uniffi::Enum)]
pub enum MoqMediaTarget {
	/// A new track with an explicit name, or a unique name derived from its format.
	Named {
		/// The explicit track name, or absent to allocate a unique name from its format.
		name: Option<String>,
	},
	/// A requested track whose name and ownership are already fixed.
	Requested {
		/// The pending track request to accept.
		request: Arc<MoqTrackRequest>,
	},
}

impl MoqMediaTarget {
	/// Import onto the target's track: a newly reserved one, or the requested one, whose later
	/// calls then report a failed import.
	fn import<R>(
		self,
		owner: &Arc<Owner>,
		broadcast: &moq_net::broadcast::Producer,
		suffix: &str,
		import: impl FnOnce(moq_net::track::Request) -> Result<R, MoqError>,
	) -> Result<R, MoqError> {
		match self {
			Self::Named { name } => import(reserve_track(broadcast, name, suffix)?),
			Self::Requested { request } => request.answer_in(owner, import),
		}
	}
}

/// Updates a broadcast's catalog, keeping the broadcast live while held as its track producers do.
#[derive(uniffi::Object)]
pub struct MoqMediaCatalogProducer {
	owner: Arc<Owner>,
}

impl MoqMediaCatalogProducer {
	pub(crate) fn owner(&self) -> &Arc<Owner> {
		&self.owner
	}
}

#[uniffi::export]
impl MoqMediaCatalogProducer {
	/// Construct a catalog handle for this broadcast.
	#[uniffi::constructor]
	pub fn new(broadcast: Arc<MoqBroadcastProducer>) -> Result<Arc<Self>, MoqError> {
		let _guard = crate::ffi::enter();
		broadcast.with_state(|_| Ok(()))?;
		Ok(Arc::new(Self {
			owner: broadcast.owner.clone(),
		}))
	}

	/// Read the broadcast clock, fixing it for subsequent media producers.
	pub fn now(&self) -> Result<MoqTimestamp, MoqError> {
		let _guard = crate::ffi::enter();
		self.owner.with_state(|state| Ok(state.catalog.clock().now().into()))
	}

	/// Replace shared video properties, clearing fields that are absent.
	///
	/// Rotation is clockwise and normalized to the nearest quarter turn.
	pub fn set_video_properties(&self, properties: MoqVideoProperties) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut value = hang::catalog::VideoProperties::default();
		value.display = properties.display.map(|display| hang::catalog::Display {
			width: display.width,
			height: display.height,
		});
		value.rotation = properties.rotation;
		value.flip = properties.flip;

		self.owner.with_state(|state| {
			let mut catalog = state.catalog.modify(None)?;
			catalog.video.set_properties(value)?;
			catalog.commit()?;
			Ok(())
		})
	}

	/// Set an application catalog section from JSON, refusing reserved section names.
	///
	/// Accepts entries from [`MoqCatalog::sections`]. Names in [`MoqCatalog::standard_sections`]
	/// are reserved for their dedicated producers.
	///
	/// `json` is any JSON document. Errors with [`MoqError::Json`] if it doesn't parse, or with
	/// the reserved-section error if `name` is a reserved Hang or MSF root name,
	/// including retired sections.
	pub fn set_section(&self, name: String, json: String) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let value: serde_json::Value = serde_json::from_str(&json)?;
		self.owner.with_state(|state| {
			// A reserved name is refused before the edit, which would publish the catalog as it was.
			hang::catalog::Extra::default()
				.set(name.as_str(), serde_json::Value::Null)
				.map_err(moq_mux::Error::from)?;
			// An edit refused for its size is undone, so it can't hold up the renditions written after it.
			let mut set = Ok(());
			state
				.catalog
				.mutate(|catalog| set = catalog.ext.set(name, value), None)?;
			Ok(set.map_err(moq_mux::Error::from)?)
		})
	}

	/// Remove an application catalog section if present.
	pub fn remove_section(&self, name: String) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.owner.with_state(|state| {
			let mut guard = state.catalog.modify(None)?;
			guard.remove_section(&name);
			guard.commit()?;
			Ok(())
		})
	}

	/// Finish the catalog, which ends the broadcast's content.
	///
	/// Finish every track first. The broadcast stays announced and serves the tracks still in
	/// its final catalog until the broadcast closes. This handle still keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		self.owner.with_state(|state| {
			state.catalog.finish()?;
			state.ended = true;
			Ok(())
		})
	}
}

/// A whole-frame importer for one codec track.
///
/// Separate from [`ContainerProducer`] because a container publishes several tracks and takes
/// chunks rather than timestamped frames. Sharing one type meant a `write_frame` timestamp that one
/// arm silently dropped.
struct MediaProducer {
	// Boxed because the codec splitters/imports make this much larger than the container one.
	import: Box<moq_mux::import::Track>,
	/// A video track's priority, which a higher rung takes one below; `None` for audio.
	video: Option<i8>,
}

/// An importer for a container, which may publish several tracks.
struct ContainerProducer {
	import: moq_mux::import::Demuxer<Extra>,
}

/// A byte-stream importer for one codec track, where frame boundaries are inferred.
struct MediaStreamProducer {
	import: Box<moq_mux::import::TrackStream>,
	/// The video track's priority, which a higher rung takes one below.
	priority: i8,
}

/// Imports a container into a broadcast, from chunks split anywhere such as a raw byte stream.
///
/// Released before its finish, it ends each track with `Dropped` (a remote reader sees `Internal`):
/// its input stopped mid-stream, and it serves no on-demand track. Still open when its broadcast
/// closes, it is released then, and a reader still reading reads `Unroutable`.
#[derive(uniffi::Object)]
pub struct MoqMediaContainerProducer {
	driver: crate::ffi::Background,
	inner: std::sync::Mutex<Option<ContainerProducer>>,
	hold: Hold,
}

/// Imports complete encoded frames onto one track.
///
/// Released before its finish, it ends its track cleanly while nobody wants it; a reader that still
/// does reads `Dropped` (a remote reader sees `Internal`), unless this producer served a track
/// request and a request handler is live: then the broadcast's next request for the track serves
/// it, once per join so a handler failing every time cannot loop. Still open when its broadcast
/// closes, it is released then, and a reader still reading reads `Unroutable`.
#[derive(uniffi::Object)]
pub struct MoqMediaTrackProducer {
	inner: std::sync::Mutex<Option<MediaProducer>>,
	hold: Hold,
}

/// Imports a video byte stream onto one track.
///
/// Released before its finish, it ends its track cleanly while nobody wants it; a reader that still
/// does reads `Dropped` (a remote reader sees `Internal`), unless this producer served a track
/// request and a request handler is live: then the broadcast's next request for the track serves
/// it, once per join so a handler failing every time cannot loop. Still open when its broadcast
/// closes, it is released then, and a reader still reading reads `Unroutable`.
#[derive(uniffi::Object)]
pub struct MoqMediaTrackStreamProducer {
	inner: std::sync::Mutex<Option<MediaStreamProducer>>,
	hold: Hold,
}

// A media handle closed with its broadcast before its finish releases its importer, as dropping
// the handle does.
impl Child for MoqMediaContainerProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		let container = self.inner.lock().recover().take();
		drop(container);
		self.hold.release();
	}
}

impl Drop for MoqMediaContainerProducer {
	fn drop(&mut self) {
		Child::close(self);
	}
}

impl Child for MoqMediaTrackProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		let media = self.inner.lock().recover().take();
		drop(media);
		self.hold.release();
	}
}

impl Drop for MoqMediaTrackProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		drop(self.inner.get_mut().recover().take());
	}
}

impl Child for MoqMediaTrackStreamProducer {
	fn close(&self) {
		let _guard = crate::ffi::enter();
		let media = self.inner.lock().recover().take();
		drop(media);
		self.hold.release();
	}
}

impl Drop for MoqMediaTrackStreamProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		drop(self.inner.get_mut().recover().take());
	}
}

#[uniffi::export]
impl MoqMediaTrackProducer {
	/// Import complete encoded audio frames on a named or requested track.
	///
	/// [`MoqAudioInit::data`] is required: audio resolves its rendition entirely from those bytes.
	#[uniffi::constructor]
	pub fn audio(
		broadcast: &MoqBroadcastProducer,
		target: MoqMediaTarget,
		init: MoqAudioInit,
	) -> Result<Arc<MoqMediaTrackProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		broadcast.with_state(|state| {
			let init: moq_mux::import::AudioInit = init.into();
			target.import(
				&broadcast.owner,
				&state.broadcast,
				init.format.track_suffix(),
				|request| {
					let import =
						moq_mux::import::Track::audio(request, state.catalog.reserve(), init).map_err(init_failed)?;
					MoqMediaTrackProducer::from_import(import, None, &broadcast.owner)
				},
			)
		})
	}
}

#[uniffi::export]
impl MoqMediaTrackProducer {
	/// Import complete encoded video frames on a named or requested track.
	///
	/// [`MoqVideoInit::data`] may be empty for a format that resolves in band; a hint carrying the
	/// codec publishes the catalog before the first keyframe.
	#[uniffi::constructor]
	pub fn video(
		broadcast: &MoqBroadcastProducer,
		target: MoqMediaTarget,
		init: MoqVideoInit,
	) -> Result<Arc<MoqMediaTrackProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let init = init.resolve()?;
		broadcast.with_state(|state| {
			let priority = init.priority;
			target.import(
				&broadcast.owner,
				&state.broadcast,
				init.format.track_suffix(),
				|request| {
					let import =
						moq_mux::import::Track::video(request, state.catalog.reserve(), init).map_err(init_failed)?;
					MoqMediaTrackProducer::from_import(import, Some(priority), &broadcast.owner)
				},
			)
		})
	}
}

#[uniffi::export]
impl MoqMediaContainerProducer {
	/// Construct an importer from this broadcast.
	///
	/// A supplied timebase must belong to this broadcast; absence gives it an independent offset.
	#[uniffi::constructor]
	pub fn new(
		broadcast: &MoqBroadcastProducer,
		init: MoqContainerInit,
	) -> Result<Arc<MoqMediaContainerProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		// Reserved under the owner lock, so the importer is constructed after it is released. The
		// driver goes along so a driver panic reaches the importer.
		let (target, reserved, timebase, driver) = broadcast.with_state(|state| {
			let timebase = init
				.timebase
				.as_deref()
				.map(|timebase| timebase.timebase(broadcast, state))
				.transpose()?;
			Ok((
				state.broadcast.clone(),
				state.catalog.reserve(),
				timebase,
				state.driver.clone(),
			))
		})?;
		let native = moq_mux::import::ContainerInit::new(init.format.0, init.data).with_timebase(timebase);
		let import = moq_mux::import::Demuxer::new(target, reserved, &native).map_err(|err| MoqError::Codec {
			reason: format!("init failed: {err}"),
		})?;

		broadcast.owner.adopt(Arc::new(MoqMediaContainerProducer {
			driver,
			inner: std::sync::Mutex::new(Some(ContainerProducer { import })),
			hold: Hold::new(&broadcast.owner),
		}))
	}
}

#[uniffi::export]
impl MoqMediaTrackStreamProducer {
	/// Import a video byte stream, inferring frame boundaries.
	///
	/// Only the self-delimiting formats work here (`H264`, `H265`, `Av01`); the rest need length
	/// prefixes or an out-of-band config record. There is no audio counterpart for the same reason.
	#[uniffi::constructor]
	pub fn video(
		broadcast: &MoqBroadcastProducer,
		target: MoqMediaTarget,
		init: MoqVideoInit,
	) -> Result<Arc<MoqMediaTrackStreamProducer>, MoqError> {
		let _guard = crate::ffi::enter();
		let init: moq_mux::import::VideoInit<moq_mux::import::StreamFormat> =
			init.resolve()?.try_into().map_err(|err| MoqError::Codec {
				reason: format!("init failed: {err}"),
			})?;
		broadcast.with_state(|state| {
			let priority = init.priority;
			target.import(
				&broadcast.owner,
				&state.broadcast,
				init.format.track_suffix(),
				|request| {
					let import = moq_mux::import::TrackStream::video(request, state.catalog.reserve(), init)
						.map_err(init_failed)?;
					broadcast.owner.adopt(Arc::new(MoqMediaTrackStreamProducer {
						inner: std::sync::Mutex::new(Some(MediaStreamProducer {
							import: Box::new(import),
							priority,
						})),
						hold: Hold::new(&broadcast.owner),
					}))
				},
			)
		})
	}
}

impl MoqMediaTrackProducer {
	/// Wrap a single-codec importer, capturing the priority a video track was published at.
	fn from_import(
		import: moq_mux::import::Track,
		video: Option<i8>,
		owner: &Arc<Owner>,
	) -> Result<Arc<Self>, MoqError> {
		owner.adopt(Arc::new(Self {
			inner: std::sync::Mutex::new(Some(MediaProducer {
				import: Box::new(import),
				video,
			})),
			hold: Hold::new(owner),
		}))
	}
}

#[uniffi::export]
impl MoqMediaTrackProducer {
	/// A watch-only handle to whether this track has subscribers.
	///
	/// A frame that changes the decoder identity publishes under a new track name, so read this
	/// again after [`write_frame`](Self::write_frame) rather than holding the first handle.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		let guard = self.inner.lock().checked()?;
		Ok(MoqTrackDemand::new(
			guard.as_ref().ok_or(MoqError::Closed)?.import.demand(),
		))
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector. Later calls fail with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		Child::close(self);
	}

	/// Write `frame` to this track.
	///
	/// The importer derives keyframe status from the bitstream, so a [`MoqFrame`] carries only the
	/// payload and its caller-supplied timestamp, which must be scaled.
	pub fn write_frame(&self, frame: MoqFrame) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock().checked()?;
		let media = guard.as_mut().ok_or(MoqError::Closed)?;

		if frame.timestamp.scale.is_none() {
			return Err(MoqError::Invalid {
				reason: "whole media frames require a scaled timestamp".into(),
			});
		}
		let timestamp = frame.timestamp.try_into()?;
		media
			.import
			.decode(&frame.payload, Some(timestamp))
			.map_err(|err| write_failed("decode", err))?;

		Ok(())
	}

	/// Mark a timeline break without lowering the advertised jitter or delay.
	///
	/// Publishes a discontinuity marker; resumed frames must continue the broadcast media clock,
	/// and video must resume on a keyframe.
	pub fn discontinuity(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock().checked()?;
		let media = guard.as_mut().ok_or(MoqError::Closed)?;
		media.import.discontinuity()?;
		Ok(())
	}

	/// Advertise whether this video rendition is being produced, as its catalog `enabled`.
	///
	/// Disable it when its sender stops for lack of bandwidth (a
	/// [`MoqRateTarget::Disabled`](crate::bandwidth::MoqRateTarget::Disabled)) and mark a
	/// [`discontinuity`](Self::discontinuity), so viewers select a lower rendition instead of
	/// waiting for frames. Enable it again just before writing the keyframe that resumes it.
	/// The rest of the rendition, its maximum bitrate included, stays as advertised. An audio
	/// track refuses.
	pub fn set_enabled(&self, enabled: bool) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock().checked()?;
		let media = guard.as_mut().ok_or(MoqError::Closed)?;
		media.import.set_enabled(enabled).map_err(|err| MoqError::Codec {
			reason: format!("set enabled failed: {err}"),
		})?;
		Ok(())
	}

	/// Draw a group boundary here.
	///
	/// Audio closes a group (one QUIC stream) on its own once it holds about 100 ms, and video at
	/// its keyframes, so this only closes one early, such as at a segment boundary.
	///
	/// `end` is where the group's media stops, exclusive, when known. One before a frame already
	/// written, or without a scale, is `Invalid` and leaves the group open.
	#[uniffi::method(default(end = None))]
	pub fn cut(&self, end: Option<MoqTimestamp>) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock().checked()?;
		let media = guard.as_mut().ok_or(MoqError::Closed)?;
		let end = end.map(MoqTimestamp::end).transpose()?;
		media.import.cut(end).map_err(|err| write_failed("cut", err))?;
		Ok(())
	}

	/// Finish this track and finalize encoding.
	///
	/// With a known end the catalog serves the track until history eviction (max age or 64 tracks).
	/// Otherwise the broadcast keeps it until close. A failed finish drops the track unfinished.
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	///
	/// `end` is where the media stops, exclusive. Without it the end is known only from the last
	/// frame's duration, as with Opus, or a last [`cut`](Self::cut) with an end past that frame;
	/// none is guessed from a framerate. An `end` the media already reaches past, or one at the
	/// latest frame of unknown duration, fails with `Invalid`. One without a scale does too, but leaves
	/// the track open.
	#[uniffi::method(default(end = None))]
	pub fn finish(&self, end: Option<MoqTimestamp>) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let owner = self.hold.owner()?;
		let mut guard = self.inner.lock().checked()?;
		if guard.is_none() {
			return Err(MoqError::Closed);
		}
		let end = end.map(MoqTimestamp::end).transpose()?;
		let media = guard.take().ok_or(MoqError::Closed)?;
		// A failed finish already dropped the track unfinished.
		let result = media.import.finish(end).map_err(|err| write_failed("finish", err));
		let result = match result {
			Ok(Some(hold)) => {
				owner.keep(hold);
				Ok(())
			}
			Ok(None) => Ok(()),
			Err(err) => Err(err),
		};
		self.hold.release();
		result
	}
}

#[uniffi::export]
impl MoqMediaContainerProducer {
	/// Write the next container bytes. The container recovers its own framing, so a chunk may split
	/// anywhere.
	///
	/// No timestamp: a container carries its tracks' timing itself, and the importer reads it out
	/// rather than taking the caller's word for it.
	pub fn write(&self, payload: Vec<u8>) -> Result<(), MoqError> {
		self.driver.check()?;
		let result = (|| {
			let _guard = crate::ffi::enter();
			let mut guard = self.inner.lock().checked()?;
			let container = guard.as_mut().ok_or(MoqError::Closed)?;
			container.import.decode(&payload).map_err(|err| MoqError::Codec {
				reason: format!("decode failed: {err}"),
			})?;
			Ok(())
		})();
		self.driver.check()?;
		result
	}

	/// Declare that the next chunk starts a new segment, rolling a group on every track this
	/// publishes.
	///
	/// For a caller that knows its source's segmentation out of band. An fMP4 source carrying
	/// `styp` atoms declares its own, so this is only needed when it doesn't, and formats with no
	/// segment concept (MKV, TS, FLV) ignore it.
	pub fn cut(&self) -> Result<(), MoqError> {
		self.driver.check()?;
		let result = (|| {
			let _guard = crate::ffi::enter();
			let mut guard = self.inner.lock().checked()?;
			let container = guard.as_mut().ok_or(MoqError::Closed)?;
			container.import.cut().map_err(|err| MoqError::Codec {
				reason: format!("cut failed: {err}"),
			})?;
			Ok(())
		})();
		self.driver.check()?;
		result
	}

	/// Finish every track this container publishes.
	///
	/// Each track with a known end stays until catalog history eviction (max age or 64 tracks).
	/// The broadcast keeps the others until close. A failed finish drops the tracks unfinished.
	/// A text cue the input never ended fails only its own track. The error names it and the
	/// other tracks stay finished.
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let result = (|| {
			let _guard = crate::ffi::enter();
			let owner = self.hold.owner()?;
			let mut guard = self.inner.lock().checked()?;
			let container = guard.take().ok_or(MoqError::Closed)?;
			let finished = match container.import.finish() {
				Ok(finished) => finished,
				Err(err) => {
					self.hold.release();
					return Err(MoqError::Codec {
						reason: format!("finish failed: {err}"),
					});
				}
			};
			let failed = finished.failed().join(", ");
			if let Some(tracks) = finished.hold {
				owner.keep(tracks);
			}
			let result = if failed.is_empty() {
				Ok(())
			} else {
				Err(MoqError::Codec {
					reason: format!("tracks failed: {failed}"),
				})
			};
			self.hold.release();
			result
		})();
		self.driver.check()?;
		result
	}
}

#[uniffi::export]
impl MoqMediaTrackStreamProducer {
	/// A watch-only handle to whether this track has subscribers.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		let guard = self.inner.lock().checked()?;
		Ok(MoqTrackDemand::new(
			guard.as_ref().ok_or(MoqError::Closed)?.import.demand(),
		))
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector. Later calls fail with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		Child::close(self);
	}

	/// Push raw stream bytes (e.g. Annex-B H.264 from an encoder). The importer frames whole access
	/// units and keeps any partial trailing frame for the next call, so callers can write arbitrary
	/// chunks.
	pub fn write(&self, payload: Vec<u8>) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock().checked()?;
		let media = guard.as_mut().ok_or(MoqError::Closed)?;
		media.import.decode(&payload).map_err(|err| MoqError::Codec {
			reason: format!("decode failed: {err}"),
		})?;
		Ok(())
	}

	/// Stop or resume publishing this rendition, advertised as its catalog `enabled`.
	///
	/// Disable it when its sender stops for lack of bandwidth (a
	/// [`MoqRateTarget::Disabled`](crate::bandwidth::MoqRateTarget::Disabled)): this marks a
	/// discontinuity and drops every access unit written until it is enabled again, so the
	/// stream may keep flowing. Enabled again, it resumes, and advertises itself enabled, at
	/// the next keyframe in the stream.
	pub fn set_enabled(&self, enabled: bool) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let mut guard = self.inner.lock().checked()?;
		let media = guard.as_mut().ok_or(MoqError::Closed)?;
		media.import.set_enabled(enabled).map_err(|err| MoqError::Codec {
			reason: format!("set enabled failed: {err}"),
		})?;
		Ok(())
	}

	/// Finalize the track, publishing the last access unit still waiting for a following start code.
	///
	/// Raw untimed streams have no caller timestamp to establish an exclusive end, so they remain
	/// parked until the broadcast closes.
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::enter();
		let owner = self.hold.owner()?;
		let mut guard = self.inner.lock().checked()?;
		let media = guard.take().ok_or(MoqError::Closed)?;
		// A failed finish already dropped the track unfinished.
		let result = media.import.finish().map_err(|err| MoqError::Codec {
			reason: format!("finish failed: {err}"),
		});
		let result = match result {
			Ok(Some(hold)) => {
				owner.keep(hold);
				Ok(())
			}
			Ok(None) => Ok(()),
			Err(err) => Err(err),
		};
		self.hold.release();
		result
	}
}

/// Reserve the named track, or a unique one ending in the format's `suffix`. A taken name is
/// `Duplicate`.
fn reserve_track(
	broadcast: &moq_net::broadcast::Producer,
	track: Option<String>,
	suffix: &str,
) -> Result<moq_net::track::Request, MoqError> {
	let name = track.unwrap_or_else(|| broadcast.unique_name(suffix));
	broadcast.reserve_track(name).ok_or(MoqError::Duplicate)
}

/// A failed write's error, keeping a timestamp the track refuses as `Invalid`.
// scan:allow(error-branch, edge): maps errors to the bindings' errors
fn write_failed(op: &str, err: moq_mux::Error) -> MoqError {
	let reason = format!("{op} failed: {err}");
	match MoqError::writing(err) {
		invalid @ MoqError::Invalid { .. } => invalid,
		_ => MoqError::Codec { reason },
	}
}

/// A failed import's error, keeping a rendition name the catalog already holds as `Duplicate`.
// scan:allow(error-branch, edge): maps errors to the bindings' errors
fn init_failed(err: moq_mux::Error) -> MoqError {
	match err {
		moq_mux::Error::Hang(hang::Error::Duplicate(_)) => MoqError::Duplicate,
		err => MoqError::Codec {
			reason: format!("init failed: {err}"),
		},
	}
}

/// A catalog rendition: its ID (its key in the catalog) and its config.
///
/// The consumers that take one resolve the rendition's broadcast reference and track name
/// themselves, so pass the ID exactly as the catalog lists it.
#[derive(Clone, uniffi::Enum)]
pub enum MoqRendition {
	/// A video rendition.
	Video {
		/// The rendition ID in the catalog.
		id: String,
		/// The rendition configuration.
		config: MoqVideo,
	},
	/// An audio rendition.
	Audio {
		/// The rendition ID in the catalog.
		id: String,
		/// The rendition configuration.
		config: MoqAudio,
	},
}

impl MoqRendition {
	/// The decoder warmup the catalog declares for this rendition, zero when absent. Only audio
	/// declares one.
	pub(crate) fn warmup(&self) -> std::time::Duration {
		match self {
			Self::Video { .. } => None,
			Self::Audio { config, .. } => config.warmup,
		}
		.unwrap_or_default()
	}

	/// The media role its container decodes for, which tells an endpoint marker from a frame.
	fn kind(&self) -> moq_mux::container::Kind {
		match self {
			Self::Video { .. } => moq_mux::container::Kind::Video,
			Self::Audio { .. } => moq_mux::container::Kind::Audio,
		}
	}

	/// Split into the broadcast reference, the track name, and the container.
	pub(crate) fn into_parts(self) -> (Option<String>, String, MoqContainer) {
		let (id, broadcast, track, container) = match self {
			Self::Video { id, config } => (id, config.broadcast, config.track, config.container),
			Self::Audio { id, config } => (id, config.broadcast, config.track, config.container),
		};
		(broadcast, track.unwrap_or(id), container)
	}
}

/// A media rendition to subscribe to, and its live delivery options.
#[derive(Clone, uniffi::Record)]
pub struct MoqMediaTrackConfig {
	/// The catalog rendition to subscribe to.
	pub rendition: MoqRendition,
	/// Live delivery options, or defaults when absent. Without explicit ranges, a buffered
	/// media join asks for the oldest group first. Explicit ranges keep their own order.
	#[uniffi(default = None)]
	pub subscription: Option<MoqSubscription>,
}

/// A media rendition's group to fetch, and its delivery options.
#[derive(Clone, uniffi::Record)]
pub struct MoqMediaGroupConfig {
	/// The catalog rendition to fetch from.
	pub rendition: MoqRendition,
	/// The group start.
	pub start: u64,
	/// Fetch delivery options, or defaults when absent.
	#[uniffi(default = None)]
	pub options: Option<MoqFetchGroupOptions>,
}

fn media_frame(mut frame: moq_mux::container::Frame) -> MoqMediaFrame {
	let payload = frame.payload.copy_to_bytes(frame.payload.remaining()).to_vec();

	MoqMediaFrame {
		payload,
		timestamp: frame.timestamp.into(),
		keyframe: frame.keyframe,
	}
}

fn media_container(
	container: MoqContainer,
	kind: moq_mux::container::Kind,
) -> Result<moq_mux::catalog::hang::Wire, MoqError> {
	let container: hang::catalog::Container = container.try_into()?;
	moq_mux::catalog::hang::Wire::new(&container, kind).map_err(|e| MoqError::Codec {
		reason: format!("invalid container: {e}"),
	})
}

/// Reads a broadcast's catalog updates, each with the timestamp it takes effect at.
#[derive(uniffi::Object)]
pub struct MoqMediaCatalogConsumer {
	// Consume with the untyped `Extra` extension so application sections survive into
	// `MoqCatalog.sections` instead of being dropped.
	reads: Polled<hang::catalog::Consumer<Extra>>,
}

/// One encoded media read: a container-decoded frame, a gap, or an encoder end.
#[derive(uniffi::Enum)]
pub enum MoqMediaRead {
	/// An encoded frame with its container metadata.
	Frame {
		/// The encoded payload, timestamp, and keyframe flag.
		frame: MoqMediaFrame,
	},
	/// Media after what was already read was lost; what follows does not continue it.
	Gap {
		/// The furthest presentation point already read.
		timestamp: MoqTimestamp,
		/// An upper bound on how long until the next frame resumes.
		duration: std::time::Duration,
	},
	/// The publisher stopped its encoder: it paused, switched source, or finished.
	/// Frames starting before `end` are its remaining media; the first at or past it
	/// comes from a fresh encoder.
	End {
		/// Where the stopped encoder's media stops.
		end: MoqTimestamp,
	},
	/// A read kind this version of the bindings cannot name yet, carrying no media: read past it.
	Unknown,
}

impl MoqMediaRead {
	/// The binding's form of `read`.
	fn from_read(read: moq_mux::container::Read) -> Self {
		match read {
			moq_mux::container::Read::Frame { frame, .. } => Self::Frame {
				frame: media_frame(frame),
			},
			moq_mux::container::Read::Gap {
				timestamp, duration, ..
			} => Self::Gap {
				timestamp: timestamp.into(),
				duration: crate::ffi::duration(duration),
			},
			moq_mux::container::Read::End { end, .. } => Self::End { end: end.into() },
			_ => Self::Unknown,
		}
	}
}

/// Reads encoded frames and the breaks between them from a live media track.
#[derive(uniffi::Object)]
pub struct MoqMediaTrackConsumer {
	reads: Polled<moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>>,
}

#[cfg(test)]
mod read_tests {
	use super::*;
	use moq_net::frame::Frame;
	use std::time::Duration;

	/// A group created through `track`, whose first frame is `payload` at `at`, in the hang
	/// `legacy` container.
	fn legacy_group(
		track: &moq_net::track::Requests,
		at: moq_net::Timestamp,
		payload: &[u8],
	) -> moq_net::group::Producer {
		let mut encoded = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp: at,
			payload: bytes::Bytes::copy_from_slice(payload),
		}
		.encode(&mut encoded)
		.unwrap();
		track.create_group(Frame::new(at, encoded.freeze())).unwrap()
	}

	const WARMUP: Duration = Duration::from_millis(300);
	const DELAY: Duration = Duration::from_millis(200);

	/// Subscribes to an audio rendition whose catalog warmup is [`WARMUP`], at a [`DELAY`] min and
	/// max delay.
	async fn subscribe_warmup() -> (
		moq_net::broadcast::Producer,
		moq_net::track::Producer,
		Arc<MoqMediaTrackConsumer>,
	) {
		use crate::consumer::{MoqDelay, MoqSubscription, moq_subscription_defaults};

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("media", hang::container::track_info(0)).unwrap();
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.warmup = Some(WARMUP);
		catalog.audio.renditions.insert("media".into(), audio);
		let catalog = convert_catalog(catalog, moq_net::Timestamp::ZERO).unwrap();
		let rendition = MoqRendition::Audio {
			id: "media".into(),
			config: catalog.audio["media"].clone(),
		};
		let reader = MoqMediaTrackConsumer::subscribe(
			&MoqBroadcastConsumer::new(broadcast.consume()),
			MoqMediaTrackConfig {
				rendition,
				subscription: Some(MoqSubscription {
					delay: MoqDelay {
						min: Some(DELAY),
						max: Some(DELAY),
					},
					..moq_subscription_defaults()
				}),
			},
		)
		.await
		.unwrap();
		(broadcast, track, reader)
	}

	/// A catalog rendition's warmup survives conversion and widens the raw subscription past the
	/// caller's delay and the headroom to fetch it, so a live join reaches back far enough to warm
	/// the decoder.
	#[tokio::test]
	async fn raw_media_catalog_warmup_widens_the_subscription() {
		let (_broadcast, track, _reader) = subscribe_warmup().await;
		let subscription = track.subscription().unwrap();
		assert_eq!(
			subscription.ranges,
			[moq_net::track::Range::from(moq_net::track::Start::Live {
				min: None,
				max: Some(DELAY + Duration::from_millis(500) + WARMUP),
			})
			.with_order(moq_net::track::Order::Ascending)]
		);
	}

	/// The warmup starts the reader that much further back than the min delay.
	///
	/// Reads on the paused test clock, not through `next()` on the FFI runtime's host clock: a
	/// group is stale once its successor arrived a full max delay ago, so a stall between the
	/// writes and the read would rightly skip the groups this checks.
	#[tokio::test(start_paused = true)]
	async fn raw_media_catalog_warmup_reaches_the_subscription() {
		let (_broadcast, track, reader) = subscribe_warmup().await;
		let mut media = reader.reads.take(|_| Ok(())).unwrap();
		let requests = track.requests();
		let write = |micros: u64| {
			let at = moq_net::Timestamp::from_micros(micros).unwrap();
			legacy_group(&requests, at, b"media").finish().unwrap();
		};
		// Newest first, all before the first read, each group starting at its frame. The group
		// at 4.7s covers the min delay alone, so without the warmup the start would skip the one
		// at 4.4s; only the warmup's reach keeps it.
		write(5_000_000);
		write(4_700_000);
		write(4_400_000);
		// Released, so the keys between the groups are skipped rather than awaited.
		drop(requests);
		let _track = track.finish().unwrap();
		let mut micros = Vec::new();
		while let Some(read) = media.read().await.unwrap() {
			if let moq_mux::container::Read::Frame { frame, .. } = read {
				micros.push(frame.timestamp.as_micros().unwrap());
			}
		}
		assert_eq!(micros, [4_400_000, 4_700_000, 5_000_000]);
	}

	#[tokio::test(start_paused = true)]
	async fn encoded_media_preserves_breaks() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("encoded", hang::container::track_info(0))
			.unwrap();
		let reader = MoqMediaTrackConsumer::subscribe(
			&MoqBroadcastConsumer::new(broadcast.consume()),
			MoqMediaTrackConfig {
				rendition: MoqRendition::Audio {
					id: "encoded".into(),
					config: MoqAudio {
						start: None,
						end: None,
						timescale: 1000,
						label: None,
						broadcast: None,
						track: None,
						codec: "opus".into(),
						description: None,
						sample_rate: 48_000,
						channel_count: 2,
						bitrate: None,
						enabled: true,
						autoselect: true,
						preference: 0,
						container: MoqContainer::Legacy,
						jitter: None,
						warmup: None,
					},
				},
				subscription: None,
			},
		)
		.await
		.unwrap();
		let timestamp = |us| moq_net::Timestamp::from_micros(us).unwrap();
		let micros = |value| MoqTimestamp {
			value,
			scale: Some(1_000_000),
		};
		// Created, so the keys between the groups stay owed: a break, not a skip.
		let requests = track.requests();
		legacy_group(&requests, timestamp(10_000), b"encoded").finish().unwrap();
		let Some(MoqMediaRead::Frame { frame }) = reader.next().await.unwrap() else {
			panic!("expected frame")
		};
		assert_eq!(frame.payload, b"encoded");
		assert_eq!(frame.timestamp, micros(10_000));
		assert!(frame.keyframe);
		legacy_group(&requests, timestamp(20_000), b"").finish().unwrap();
		assert!(
			matches!(reader.next().await.unwrap(), Some(MoqMediaRead::Gap { timestamp, duration }) if timestamp == micros(10_000) && duration == Duration::from_millis(10))
		);
		assert!(matches!(
			reader.next().await.unwrap(),
			Some(MoqMediaRead::End { end }) if end == micros(20_000)
		));
		legacy_group(&requests, timestamp(20_001), b"resumed").finish().unwrap();
		let Some(MoqMediaRead::Frame { frame }) = reader.next().await.unwrap() else {
			panic!("end is not EOF")
		};
		assert_eq!(frame.payload, b"resumed");
		let _track = track.finish().unwrap();
		assert!(reader.next().await.unwrap().is_none());
		reader.cancel();
		assert!(matches!(reader.next().await, Err(MoqError::Cancelled)));
	}
}

/// A finite, container-decoded media group, fetched or decoded from a raw group.
#[derive(uniffi::Object)]
pub struct MoqMediaGroupConsumer {
	start: u64,
	reads: Polled<moq_mux::container::GroupConsumer<moq_mux::catalog::hang::Wire>>,
}

impl MoqMediaGroupConsumer {
	fn from_inner(
		group: moq_net::group::Consumer,
		container: moq_mux::catalog::hang::Wire,
		driver: crate::ffi::Background,
	) -> Self {
		let inner = moq_mux::container::GroupConsumer::new(group, container);
		Self {
			start: inner.start(),
			reads: Polled::new(inner).supervised(driver),
		}
	}
}

#[uniffi::export]
impl MoqMediaGroupConsumer {
	/// The start of this group, in its track's timescale, which names it within the track.
	pub fn start(&self) -> u64 {
		self.start
	}

	/// Read the next decoded media frame, or `None` when the group ends.
	pub async fn next(&self) -> Result<Option<MoqMediaFrame>, MoqError> {
		let frame = self
			.reads
			.wait(|group, waiter| Poll::Ready(Ok(ready!(group.poll_read(waiter))?)))
			.await?;
		Ok(frame.map(media_frame))
	}

	/// Cancel all current and future `next()` calls.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- Catalog Consumer ----

#[uniffi::export]
impl MoqMediaCatalogConsumer {
	/// Get the next catalog update. Returns `None` when the track ends or is closed.
	///
	/// The update takes effect at its [`timestamp`](MoqCatalog::timestamp), so a reader holds one
	/// it reads before its media reaches that time, and applies one read late, or the first it
	/// reads, at once.
	pub async fn next(&self) -> Result<Option<MoqCatalog>, MoqError> {
		let catalog = self
			.reads
			.wait(|catalog, waiter| Poll::Ready(Ok(ready!(catalog.poll_next(waiter))?)))
			.await?;
		catalog.map(|timed| convert_catalog(timed.value, timed.at)).transpose()
	}

	/// Cancel all current and future `next()` calls.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

// ---- Media Consumer ----

#[uniffi::export]
impl MoqMediaTrackConsumer {
	/// Get the next encoded frame, gap, or end; `None` once the track ends or is closed.
	pub async fn next(&self) -> Result<Option<MoqMediaRead>, MoqError> {
		self.reads
			.wait(|media, waiter| {
				let read = ready!(media.poll_read(waiter))?;
				Poll::Ready(Ok(read.map(MoqMediaRead::from_read)))
			})
			.await
	}

	/// Cancel all current and future `next()` calls.
	///
	/// Terminal: the subscription is released here, not when the handle is.
	pub fn cancel(&self) {
		self.reads.cancel();
	}
}

#[uniffi::export]
impl MoqMediaCatalogConsumer {
	/// Subscribe to this broadcast's catalog updates, for a reader playing `delay` behind the
	/// live edge.
	///
	/// A zero `delay` reads only the newest catalog, for a reader that applies each on arrival. A
	/// reader that holds each update until its media reaches the update's timestamp passes its
	/// playout delay instead, and reads in order every update it may still need: it starts at the
	/// updates within `delay` of the live edge, and reads every one that lands from then on.
	/// A scale-less catalog track (`Info::timescale == None`) carries no media timeline, so it always
	/// applies on arrival and reads only the newest snapshot.
	///
	/// Resolves once the publisher confirms the catalog track, so a refused or missing catalog
	/// fails here rather than on the first `next()`.
	#[uniffi::constructor]
	pub async fn subscribe(
		broadcast: &MoqBroadcastConsumer,
		delay: std::time::Duration,
	) -> Result<Arc<MoqMediaCatalogConsumer>, MoqError> {
		broadcast
			.driver
			.watch(async {
				// Through the broadcast's source, which follows a cold claim onto its job and settles
				// the identity its renditions then read. Resolved on the consumer's own subscription,
				// so a refusal of it fails here.
				let (_, consumer) = broadcast
					.binding(None)?
					.open(move |broadcast| {
						let track = broadcast.track(hang::catalog::Catalog::DEFAULT_NAME)?;
						let mut consumer = Some(hang::catalog::Consumer::<hang::catalog::Extra>::new(track, delay));
						Ok(move |waiter: &kio::Waiter| {
							ready!(consumer.as_mut().expect("answers once").poll_info(waiter))?;
							Poll::Ready(moq_mux::Result::Ok(consumer.take().expect("answers once")))
						})
					})
					.await?;
				Ok(Arc::new(MoqMediaCatalogConsumer {
					reads: Polled::new(consumer).supervised(broadcast.driver.clone()),
				}))
			})
			.await
	}
}

#[uniffi::export]
impl MoqMediaTrackConsumer {
	/// Subscribe to a catalog rendition and decode its container.
	///
	/// Follows the rendition's broadcast reference and track name, so a rendition served by a
	/// sibling broadcast or under another track name subscribes to the right track.
	///
	/// An audio rendition's [`warmup`](MoqAudio::warmup) starts the read that much further back, and
	/// widens the max delay the publisher serves by as much, while the reader still skips at the max
	/// delay alone.
	#[uniffi::constructor]
	pub async fn subscribe(
		broadcast: &MoqBroadcastConsumer,
		config: MoqMediaTrackConfig,
	) -> Result<Arc<MoqMediaTrackConsumer>, MoqError> {
		let MoqMediaTrackConfig {
			rendition,
			subscription,
		} = config;
		let kind = rendition.kind();
		let warmup = rendition.warmup();
		let (reference, name, container) = rendition.into_parts();
		// Parse the container before resolving or subscribing so we don't leave a dangling
		// subscription if init parsing fails.
		let media = media_container(container, kind)?;
		let binding = broadcast.binding(reference.as_deref())?;
		let options = subscription.unwrap_or_else(crate::consumer::moq_subscription_defaults);
		// Oldest first to fill the buffer a stated min plays from, or to drain a history.
		let ascending = match options.delay.min {
			Some(min) => !min.is_zero(),
			None => options.delay.max.is_none(),
		};
		let (subscription, delay) = if options.ranges.is_none() && ascending {
			let range = moq_net::track::Range::ALL.with_order(moq_net::track::Order::Ascending);
			(range.into(), options.delay.into())
		} else {
			options.resolve()?
		};
		let playout = moq_mux::container::Playout::new(delay, warmup);
		let subscription = playout.subscription(subscription);
		// Through the binding, which follows a cold claim onto its job.
		let track = broadcast
			.driver
			.watch(async { Ok(binding.subscribe(&name, subscription).await?.1) })
			.await?;
		let consumer = playout.consumer(track, media);
		Ok(Arc::new(MoqMediaTrackConsumer {
			reads: Polled::new(consumer).supervised(broadcast.driver.clone()),
		}))
	}
}

#[uniffi::export]
impl MoqMediaGroupConsumer {
	/// Decode `group` with the catalog rendition's container and media role, as each frame lands.
	///
	/// Only the rendition's role and container are used, since `group` is already the track's; the
	/// role tells a video or audio endpoint marker from a frame. Pair it with
	/// [`MoqTrackConsumer::recv_group`](crate::consumer::MoqTrackConsumer::recv_group) to read media
	/// in arrival order: frame timestamps are container media time, not the transport's. Which groups arrive, and how long a stalled one stays readable, is the
	/// subscription's `delay.max`. Takes over `group`, whose handle is closed afterward; errors
	/// if it has already read a frame.
	#[uniffi::constructor]
	pub fn new(group: &MoqGroupConsumer, rendition: MoqRendition) -> Result<Arc<Self>, MoqError> {
		let kind = rendition.kind();
		let (_, _, container) = rendition.into_parts();
		// Parse the container first, so a bad init leaves the raw group readable.
		let media = media_container(container, kind)?;
		let (group, driver) = group.take()?;
		Ok(Arc::new(Self::from_inner(group, media, driver)))
	}

	/// Fetch and decode exactly one group of a catalog rendition.
	///
	/// Follows the rendition's broadcast reference and track name, like
	/// [`MoqMediaTrackConsumer::subscribe`].
	#[uniffi::constructor]
	pub async fn fetch(
		broadcast: &MoqBroadcastConsumer,
		config: MoqMediaGroupConfig,
	) -> Result<Arc<MoqMediaGroupConsumer>, MoqError> {
		let MoqMediaGroupConfig {
			rendition,
			start,
			options,
		} = config;
		let kind = rendition.kind();
		let (reference, name, container) = rendition.into_parts();
		// Parse the container before fetching so invalid CMAF init data does not leave a
		// dynamic group request waiting for a consumer that can never read it.
		let media = media_container(container, kind)?;
		let options = options.map(moq_net::group::Fetch::from);
		let group = broadcast
			.fetch(broadcast.binding(reference.as_deref())?, &name, start, options)
			.await?;
		Ok(Arc::new(MoqMediaGroupConsumer::from_inner(
			group,
			media,
			broadcast.driver.clone(),
		)))
	}
}

#[cfg(test)]
mod catalog_tests {
	use super::*;
	use moq_net::frame::Frame;

	#[test]
	fn catalog_handle_keeps_its_broadcast_open() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let consumer = broadcast.consume_inner().unwrap();
		let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		drop(broadcast);
		catalog.set_section("app".into(), "{}".into()).unwrap();
		catalog.remove_section("app".into()).unwrap();
		catalog.now().unwrap();
		assert!(!consumer.is_closed());
		drop(catalog);
		assert!(consumer.is_closed());
	}

	#[test]
	fn catalog_refuses_writes_after_broadcast_close() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		broadcast.close().unwrap();
		assert!(matches!(catalog.now(), Err(MoqError::Closed)));
		assert!(matches!(
			catalog.set_video_properties(MoqVideoProperties::default()),
			Err(MoqError::Closed)
		));
		assert!(matches!(MoqMediaCatalogProducer::new(broadcast), Err(MoqError::Closed)));
	}

	#[tokio::test]
	async fn catalog_handle_updates_sections() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		let consumer = MoqMediaCatalogConsumer::subscribe(&broadcast.consume().unwrap(), std::time::Duration::ZERO)
			.await
			.unwrap();
		catalog.set_section("app".into(), "{\"value\":42}".into()).unwrap();
		let snapshot = consumer.next().await.unwrap().unwrap();
		assert_eq!(snapshot.sections["app"], "{\"value\":42}");
		catalog.remove_section("app".into()).unwrap();
		assert!(!consumer.next().await.unwrap().unwrap().sections.contains_key("app"));
		assert!(catalog.set_section("video".into(), "{}".into()).is_err());
		let big = format!("\"{}\"", "x".repeat(1024 * 1024));
		assert!(catalog.set_section("app".into(), big).is_err());
		// Undone, so the next edit isn't refused for it.
		catalog.set_section("next".into(), "1".into()).unwrap();
		assert!(!consumer.next().await.unwrap().unwrap().sections.contains_key("app"));
		assert!(catalog.set_section("app".into(), "{".into()).is_err());
		consumer.cancel();
	}

	/// A reserved name is refused without publishing a catalog that names nothing.
	#[tokio::test]
	async fn a_reserved_section_publishes_nothing() {
		use moq_mux::catalog::Stream as _;

		let broadcast = MoqBroadcastProducer::new().unwrap();
		let catalog = MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		let mut reader = moq_mux::catalog::Consumer::<Extra>::new(
			&broadcast.consume_inner().unwrap(),
			moq_mux::catalog::CatalogFormat::Hang,
		)
		.await
		.unwrap();
		assert!(catalog.set_section("video".into(), "{}".into()).is_err());
		assert!(reader.poll_next(&kio::Waiter::noop()).is_pending());
	}

	/// A broadcast without a catalog fails the subscribe itself, not its first read.
	#[tokio::test]
	async fn subscribe_fails_on_a_missing_catalog() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = MoqBroadcastConsumer::new(broadcast.consume());
		let subscribe = MoqMediaCatalogConsumer::subscribe(&consumer, std::time::Duration::ZERO);
		let result = kio::clock::timeout(std::time::Duration::from_secs(5), subscribe)
			.await
			.expect("subscribe hung");
		assert!(matches!(result, Err(MoqError::NotFound)), "{:?}", result.err());
	}

	/// Updates that arrive together all reach a holding reader in order, each with its timestamp,
	/// however short its delay, since reading what is here waits on nothing; an arrival reader takes
	/// only the newest.
	#[tokio::test]
	async fn a_holding_reader_reads_every_update_that_landed_since_it_joined() {
		use std::time::Duration;

		// A reader `delay` behind the live edge (3s) plays from `3000 - delay`, so it needs the update
		// in effect there and every later one.
		for (delay, expected) in [
			(0, vec![3_000]),
			(999, vec![1_000, 2_000, 3_000]),
			(1_001, vec![1_000, 2_000, 3_000]),
		] {
			// A raw broadcast, since an FFI one stamps its own catalog from its clock.
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast
				.create_track(
					hang::catalog::Catalog::DEFAULT_NAME,
					hang::catalog::Catalog::default_track_info(),
				)
				.unwrap();
			let consumer = MoqMediaCatalogConsumer::subscribe(
				&MoqBroadcastConsumer::new(broadcast.consume()),
				Duration::from_millis(delay),
			)
			.await
			.unwrap();
			for ms in [1_000, 2_000, 3_000] {
				let at = moq_net::Timestamp::from_millis(ms).unwrap();
				let group = track
					.append_group(Frame::new(at, format!(r#"{{"app":{ms}}}"#)))
					.unwrap();
				group.finish().unwrap();
			}
			drop(track.finish().unwrap());

			let mut read = Vec::new();
			while let Some(catalog) = consumer.next().await.unwrap() {
				assert_eq!(catalog.sections["app"], catalog.timestamp.value.to_string());
				read.push(catalog.timestamp.value);
			}
			assert_eq!(read, expected, "a {delay}ms delay");
		}
	}
}

#[cfg(test)]
mod timebase_tests {
	use super::*;
	use moq_mux::catalog::Stream as _;
	use std::time::Duration;

	fn source() -> moq_mux::container::fmp4::Muxer {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.coded_width = Some(16);
		config.coded_height = Some(16);
		moq_mux::container::fmp4::Muxer::video(&config).unwrap()
	}

	fn fragment(source: &moq_mux::container::fmp4::Muxer, seconds: u64, tag: u8) -> bytes::Bytes {
		source
			.fragment(
				0,
				&[moq_mux::container::Frame::new(
					moq_net::Timestamp::from_scale(seconds, 1).unwrap(),
					bytes::Bytes::from(vec![tag]),
				)
				.with_keyframe(true)
				.with_duration(Some(moq_net::Timestamp::from_millis(20).unwrap()))],
				None,
			)
			.unwrap()
	}

	#[tokio::test(start_paused = true)]
	async fn containers_of_one_source_keep_their_relative_media_time() {
		for shared in [false, true] {
			// Construct under the paused runtime, before exported entry points enter their worker.
			let broadcast = Arc::new(
				MoqBroadcastProducer::from_inner(
					moq_net::broadcast::Info::new().produce(),
					crate::ffi::Background::default(),
				)
				.unwrap(),
			);
			let catalog = broadcast.with_state(|state| Ok(state.catalog.clone())).unwrap();
			let clock = catalog.clock();
			let consumer = broadcast.consume_inner().unwrap();
			let source = source();
			let init = source.init().unwrap().unwrap();
			let audio = moq_mux::container::fmp4::Muxer::audio(&hang::catalog::AudioConfig::new(
				hang::catalog::AudioCodec::Opus,
				48_000,
				2,
			))
			.unwrap();
			let audio_init = audio.init().unwrap().unwrap();
			let timebase = shared.then(|| MoqMediaTimebase::new(broadcast.clone()).unwrap());
			let chunks = MoqMediaContainerProducer::new(
				&broadcast,
				MoqContainerInit {
					format: MoqContainerFormat::fmp4(),
					data: init.to_vec(),
					timebase: timebase.clone(),
				},
			)
			.unwrap();
			let audio_chunks = MoqMediaContainerProducer::new(
				&broadcast,
				MoqContainerInit {
					format: MoqContainerFormat::fmp4(),
					data: audio_init.to_vec(),
					timebase,
				},
			)
			.unwrap();
			tokio::time::advance(Duration::from_secs(1)).await;
			let first = clock.now().as_micros().unwrap();
			// Each write enters the unpaused FFI worker, whose ambient clock is the host's. The
			// broadcast still stamps on the paused clock it was built under.
			chunks.write(fragment(&source, 3600, 1).to_vec()).unwrap();
			tokio::time::advance(Duration::from_secs(5)).await;
			audio_chunks.write(fragment(&audio, 3602, 2).to_vec()).unwrap();
			let mut readers = Vec::new();
			let snapshot = catalog.snapshot();
			let containers = snapshot
				.video
				.renditions
				.into_iter()
				.map(|(name, config)| (name, moq_mux::catalog::hang::Wire::try_from(&config).unwrap()))
				.chain(
					snapshot
						.audio
						.renditions
						.into_iter()
						.map(|(name, config)| (name, moq_mux::catalog::hang::Wire::try_from(&config).unwrap())),
				);
			for (name, container) in containers {
				let track = consumer
					.track(&name)
					.unwrap()
					.subscribe(
						moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
							moq_net::track::Start::Live {
								min: None,
								max: Some(Duration::from_secs(30)),
							},
						)]),
					)
					.await
					.unwrap();
				readers.push(moq_mux::container::Consumer::new(track, container));
			}
			// The catalog the second write published is on the same timeline as the media.
			let mut catalogs = consumer
				.track(hang::catalog::Catalog::DEFAULT_NAME)
				.unwrap()
				.subscribe(moq_net::track::Subscription::default())
				.await
				.unwrap()
				.ordered();
			let mut group = catalogs.next_group().await.unwrap().unwrap();
			let stamp = group.read_frame().await.unwrap().unwrap().timestamp;
			// Catalogs published in the same millisecond, such as a rendition and its first estimate,
			// start a unit apart, since each starts its own group.
			let second = first + 5_000_000;
			assert!(
				(second..=second + 1_000).contains(&stamp.as_micros().unwrap()),
				"shared={shared}"
			);

			chunks.finish().unwrap();
			audio_chunks.finish().unwrap();
			let mut times = HashMap::new();
			for mut media in readers {
				while let Some(read) = media.read().await.unwrap() {
					if let moq_mux::container::Read::Frame { frame, .. } = read {
						times.insert(frame.payload[0], frame.timestamp.as_micros().unwrap());
					}
				}
			}
			assert_eq!(times[&1], first);
			assert_eq!(
				times[&2],
				first + if shared { 2_000_000 } else { 5_000_000 },
				"shared={shared}"
			);
		}
	}

	#[test]
	fn a_closed_timebase_is_refused() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let timebase = MoqMediaTimebase::new(broadcast.clone()).unwrap();
		timebase.close();
		timebase.close();
		let init = MoqContainerInit {
			format: MoqContainerFormat::fmp4(),
			data: Vec::new(),
			timebase: Some(timebase),
		};
		assert!(matches!(
			MoqMediaContainerProducer::new(&broadcast, init),
			Err(MoqError::Closed)
		));
		assert!(broadcast.with_state(|state| Ok(state.timebases.is_empty())).unwrap());
	}

	#[test]
	fn a_timebase_refuses_foreign_or_closed_broadcasts() {
		let owner = MoqBroadcastProducer::new().unwrap();
		let other = MoqBroadcastProducer::new().unwrap();
		let timebase = MoqMediaTimebase::new(owner.clone()).unwrap();
		assert!(matches!(MoqMediaContainerProducer::new(&other, MoqContainerInit {
			format: MoqContainerFormat::fmp4(), data: Vec::new(), timebase: Some(timebase.clone()),
		}), Err(MoqError::Codec { reason }) if reason.contains("another broadcast")));
		owner.close().unwrap();
		assert!(matches!(MoqMediaTimebase::new(owner.clone()), Err(MoqError::Closed)));
		assert!(matches!(
			MoqMediaContainerProducer::new(
				&owner,
				MoqContainerInit {
					format: MoqContainerFormat::fmp4(),
					data: Vec::new(),
					timebase: Some(timebase),
				}
			),
			Err(MoqError::Closed)
		));
	}

	#[test]
	fn moving_a_rust_handle_still_releases_its_owner_entry() {
		let owner = MoqBroadcastProducer::new().unwrap();
		let handle = MoqMediaTimebase::new(owner.clone()).unwrap();
		let Ok(handle) = Arc::try_unwrap(handle) else {
			panic!("timebase acquired a strong owner")
		};
		drop(handle);
		assert!(owner.with_state(|state| Ok(state.timebases.is_empty())).unwrap());
	}

	#[test]
	fn temporary_timebases_leave_only_the_importers_reservation() {
		let broadcast = MoqBroadcastProducer::new().unwrap();
		let chunks = MoqMediaContainerProducer::new(
			&broadcast,
			MoqContainerInit {
				format: MoqContainerFormat::fmp4(),
				data: Vec::new(),
				timebase: Some(MoqMediaTimebase::new(broadcast.clone()).unwrap()),
			},
		)
		.unwrap();
		assert!(broadcast.with_state(|state| Ok(state.timebases.is_empty())).unwrap());
		chunks.finish().unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn a_timebase_never_holds_the_publication_open() {
		for close in [false, true] {
			let broadcast = MoqBroadcastProducer::new().unwrap();
			let timebase = MoqMediaTimebase::new(broadcast.clone()).unwrap();
			let mut catalog = moq_mux::catalog::Consumer::<Extra>::new(
				&broadcast.consume_inner().unwrap(),
				moq_mux::catalog::CatalogFormat::Hang,
			)
			.await
			.unwrap();
			assert!(catalog.poll_next(&kio::Waiter::noop()).is_pending());
			let weak = Arc::downgrade(&broadcast.owner);
			if close {
				broadcast.close().unwrap();
			}
			drop(broadcast);
			assert!(weak.upgrade().is_none(), "timebase retained its broadcast");
			assert!(
				catalog.poll_next(&kio::Waiter::noop()).is_ready(),
				"timebase retained catalog outputs"
			);
			drop(timebase);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn an_unused_timebase_does_not_withhold_the_catalog() {
		let owner = MoqBroadcastProducer::new().unwrap();
		let _timebase = MoqMediaTimebase::new(owner.clone()).unwrap();
		let mut reader = moq_mux::catalog::Consumer::<Extra>::new(
			&owner.consume_inner().unwrap(),
			moq_mux::catalog::CatalogFormat::Hang,
		)
		.await
		.unwrap();
		let catalog = MoqMediaCatalogProducer::new(owner.clone()).unwrap();
		catalog.set_section("app".into(), "{}".into()).unwrap();
		assert!(matches!(
			reader.poll_next(&kio::Waiter::noop()),
			std::task::Poll::Ready(Ok(Some(_)))
		));
	}

	/// Sweep the owner table and the touched importer count independently.
	#[test]
	#[ignore = "benchmark, runs in Nightly"]
	fn benchmark_timebase_reservation_fanout() {
		println!("timebases,containers,ns_per_container");
		for entries in [1, 32, 1024] {
			let owner = MoqBroadcastProducer::new().unwrap();
			let timebases: Vec<_> = (0..entries)
				.map(|_| MoqMediaTimebase::new(owner.clone()).unwrap())
				.collect();
			let reserve = || {
				let importer = MoqMediaContainerProducer::new(
					&owner,
					MoqContainerInit {
						format: MoqContainerFormat::fmp4(),
						data: Vec::new(),
						timebase: Some(std::hint::black_box(timebases.last().unwrap()).clone()),
					},
				)
				.unwrap();
				importer.finish().unwrap();
			};
			for _ in 0..100 {
				reserve();
			}
			for touched in [1, 16, 256] {
				let start = kio::clock::Instant::now();
				for _ in 0..1000 {
					for _ in 0..touched {
						reserve();
					}
				}
				let nanos = start.elapsed().as_nanos() as f64 / (1000 * touched) as f64;
				println!("{entries},{touched},{nanos:.1}");
			}
			owner.close().unwrap();
		}
	}
}
