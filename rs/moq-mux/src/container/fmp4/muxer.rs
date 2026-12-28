//! One-shot CMAF muxing for individually fetched groups.

use std::task::{Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioConfig, Container as CatalogContainer, VideoCodec, VideoConfig};
use moq_net::Timestamp;

use crate::catalog::hang::Wire as HangWire;
use crate::codec::av1;
use crate::container::Frame;
use crate::container::source::{
	VideoTransform, build_video_transform, catalog_dimensions, check_record, frame_dimensions, in_band_dimensions,
	record_dimensions,
};

use super::export::{
	Run, apply_codec_durations, catalog_timescale_audio, catalog_timescale_video, extract_init,
	infer_missing_durations, timestamp_gap,
};
use super::{Error, Parts, synthesize_audio_trak, synthesize_video_trak};

/// The single track id used by a muxer's init segment and fragments.
///
/// A muxer serves one rendition standalone, so the id carries no information; a fixed value
/// keeps a synthesized init and its fragments trivially consistent.
const TRACK_ID: u32 = 1;

/// Whether the muxer serves a video or an audio rendition, with its catalog config.
enum Kind {
	Video(VideoConfig),
	Audio(AudioConfig),
}

/// Muxes one rendition's fetched groups into standalone CMAF, without a live subscription.
///
/// The pull-based [`Export`](super::Export) subscribes to a whole broadcast and interleaves
/// its tracks; `Muxer` is the building block for a fetch-on-demand consumer (an HLS/DASH
/// origin) that retrieves one group at a time via
/// [`track::Consumer::fetch_group`](moq_net::track::Consumer::fetch_group):
///
/// 1. [`read`](Self::read) decodes a fetched group into media [`Frame`]s, normalizing the
///    codec shape (Annex-B H.264/H.265 becomes length-prefixed, with the config record
///    synthesized from the in-band parameter sets).
/// 2. [`init`](Self::init) builds the rendition's init segment (ftyp+moov).
/// 3. [`fragment`](Self::fragment) encodes frames as one moof+mdat whose `tfdt` carries their
///    decode time, so a fragment built from a mid-stream group stands alone.
///
/// For video missing codec configuration or geometry, [`init`](Self::init) returns `None` until a
/// group has been [`read`](Self::read) to resolve the missing fields from a keyframe.
pub struct Muxer {
	kind: Kind,
	/// Highest PTS emitted into the current fetched group, across polls.
	latest: Option<Timestamp>,
	container: HangWire,
	transform: Option<VideoTransform>,
	/// Resolved codec config record: the catalog `description`, or synthesized by the
	/// transform from in-band parameter sets.
	description: Option<Bytes>,
	timescale: moq_net::Timescale,
	/// Fallback duration for frames that carry none (Legacy / LOC sources), derived from the
	/// catalog framerate / sample rate.
	default_frame: Duration,
	/// True for Opus audio, whose packets state their own duration in the TOC byte.
	opus: bool,
}

impl Muxer {
	/// A muxer for a video rendition described by `config`.
	pub fn video(config: &VideoConfig) -> crate::Result<Self> {
		check_record(config)?;
		let container = config.try_into()?;
		let framerate = super::usable_video_framerate(config).unwrap_or(30.0);
		let description = config.description.as_ref().filter(|b| !b.is_empty()).cloned();
		let mut config = config.clone();
		if catalog_dimensions(&config).is_none()
			&& let Some(record) = description.as_deref()
			&& let Some((width, height)) = record_dimensions(&config.codec, record)?
		{
			config.coded_width = Some(width);
			config.coded_height = Some(height);
		}
		Ok(Self {
			latest: None,
			container,
			transform: build_video_transform(&config),
			description,
			timescale: moq_net::Timescale::new(catalog_timescale_video(&config)?).map_err(Error::from)?,
			default_frame: Duration::from_secs_f64(1.0 / framerate),
			opus: false,
			kind: Kind::Video(config),
		})
	}

	/// A muxer for an audio rendition described by `config`.
	pub fn audio(config: &AudioConfig) -> crate::Result<Self> {
		let container = config.try_into()?;
		Ok(Self {
			latest: None,
			container,
			transform: None,
			description: config.description.as_ref().filter(|b| !b.is_empty()).cloned(),
			timescale: moq_net::Timescale::new(catalog_timescale_audio(config)?).map_err(Error::from)?,
			default_frame: super::audio_default_frame(config),
			opus: matches!(config.codec, hang::catalog::AudioCodec::Opus),
			kind: Kind::Audio(config.clone()),
		})
	}

	/// The media timescale this muxer's init segment and fragments are expressed in.
	///
	/// Derived from the catalog: a `Cmaf` rendition's own init scale, a cadence-compatible scale
	/// for video (falling back to 90 kHz) and the sample rate for audio, unless
	/// [`with_timescale`](Self::with_timescale) overrode it.
	pub fn timescale(&self) -> moq_net::Timescale {
		self.timescale
	}

	/// Emit at an explicit timescale instead of the one derived from the catalog.
	///
	/// For a consumer whose downstream timeline is fixed, for example an HLS or DASH origin
	/// working in 90 kHz ticks.
	///
	/// Errors for a `Cmaf` rendition, whose init segment passes through from the catalog at its
	/// own scale: overriding would leave the init and the fragments on different timelines. Also
	/// errors above `u32::MAX`, which the init segment's `mdhd.timescale` field cannot hold.
	pub fn with_timescale(mut self, timescale: moq_net::Timescale) -> crate::Result<Self> {
		if matches!(self.catalog_container(), CatalogContainer::Cmaf { .. }) {
			return Err(Error::TimescaleOverride.into());
		}
		// Reject here rather than at init(), so the failure lands on the call that is wrong.
		super::mdhd_timescale(timescale.as_u64())?;
		self.timescale = timescale;
		Ok(self)
	}

	/// The rendition's catalog container, whichever kind of track this is.
	fn catalog_container(&self) -> &CatalogContainer {
		match &self.kind {
			Kind::Video(config) => &config.container,
			Kind::Audio(config) => &config.container,
		}
	}

	/// Decode one fetched group into media frames, in decode order.
	///
	/// Reads the group to its end, so call it only on a finished group (a live group would
	/// block until the publisher closes it). Parameter-set frames are absorbed into the codec
	/// config record; the group's first emitted frame is marked a keyframe (a group opens on
	/// one by convention).
	pub async fn read(&mut self, group: &mut moq_net::group::Consumer) -> crate::Result<Vec<Frame>> {
		let mut out = Vec::new();
		kio::wait(|waiter| self.poll_read(waiter, group, &mut out)).await
	}

	/// [`read`](Self::read), polled: ready with the group's frames once it ends. Pass the same
	/// empty `out` to every poll of one group, which holds the frames decoded so far.
	pub fn poll_read(
		&mut self,
		waiter: &kio::Waiter,
		group: &mut moq_net::group::Consumer,
		out: &mut Vec<Frame>,
	) -> Poll<crate::Result<Vec<Frame>>> {
		if out.is_empty() {
			self.latest = None;
		}
		while let Some(wire) = ready!(group.poll_read_frame(waiter))? {
			for decoded in self.decode(wire)? {
				match decoded {
					Decoded::Frame(frame) => out.push(frame),
					Decoded::Marker { latest, bound } => {
						if matches!(self.kind, Kind::Video(_))
							&& let Some(last) = out.last_mut()
							&& last.duration.is_none()
							&& let Some(latest) = latest
						{
							last.duration = timestamp_gap(latest, bound, self.timescale)?;
						}
					}
				}
			}
		}
		// A skipped prefix can hold the last picture in presentation order. Only infer
		// a duration when every wire frame is accounted for by a decoded picture.
		if group.index() == out.len() as u64
			&& matches!(self.kind, Kind::Video(_))
			&& !matches!(self.catalog_container(), CatalogContainer::Cts)
			&& let Some(end) = crate::container::group_end(group)
			&& let Some(last) = out.iter_mut().reduce(|a, b| {
				if crate::container::timestamp_before(b.timestamp, a.timestamp) {
					a
				} else {
					b
				}
			}) && last.duration.is_none()
		{
			last.duration = timestamp_gap(last.timestamp, end, self.timescale)?;
		}
		let mut out = std::mem::take(out);
		if let Some(first) = out.first_mut() {
			first.keyframe = true;
		}
		Poll::Ready(Ok(out))
	}

	/// Read `group`'s frames into `parts` as each decodes, ready with the parts they complete, then
	/// with `None` once the group ended. Read each of a segment's groups in turn into one
	/// [`Parts`], then [`finish`](Parts::finish) it.
	///
	/// A frame goes into `parts` as soon as it decodes, and each part goes out once its window
	/// is closed and its samples are timed. A duration marker times the frame decoded before it, and the
	/// group's GROUP_END its last frame when that presents last, as [`read`](Self::read) times
	/// them, while no later frame has timed it. A GROUP_END never times a reordered picture
	/// decoded before the group's last frame, so timing never depends on when a group is read.
	///
	/// To resume a group after a copy of it failed, pass another copy
	/// [skipped](moq_net::group::Consumer::skip_to) to the failed copy's
	/// [`index`](moq_net::group::Consumer::index): `parts` keeps what it read.
	#[kio::wrapper]
	pub fn poll_read_parts(
		&mut self,
		waiter: &kio::Waiter,
		group: &mut moq_net::group::Consumer,
		parts: &mut Parts,
	) -> Poll<crate::Result<Option<Vec<super::Part>>>> {
		if parts.reading.is_none() {
			parts.reading = Some(Default::default());
			self.latest = None;
		}
		let mut cut = Vec::new();
		loop {
			if !cut.is_empty() {
				return Poll::Ready(Ok(Some(cut)));
			}
			let Some(wire) = ready!(group.poll_read_frame(waiter))? else {
				let reading = parts.reading.take().expect("read above");
				if group.index() == reading.decoded
					&& reading.newest_last
					&& matches!(self.kind, Kind::Video(_))
					&& !matches!(self.catalog_container(), CatalogContainer::Cts)
					&& let Some(end) = crate::container::group_end(group)
					&& let Some(last) = parts.newest()
					&& last.duration.is_none()
				{
					last.duration = timestamp_gap(last.timestamp, end, self.timescale)?;
				}
				return Poll::Ready(Ok(None));
			};
			let stamp = (wire.timestamp.scale().is_some()
				&& !matches!(self.catalog_container(), CatalogContainer::Cmaf { .. }))
			.then_some(wire.timestamp);
			for decoded in self.decode(wire)? {
				match decoded {
					Decoded::Frame(mut frame) => {
						let reading = parts.reading.as_mut().expect("read above");
						// Ties go to the frame decoded later, as `poll_read` picks the last picture.
						reading.newest_last = reading
							.presented
							.is_none_or(|presented| !crate::container::timestamp_before(frame.timestamp, presented));
						if reading.newest_last {
							reading.presented = Some(frame.timestamp);
						}
						// A group opens on a keyframe by convention; on audio, only a group's first
						// frame starts a new group (CMAF marks every audio sample sync).
						if matches!(self.kind, Kind::Audio(_)) {
							frame.keyframe = reading.decoded == 0;
						} else {
							frame.keyframe |= reading.decoded == 0;
						}
						reading.decoded += 1;
						cut.extend(parts.push_at(stamp.unwrap_or(frame.timestamp), frame)?);
					}
					Decoded::Marker { latest, bound } => {
						if matches!(self.kind, Kind::Video(_))
							&& let Some(latest) = latest
							&& let Some(last) = parts.newest()
							&& last.duration.is_none()
						{
							last.duration = timestamp_gap(latest, bound, self.timescale)?;
						}
					}
				}
			}
		}
	}

	/// Decode one wire frame of a group: its pictures or packets, through the transform, each
	/// raising the group's latest presentation time, and its duration markers.
	fn decode(&mut self, wire: moq_net::frame::Frame) -> crate::Result<Vec<Decoded>> {
		use crate::container::Container as _;

		let mut out = Vec::new();
		for mut frame in self.container.decode(wire)? {
			if let Some(bound) = self.container.end(&frame) {
				out.push(Decoded::Marker {
					latest: self.latest,
					bound,
				});
				continue;
			}
			if let Some(transform) = self.transform.as_mut() {
				let payload = transform.transform(frame.payload.clone(), frame.keyframe)?;
				// Track mid-stream reconfiguration even on parameter-only frames.
				if let Some(d) = transform.codec_private()
					&& self.description.as_ref() != Some(d)
				{
					self.description = Some(d.clone());
					self.resolve_video_dimensions(None)?;
				}
				let Some(payload) = payload else { continue };
				frame.payload = payload;
			} else {
				self.resolve_video_dimensions(Some(&frame.payload))?;
			}
			self.latest = Some(
				self.latest
					.map_or(frame.timestamp, |pts| crate::container::later(pts, frame.timestamp)),
			);
			out.push(Decoded::Frame(frame));
		}
		Ok(out)
	}

	/// The picture size `keyframe` decodes to: from its in-band parameter sets (Annex-B, or
	/// length-prefixed beside an avc3/hev1 record) or its frame header (VP8, VP9, and AV1, whose
	/// frame may override its sequence maximum), else the catalog `description`, or `None` for audio
	/// or a codec that declares neither.
	///
	/// Pass a group's first frame: the picture size of a track may change at any keyframe, which
	/// only the media says, so reading this per group tells which config muxes it. It leaves the
	/// [`init`](Self::init) untouched.
	pub fn picture_size(&mut self, keyframe: &Frame) -> crate::Result<Option<(u32, u32)>> {
		let Kind::Video(config) = &self.kind else {
			return Ok(None);
		};
		let payload = &keyframe.payload;
		let description = match self.transform.as_mut() {
			Some(transform) => {
				transform.transform(payload.clone(), true)?;
				transform.codec_private().cloned()
			}
			None => {
				let description = self.description.as_deref().unwrap_or_default();
				let size = match &config.codec {
					VideoCodec::AV1(_) => av1::frame_size(payload, description.get(4..).unwrap_or_default())?,
					codec if !description.is_empty() => in_band_dimensions(codec, description, payload)?,
					_ => None,
				};
				if size.is_some() {
					return Ok(size);
				}
				self.description.clone()
			}
		};
		let size = match &description {
			Some(record) => record_dimensions(&config.codec, record)?,
			None => None,
		};
		match size {
			Some(size) => Ok(Some(size)),
			None => frame_dimensions(&config.codec, payload),
		}
	}

	/// Read the picture size off `frame`, or without one off a new record, unless one is known.
	fn resolve_video_dimensions(&mut self, frame: Option<&[u8]>) -> crate::Result<()> {
		let Kind::Video(config) = &mut self.kind else {
			return Ok(());
		};
		if catalog_dimensions(config).is_some() {
			return Ok(());
		}
		let size = match (frame, &self.description) {
			(Some(frame), _) => frame_dimensions(&config.codec, frame)?,
			(None, Some(record)) => record_dimensions(&config.codec, record)?,
			(None, None) => None,
		};
		if let Some((width, height)) = size {
			config.coded_width = Some(width);
			config.coded_height = Some(height);
		}
		Ok(())
	}

	/// Build the rendition's CMAF init segment (ftyp+moov), or `None` if it isn't buildable yet.
	///
	/// A `Cmaf` rendition's catalog init passes through (with the track id normalized to match
	/// [`fragment`](Self::fragment)); a `Legacy`/`Loc` rendition's is synthesized from the catalog
	/// config. `None` means a video rendition whose codec config or geometry hasn't been resolved
	/// yet: [`read`](Self::read) a group (its keyframe carries those fields) and call again.
	pub fn init(&self) -> crate::Result<Option<Bytes>> {
		// An inline codec carries its config in-band, so the init can't be built until a keyframe
		// group has been read.
		if self.transform.is_some() && self.description.is_none() {
			return Ok(None);
		}
		if matches!(
			self.catalog_container(),
			CatalogContainer::Legacy | CatalogContainer::Loc | CatalogContainer::Raw | CatalogContainer::Cts
		) && let Kind::Video(config) = &self.kind
			&& catalog_dimensions(config).is_none()
		{
			return Ok(None);
		}

		let mut traks: Vec<mp4_atom::Trak> = Vec::new();
		let mut trexs: Vec<mp4_atom::Trex> = Vec::new();
		let mut ftyp: Option<mp4_atom::Ftyp> = None;

		match self.catalog_container() {
			CatalogContainer::Cmaf { init, .. } => {
				let lang = match &self.kind {
					Kind::Audio(config) => config.lang.as_deref(),
					Kind::Video(_) => None,
				};
				extract_init(init, TRACK_ID, lang, &mut ftyp, &mut traks, &mut trexs)?;
				if let Kind::Video(config) = &self.kind {
					for codec in traks.iter_mut().flat_map(|trak| &mut trak.mdia.minf.stbl.stsd.codecs) {
						super::fill_pasp(codec, config);
					}
				}
			}
			CatalogContainer::Legacy | CatalogContainer::Loc | CatalogContainer::Raw | CatalogContainer::Cts => {
				let trak = match &self.kind {
					Kind::Video(config) => {
						synthesize_video_trak(TRACK_ID, self.timescale.as_u64(), config, self.description.as_deref())?
					}
					Kind::Audio(config) => synthesize_audio_trak(TRACK_ID, self.timescale.as_u64(), config)?,
				};
				trexs.push(mp4_atom::Trex {
					track_id: trak.tkhd.track_id,
					default_sample_description_index: 1,
					..Default::default()
				});
				traks.push(trak);
			}
			other => return Err(crate::Error::unsupported_container(other)),
		}

		Ok(Some(super::encode_init(ftyp, traks, trexs)?))
	}

	/// The RFC 6381 codec string of the media this muxer serves, such as for an HLS `CODECS`
	/// attribute: the catalog's, naming the H.264 or H.265 sample entry [`init`](Self::init) writes.
	///
	/// The catalog says how the track carries its parameter sets, while a muxer moves them into the
	/// init when the catalog has no config record, so `avc3.42c01f` is served as `avc1.42c01f`. Known
	/// before any group is [`read`](Self::read).
	pub fn codec(&self) -> crate::Result<String> {
		let config = match &self.kind {
			Kind::Video(config) => config,
			Kind::Audio(config) => return Ok(config.codec.to_string()),
		};
		let mut codec = config.codec.clone();
		if let CatalogContainer::Cmaf { init, .. } = &config.container {
			let mut traks = Vec::new();
			extract_init(init, TRACK_ID, None, &mut None, &mut traks, &mut Vec::new())?;
			let entry = traks.first().and_then(|trak| trak.mdia.minf.stbl.stsd.codecs.first());
			match (&mut codec, entry) {
				(VideoCodec::H264(h264), Some(mp4_atom::Codec::Avc1(_))) => h264.in_band = false,
				(VideoCodec::H264(h264), Some(mp4_atom::Codec::Avc3(_))) => h264.in_band = true,
				(VideoCodec::H265(h265), Some(mp4_atom::Codec::Hvc1(_))) => h265.in_band = false,
				(VideoCodec::H265(h265), Some(mp4_atom::Codec::Hev1(_))) => h265.in_band = true,
				_ => {}
			}
		} else {
			// The transform builds a record only once it holds every parameter set, so it is never empty.
			match &mut codec {
				VideoCodec::H264(h264) => {
					h264.in_band = super::samples_keep_parameter_sets(config, h264.in_band, false);
				}
				VideoCodec::H265(h265) => {
					h265.in_band = super::samples_keep_parameter_sets(config, h265.in_band, false);
				}
				_ => {}
			}
		}
		Ok(codec.to_string())
	}

	/// Encode frames as one moof+mdat fragment.
	///
	/// The `tfdt` base decode time is the first frame's presentation timestamp (at the
	/// init segment's timescale), so the fragment is self-contained regardless of which group
	/// it came from. Frames without a duration get one inferred from the following frame's
	/// timestamp (falling back to the catalog frame rate / sample rate), so multi-sample
	/// fragments stay decodable. `sequence` is the moof sequence number, informative only.
	///
	/// `frames` may span several groups, and a sample is never timed by one in the next group
	/// even so: consecutive sequence numbers say nothing about whether the publisher paused
	/// across the boundary.
	///
	/// `end`, when the caller knows where the content ends (such as the next segment's start),
	/// times the last presented sample if neither its codec nor a duration marker does, and caps a
	/// duration a sample carries itself, such as a CMAF `trun` entry's.
	///
	/// HLS uses each segment's first PTS for `tfdt` and its own `end` for timing. Keeping no
	/// decode state across segments makes each URL byte-identical across edges and request
	/// orders. Decode spans can still overlap when boundary timestamps round to the same
	/// tick or a fixed-duration codec packet extends into the next segment.
	pub fn fragment(&self, sequence: u32, frames: &[Frame], end: Option<Timestamp>) -> crate::Result<Bytes> {
		// Cap stated durations before adding codec durations, which a rounded end could cut short.
		let cap = |mut frame: Frame| -> crate::Result<Frame> {
			if let (Some(end), Some(duration)) = (end, frame.duration)
				&& let Some(gap) = timestamp_gap(frame.timestamp, end, self.timescale)?
			{
				frame.duration = Some(crate::container::earlier(duration, gap));
			}
			Ok(frame)
		};
		if let Kind::Video(config) = &self.kind
			&& let Some(depth) = crate::container::declared::depth(config)?
			&& !frames.is_empty()
		{
			let scale = self.timescale.as_u64();
			let mut clock = super::export::Clock::segment(depth);
			let mut out = std::collections::VecDeque::with_capacity(frames.len());
			let mut groups = Vec::new();
			for group in frames.chunk_by(|_, next| !next.keyframe) {
				let start = out.len();
				if start > 0 {
					clock.start(Some(depth));
				}
				for frame in group {
					clock.push(cap(frame.clone())?, scale, &mut out)?;
				}
				clock.release(true, scale, &mut out)?;
				groups.push((start..out.len(), clock.finish_cadence()));
			}
			let mut frames: Vec<_> = out.into();
			// DASH and the preceding segment use the opening keyframe, even
			// when leading pictures present before it. Signed offsets keep their PTS.
			let base = super::timestamp_ticks(frames[0].timestamp, self.timescale)?;
			let end = end
				.map(|time| super::timestamp_ticks(time, self.timescale))
				.transpose()?;
			for (range, cadence) in groups {
				let (prior, next) = frames.split_at_mut(range.end);
				let successor = next.first();
				super::export::time_group(
					&mut prior[range],
					None,
					successor,
					if successor.is_none() { end } else { None },
					cadence,
					self.timescale,
					self.default_frame,
				)?;
			}
			if let Some(end) = end {
				cap_segment_end(&mut frames, base, end, self.timescale)?;
			}
			return Ok(super::encode_at(self.fragment_info(sequence), base, &frames)?.0);
		}

		let mut frames = frames.iter().cloned().map(cap).collect::<crate::Result<Vec<_>>>()?;
		apply_codec_durations(&mut frames, self.opus);
		let last = frames.iter_mut().max_by_key(|frame| frame.timestamp.as_micros().ok());
		if let (Some(end), Some(last)) = (end, last)
			&& last.duration.is_none()
			// Quantized at the output scale like the gaps between samples, so any end gap is
			// whole ticks; one within a tick falls back like a sample with no successor.
			&& let Some(duration) = timestamp_gap(last.timestamp, end, self.timescale)?
		{
			last.duration = Some(duration);
		}
		infer_missing_durations(&mut frames, None, self.default_frame, self.timescale, Run::Whole)?;
		let info = self.fragment_info(sequence);
		Ok(super::encode_fragment(info, &frames)?)
	}

	/// Cut segment `segment` into occupied windows of width `step` from `start` on the wire
	/// timeline. Feed groups through [`poll_read_parts`](Self::poll_read_parts), or frames
	/// through [`Parts::push`]. A zero step uses the smallest representable window, 1 ns.
	///
	/// Back to back, the parts are the segment's bytes, numbered in `mfhd` by `segment` and each
	/// part's index, and timed from their own samples alone, so the same frames cut the same bytes
	/// whenever they arrive (see [`Parts`]).
	pub fn parts(&self, segment: u64, start: Timestamp, step: Duration) -> crate::Result<Parts> {
		let (depth, reorder) = match &self.kind {
			Kind::Video(config) => (
				crate::container::declared::depth(config)?,
				config.reorder.is_none() && crate::codec::video::max_reorder(config) > 0,
			),
			Kind::Audio(_) => (None, false),
		};
		Parts::new(
			self.fragment_info(0),
			segment,
			(start, step),
			self.default_frame,
			self.opus,
			depth,
			reorder,
		)
	}

	/// Where a fragment sits: this muxer's single track, at its resolved timescale.
	fn fragment_info(&self, sequence: u32) -> super::FragmentInfo {
		super::FragmentInfo {
			track_id: TRACK_ID,
			timescale: self.timescale,
			sequence_number: sequence,
			kind: match self.kind {
				Kind::Audio(_) => super::Kind::Audio,
				Kind::Video(_) => super::Kind::Video,
			},
		}
	}
}

/// One wire frame of a group, decoded.
enum Decoded {
	/// A picture or packet, in decode order.
	Frame(Frame),
	/// A duration marker: the frame decoded before it ends at `bound`, its group's pictures so far
	/// presenting through `latest`.
	Marker {
		latest: Option<Timestamp>,
		bound: Timestamp,
	},
}

/// A single trun accumulates durations from tfdt even across pauses. Reserve
/// one tick per remaining sample without filling unused presentation time.
pub(super) fn cap_segment_end(
	frames: &mut [Frame],
	base: u64,
	end: u64,
	scale: moq_net::Timescale,
) -> super::Result<()> {
	let count = frames.len();
	// Rounding can leave fewer ticks than pictures. Overlap the next segment
	// only by the ticks needed to keep every decode time distinct.
	let mut ticks = end.saturating_sub(base).max(count as u64);
	for (i, frame) in frames.iter_mut().enumerate() {
		let remaining = (count - i - 1) as u64;
		let room = ticks - remaining;
		let duration =
			crate::container::earlier(frame.duration.ok_or(Error::PtsOverflow)?, Timestamp::new(room, scale)?);
		frame.duration = Some(duration);
		ticks -= u64::from(super::trun_duration(duration, scale)?);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use hang::catalog::{AudioCodec, VideoCodec};

	/// A millisecond track: the frames written here carry timestamps. It sets no max age, so a
	/// group finished whole stays readable after its span has passed.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None)
	}

	fn frame(micros: u64, keyframe: bool) -> Frame {
		Frame {
			timestamp: Timestamp::from_micros(micros).unwrap(),
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe,
			duration: None,
		}
	}

	// A fetched Legacy group round-trips through the muxer into a self-contained fragment:
	// synthesized init, keyframe-marked first sample, and a tfdt carrying the real PTS.
	#[tokio::test]
	async fn legacy_group_round_trips() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("v", timed())
			.unwrap();
		let mut subscriber = track.subscribe(None).ordered();
		let mut producer = crate::container::Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
		producer.write(frame(10_000_000, true)).unwrap();
		producer.write(frame(10_033_000, false)).unwrap();
		let _finished = producer.finish().unwrap();

		let mut group = subscriber.next_group().await.unwrap().expect("a group");

		let mut muxer = video_muxer();

		let init = muxer.init().unwrap().expect("init buildable for an out-of-band codec");
		assert_eq!(&init[4..8], b"ftyp");

		let frames = muxer.read(&mut group).await.unwrap();
		assert_eq!(frames.len(), 2);
		assert!(frames[0].keyframe, "the group's first frame is a keyframe");

		let fragment = muxer.fragment(7, &frames, None).unwrap();
		assert_eq!(&fragment[4..8], b"moof");

		// Decode it back: timestamps survive at the muxer's timescale (framerate * 1000).
		let timescale = moq_net::Timescale::new(30_000).unwrap();
		let decoded = super::super::decode(
			fragment,
			None,
			super::super::Track::new(timescale, crate::container::fmp4::Kind::Video),
		)
		.unwrap();
		assert_eq!(decoded.len(), 2);
		assert_eq!(decoded[0].timestamp.as_micros().unwrap(), 10_000_000);
		assert!(decoded[0].keyframe);
		assert_eq!(decoded[1].timestamp.as_micros().unwrap(), 10_033_000);
	}

	/// A group end times the group's last sample through fmp4 (and HLS, which
	/// uses the same [`Muxer::read`] / [`Muxer::fragment`] path).
	#[tokio::test]
	async fn the_group_end_times_the_trailing_sample() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("v", timed())
			.unwrap();
		let mut subscriber = track.subscribe(None).ordered();
		let mut producer = crate::container::Producer::new(track, HangWire::legacy(crate::container::Kind::Video));
		producer.write(frame(10_000_000, true)).unwrap();
		producer.write(frame(10_033_000, false)).unwrap();
		producer.cut(Some(Timestamp::from_micros(10_066_000).unwrap())).unwrap();
		let _finished = producer.finish().unwrap();

		let mut group = subscriber.next_group().await.unwrap().expect("a group");
		let mut muxer = video_muxer();
		let suffix = muxer.read(&mut group.clone().with_range(1..)).await.unwrap();
		assert_eq!(suffix[0].duration, None);
		let frames = muxer.read(&mut group).await.unwrap();
		assert_eq!(frames.len(), 2, "the end is not a sample");
		assert_eq!(frames[1].duration.unwrap().as_micros().unwrap(), 33_000);

		let fragment = muxer.fragment(0, &frames, None).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(990), Some(990)]);
	}

	#[tokio::test]
	async fn dimensionless_vp8_init_waits_for_keyframe_geometry() {
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("v", timed())
			.unwrap();
		let mut subscriber = track.subscribe(None).ordered();
		let mut producer = crate::container::Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
		producer
			.write(Frame {
				timestamp: Timestamp::ZERO,
				decode: None,
				// Key frame tag, start code, and 320x240 geometry.
				payload: Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
				keyframe: true,
				duration: None,
			})
			.unwrap();
		let _finished = producer.finish().unwrap();
		let mut group = subscriber.next_group().await.unwrap().expect("a group");

		let config = VideoConfig::new(VideoCodec::VP8);
		let mut muxer = Muxer::video(&config).unwrap();
		assert!(muxer.init().unwrap().is_none(), "geometry is unresolved before media");

		let frames = muxer.read(&mut group).await.unwrap();
		assert_eq!(frames.len(), 1);
		let init = muxer.init().unwrap().expect("keyframe geometry makes init buildable");
		let wire = super::super::Wire::from_init(&init).unwrap();
		let mp4_atom::Codec::Vp08(vp08) = &wire.trak().mdia.minf.stbl.stsd.codecs[0] else {
			panic!("expected VP8 sample entry");
		};
		assert_eq!((vp08.visual.width, vp08.visual.height), (320, 240));
	}

	#[test]
	fn malformed_fixed_description_errors_instead_of_waiting_for_geometry() {
		let mut config = VideoConfig::new(hang::catalog::H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		config.description = Some(Bytes::from_static(&[1]));

		assert!(matches!(
			Muxer::video(&config),
			Err(crate::Error::H264(crate::codec::h264::Error::AvccTooShort))
		));
	}

	// A 30 fps Legacy VP8 rendition: no description needed, so the muxer builds without media.
	fn video_muxer() -> Muxer {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(30.0);
		Muxer::video(&config).unwrap()
	}

	// Each keyframe reports the size its own parameter sets or frame header declare, so a track
	// that resizes in band is read group by group; one carrying none keeps the active set's.
	#[test]
	fn a_keyframe_reports_its_in_band_picture_size() {
		use crate::codec::h264::fixtures::{PPS, SPS_ANAMORPHIC, SPS_EXTENDED_SAR};
		let annexb = |nals: &[&[u8]]| {
			let payload: Vec<u8> = nals.iter().flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat()).collect();
			Frame {
				payload: payload.into(),
				..frame(0, true)
			}
		};
		let idr = &[0x65, 0x88, 0x84, 0x21][..];
		let mut config = VideoConfig::new(VideoCodec::H264(hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x28,
			in_band: true,
		}));
		config.framerate = Some(25.0);
		let mut muxer = Muxer::video(&config).unwrap();
		let sizes = [
			annexb(&[SPS_ANAMORPHIC, PPS, idr]),
			annexb(&[SPS_EXTENDED_SAR, PPS, idr]),
			annexb(&[idr]),
		]
		.map(|keyframe| muxer.picture_size(&keyframe).unwrap());
		assert_eq!(sizes, [Some((1440, 1080)), Some((64, 48)), Some((64, 48))]);
		assert!(muxer.init().unwrap().is_none(), "probing builds no init");

		// avc3 and hev1 keep their sets in band beside a record, which fixes only the NAL length
		// size: a keyframe's own SPS wins, and one without keeps the record's.
		let length_prefixed = |nals: &[&[u8]]| {
			let payload: Vec<u8> = nals
				.iter()
				.flat_map(|nal| [&(nal.len() as u32).to_be_bytes()[..], nal].concat())
				.collect();
			Frame {
				payload: payload.into(),
				..frame(0, true)
			}
		};
		let mut avc3 = config.clone();
		avc3.description = Some(
			crate::codec::h264::build_avcc(&[Bytes::from_static(SPS_ANAMORPHIC)], &[Bytes::from_static(PPS)]).unwrap(),
		);
		let mut muxer = Muxer::video(&avc3).unwrap();
		let sizes = [length_prefixed(&[SPS_EXTENDED_SAR, PPS, idr]), length_prefixed(&[idr])]
			.map(|keyframe| muxer.picture_size(&keyframe).unwrap());
		assert_eq!(sizes, [Some((64, 48)), Some((1440, 1080))]);

		use crate::codec::h265::fixtures as h265;
		let mut hev1 = crate::codec::h265::config_from_hvcc(&h265::hvcc()).unwrap();
		let VideoCodec::H265(codec) = &mut hev1.codec else {
			unreachable!("an hvcC describes H.265")
		};
		codec.in_band = true;
		hev1.framerate = Some(25.0);
		let mut muxer = Muxer::video(&hev1).unwrap();
		let slice = &[0x26, 0x01, 0xaf][..];
		let sizes = [
			length_prefixed(&[h265::VPS, h265::SPS_ANAMORPHIC, h265::PPS, slice]),
			length_prefixed(&[slice]),
		]
		.map(|keyframe| muxer.picture_size(&keyframe).unwrap());
		assert_eq!(sizes, [Some((1440, 1080)), Some((1280, 720))]);

		// An AV1 key frame's own size, not its sequence maximum, read against the av1C's sequence
		// header when the unit carries none.
		use crate::codec::av1::fixtures::RESIZED_KEY;
		let (sequence, unit) = RESIZED_KEY[2..].split_at(13);
		let av1 = crate::codec::av1::config_from_av1c(&[&[0x81, 0x00, 0x0c, 0x00], sequence].concat()).unwrap();
		let mut muxer = Muxer::video(&av1).unwrap();
		let sizes = [RESIZED_KEY, unit].map(|payload| {
			let keyframe = Frame {
				payload: Bytes::copy_from_slice(payload),
				..frame(0, true)
			};
			muxer.picture_size(&keyframe).unwrap()
		});
		assert_eq!(sizes, [Some((320, 240)), Some((320, 240))]);

		// VP8 declares its size in every keyframe header, whatever the catalog says.
		let keyframe = Frame {
			payload: Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x80, 0x02, 0xe0, 0x01]),
			..frame(0, true)
		};
		assert_eq!(video_muxer().picture_size(&keyframe).unwrap(), Some((640, 480)));
		let audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		assert_eq!(Muxer::audio(&audio).unwrap().picture_size(&keyframe).unwrap(), None);
	}

	#[test]
	fn fragment_with_no_frames_is_empty() {
		assert!(video_muxer().fragment(0, &[], None).unwrap().is_empty());
	}

	/// A known end times the last sample, unless its codec already states its duration: an end
	/// rounded to the millisecond would cut a sub-millisecond Opus packet short.
	#[test]
	fn an_end_times_only_an_untimed_last_sample() {
		let at = |micros| Timestamp::from_micros(micros).unwrap();
		let video = [frame(0, true), frame(33_000, false)];
		let fragment = video_muxer().fragment(0, &video, Some(at(66_000))).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(990), Some(990)]);

		// 20 ms of 48 kHz Opus: TOC config 15 (SILK/WB 20 ms), one frame.
		let opus = Muxer::audio(&AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();
		let packet = Frame {
			timestamp: at(3_980_500),
			decode: None,
			payload: Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]),
			keyframe: true,
			duration: None,
		};
		let fragment = opus.fragment(0, &[packet], Some(at(4_000_000))).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(960)]);
	}

	/// A sample's own duration stops at a known end, so a fragment never runs past where its
	/// content ends, while one ending before it keeps its own.
	#[test]
	fn an_end_caps_a_sample_s_own_duration() {
		let at = |micros| Timestamp::from_micros(micros).unwrap();
		let lasting = |millis| Frame {
			duration: Some(Timestamp::from_millis(millis).unwrap()),
			..frame(0, true)
		};
		let fragment = video_muxer().fragment(0, &[lasting(40)], Some(at(20_000))).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(600)]);
		let fragment = video_muxer().fragment(0, &[lasting(10)], Some(at(20_000))).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(300)]);
		// Every sample crossing the end stops there, not only the last presented.
		let early = Frame {
			timestamp: at(0),
			duration: Some(Timestamp::from_millis(60).unwrap()),
			..frame(0, true)
		};
		let late = Frame {
			timestamp: at(10_000),
			duration: Some(Timestamp::from_millis(40).unwrap()),
			..frame(10_000, false)
		};
		let fragment = video_muxer().fragment(0, &[early, late], Some(at(20_000))).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(600), Some(300)]);
	}

	/// The end gap is measured at the output timescale, like the gaps between samples: one that
	/// is no whole number of ticks still times the sample, and so does one finer than the
	/// sample's own scale.
	#[test]
	fn an_end_is_quantized_at_the_output_timescale() {
		let at = |micros| Timestamp::from_micros(micros).unwrap();
		let video = [frame(0, true), frame(33_333, false)];
		let fragment = video_muxer().fragment(0, &video, Some(at(66_666))).unwrap();
		assert_eq!(
			super::super::sample_durations(&fragment),
			vec![Some(1_000), Some(1_000)]
		);

		let coarse = Frame {
			timestamp: Timestamp::new(1, moq_net::Timescale::new(1).unwrap()).unwrap(),
			..frame(0, true)
		};
		let fragment = video_muxer().fragment(0, &[coarse], Some(at(1_500_000))).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(15_000)]);
	}

	#[test]
	fn ntsc_fallback_duration_uses_the_derived_timescale() {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.framerate = Some(30_000.0 / 1001.0);
		let muxer = Muxer::video(&config).unwrap();
		assert_eq!(muxer.timescale().as_u64(), 30_000);

		let frame = Frame {
			timestamp: Timestamp::ZERO,
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe: true,
			duration: None,
		};
		let fragment = muxer.fragment(0, std::slice::from_ref(&frame), None).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(1001)]);
	}

	#[test]
	fn microsecond_pts_quantize_without_timeline_drift() {
		let muxer = video_muxer();
		let input = [0, 33_333, 66_667].map(|micros| Frame {
			timestamp: Timestamp::from_micros(micros).unwrap(),
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe: micros == 0,
			duration: None,
		});

		let fragment = muxer.fragment(0, &input, None).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(1_000); 3]);
		assert_eq!(super::super::timeline(&fragment), (0, vec![0; 3]));
	}

	#[test]
	fn low_framerate_fallback_fits_mp4_timing_fields() {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(0.0011);
		let muxer = Muxer::video(&config).unwrap();
		assert_eq!(muxer.timescale().as_u64(), 11);
		assert!(muxer.init().unwrap().is_some());

		let frame = Frame {
			timestamp: Timestamp::ZERO,
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe: true,
			duration: None,
		};
		let fragment = muxer.fragment(0, &[frame], None).unwrap();
		assert_eq!(super::super::sample_durations(&fragment), vec![Some(10_000)]);
	}

	#[test]
	fn unusable_framerate_uses_the_standard_fallback_rate() {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.framerate = Some(0.0005);
		let muxer = Muxer::video(&config).unwrap();
		let timescale = moq_net::Timescale::new(90_000).unwrap();
		assert_eq!(muxer.timescale(), timescale);

		let frame = Frame {
			timestamp: Timestamp::ZERO,
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe: true,
			duration: None,
		};
		let decoded = super::super::decode(
			muxer.fragment(0, &[frame], None).unwrap(),
			None,
			super::super::Track::new(timescale, crate::container::fmp4::Kind::Video),
		)
		.unwrap();
		assert_eq!(decoded[0].duration.unwrap().as_scale(timescale).unwrap(), 3_000);
	}

	// A downstream timeline fixed at 90 kHz overrides the framerate-derived default, and the
	// init and the fragments have to agree on it.
	#[test]
	fn with_timescale_overrides_the_catalog_derived_scale() {
		let timescale = moq_net::Timescale::new(90_000).unwrap();
		assert_eq!(video_muxer().timescale().as_u64(), 30_000, "framerate * 1000");

		let muxer = video_muxer().with_timescale(timescale).unwrap();
		assert_eq!(muxer.timescale(), timescale);

		let init = muxer.init().unwrap().expect("init buildable for an out-of-band codec");
		let trak = super::super::Wire::from_init(&init).unwrap();
		assert_eq!(trak.trak().mdia.mdhd.timescale, 90_000);

		// One 30 fps frame period is 3000 ticks at 90 kHz.
		let frame = Frame {
			timestamp: Timestamp::from_scale(3_000, 90_000).unwrap(),
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe: true,
			duration: Some(Timestamp::from_scale(3_000, 90_000).unwrap()),
		};
		let decoded = super::super::decode(
			muxer.fragment(0, &[frame], None).unwrap(),
			None,
			super::super::Track::new(timescale, crate::container::fmp4::Kind::Video),
		)
		.unwrap();
		assert_eq!(decoded[0].timestamp.as_micros().unwrap(), 33_333);
	}

	#[test]
	fn with_timescale_recomputes_the_fallback_frame_duration() {
		let timescale = moq_net::Timescale::new(90_000).unwrap();
		let muxer = video_muxer().with_timescale(timescale).unwrap();
		let frame = Frame {
			timestamp: Timestamp::ZERO,
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe: true,
			duration: None,
		};

		let decoded = super::super::decode(
			muxer.fragment(0, &[frame], None).unwrap(),
			None,
			super::super::Track::new(timescale, crate::container::fmp4::Kind::Video),
		)
		.unwrap();
		assert_eq!(decoded[0].duration.unwrap().as_scale(timescale).unwrap(), 3_000);
	}

	// mdhd.timescale is 32 bits, but moq_net::Timescale spans the whole QUIC varint range. A
	// wider scale used to truncate into the init while the fragments kept the full value,
	// silently putting them on different timelines.
	#[test]
	fn with_timescale_rejects_a_scale_too_large_for_mdhd() {
		let too_large = moq_net::Timescale::new(u64::from(u32::MAX) + 1).unwrap();
		// Muxer isn't Debug, so match the Result rather than unwrap_err() it.
		assert!(matches!(
			video_muxer().with_timescale(too_large),
			Err(crate::Error::Cmaf(Error::TimescaleTooLarge(_)))
		));

		// The largest scale the field can hold is still accepted.
		let largest = moq_net::Timescale::new(u64::from(u32::MAX)).unwrap();
		let muxer = video_muxer().with_timescale(largest).unwrap();
		assert_eq!(muxer.timescale(), largest);
	}

	// The same truncation was reachable without with_timescale at all: the video timescale is
	// `framerate * 1000`, so an absurd catalog framerate overflows the field on its own.
	#[test]
	fn init_rejects_a_catalog_scale_too_large_for_mdhd() {
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(5_000_000.0); // 5e9 ticks, past u32::MAX
		let err = Muxer::video(&config).unwrap().init().unwrap_err();
		assert!(
			matches!(err, crate::Error::Cmaf(Error::TimescaleTooLarge(_))),
			"got {err:?}"
		);
	}

	// A Cmaf rendition's init passes through from the catalog at its own scale, so an override
	// would leave the init and the fragments on different timelines.
	#[test]
	fn with_timescale_rejects_a_cmaf_rendition() {
		// Any valid single-track init will do; a synthesized one saves a fixture. Build it at
		// 48 kHz so the scale can only have come from the init: the framerate below would
		// otherwise derive 30_000, and the catalog carries no timescale of its own.
		let init = video_muxer()
			.with_timescale(moq_net::Timescale::new(48_000).unwrap())
			.unwrap()
			.init()
			.unwrap()
			.unwrap();
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.framerate = Some(30.0);
		config.container = CatalogContainer::Cmaf { init };

		let muxer = Muxer::video(&config).unwrap();
		assert_eq!(muxer.timescale().as_u64(), 48_000, "read from the init segment");
		assert!(muxer.with_timescale(moq_net::Timescale::new(90_000).unwrap()).is_err());
	}

	// The HLS origin accumulates every group of a (multi-group) audio segment into ONE fragment,
	// and for audio those groups are often one packet each -- so every sample sits at a group
	// boundary and none of them may borrow the next packet's timestamp (consecutive sequence
	// numbers don't rule out a publisher pausing across the boundary). Opus stating its own
	// duration is what keeps the whole run exact anyway, rather than dropping every packet onto
	// the ~21.3 ms 1024/sample_rate fallback.
	#[tokio::test]
	async fn audio_fragment_takes_durations_from_the_codec() {
		use hang::catalog::AudioCodec;

		let config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		let muxer = Muxer::audio(&config).unwrap();

		// 20 ms of 48 kHz Opus: TOC config 15 (SILK wideband, 20 ms), one frame per packet.
		let packet = Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]);
		let frames: Vec<Frame> = (0..4)
			.map(|i| Frame {
				payload: packet.clone(),
				..frame(i * 20_000, true)
			})
			.collect();
		let fragment = muxer.fragment(0, &frames, None).unwrap();

		let timescale = moq_net::Timescale::new(48_000).unwrap();
		let decoded = super::super::decode(
			fragment,
			None,
			super::super::Track::new(timescale, crate::container::fmp4::Kind::Video),
		)
		.unwrap();
		assert_eq!(decoded.len(), 4);
		for f in &decoded {
			assert_eq!(
				f.duration.unwrap().as_micros().unwrap(),
				20_000,
				"TOC duration, not the fallback"
			);
		}
	}

	/// `codec` names the sample entry `init` writes, for every way a track carries its parameter
	/// sets: H.265 follows H.264, and a CMAF init's own entry wins over the catalog's string.
	#[test]
	fn codec_names_the_served_sample_entry() {
		use crate::codec::{h264, h265};

		let annexb = |nals: &[&[u8]]| -> Bytes {
			let nals = nals.iter().flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat());
			nals.collect::<Vec<_>>().into()
		};
		let entry = |init: &Bytes| {
			let mut traks = Vec::new();
			extract_init(init, TRACK_ID, None, &mut None, &mut traks, &mut Vec::new()).unwrap();
			match &traks[0].mdia.minf.stbl.stsd.codecs[..] {
				[mp4_atom::Codec::Avc1(_)] => "avc1",
				[mp4_atom::Codec::Avc3(_)] => "avc3",
				[mp4_atom::Codec::Hvc1(_)] => "hvc1",
				[mp4_atom::Codec::Hev1(_)] => "hev1",
				other => panic!("unexpected sample entries: {other:?}"),
			}
		};

		let mut avc = h264::Avc1::new();
		let avc_sets = annexb(&[h264::fixtures::SPS_ANAMORPHIC, h264::fixtures::PPS]);
		avc.transform(avc_sets.clone()).unwrap();
		let mut hevc = h265::Hvc1::new();
		let hevc_sets = annexb(&[h265::fixtures::VPS, h265::fixtures::SPS, h265::fixtures::PPS]);
		hevc.transform(hevc_sets.clone()).unwrap();

		for (out_of_band, in_band, suffix, record, sets) in [
			("avc1", "avc3", "42c01f", avc.avcc().unwrap(), &avc_sets),
			("hvc1", "hev1", "1.6.L93.90", hevc.hvcc().unwrap(), &hevc_sets),
		] {
			for (catalog, description, served) in [
				// The sets move into the init, whatever the catalog says.
				(in_band, None, out_of_band),
				(in_band, Some(Bytes::new()), out_of_band),
				(out_of_band, None, out_of_band),
				// The samples pass through beside the catalog's record.
				(in_band, Some(record.clone()), in_band),
				(out_of_band, Some(record.clone()), out_of_band),
			] {
				let context = format!("{catalog} {description:?}");
				let mut config = VideoConfig::new(format!("{catalog}.{suffix}").parse::<VideoCodec>().unwrap());
				(config.coded_width, config.coded_height) = (Some(320), Some(240));
				config.description = description;
				let mut muxer = Muxer::video(&config).unwrap();
				let codec = muxer.codec().unwrap();
				assert_eq!(codec, format!("{served}.{suffix}"), "{context}");
				if let Some(transform) = muxer.transform.as_mut() {
					transform.transform(sets.clone(), true).unwrap();
					muxer.description = transform.codec_private().cloned();
				}
				let init = muxer.init().unwrap().expect("a record and dimensions");
				assert_eq!(entry(&init), served, "{context}");
				assert_eq!(muxer.codec().unwrap(), codec, "known before any media: {context}");

				// The same init passed through under the other string.
				for catalog in [in_band, out_of_band] {
					let mut cmaf = config.clone();
					cmaf.codec = format!("{catalog}.{suffix}").parse().unwrap();
					cmaf.description = Some(record.clone());
					cmaf.container = CatalogContainer::Cmaf { init: init.clone() };
					let muxer = Muxer::video(&cmaf).unwrap();
					assert_eq!(muxer.codec().unwrap(), codec, "cmaf {catalog}: {context}");
					assert_eq!(
						entry(&muxer.init().unwrap().unwrap()),
						served,
						"cmaf {catalog}: {context}"
					);
				}
			}

			// A record listing no sets leaves them in the samples, as the live export declares.
			let mut config = VideoConfig::new(format!("{in_band}.{suffix}").parse::<VideoCodec>().unwrap());
			(config.coded_width, config.coded_height) = (Some(320), Some(240));
			let empty = match &config.codec {
				VideoCodec::H264(codec) => h264::catalog_avcc(codec),
				VideoCodec::H265(codec) => h265::catalog_hvcc(codec),
				_ => unreachable!(),
			}
			.unwrap();
			let trak = synthesize_video_trak(TRACK_ID, 90_000, &config, Some(&empty)).unwrap();
			let init = crate::container::fmp4::encode_init(None, vec![trak], Vec::new()).unwrap();
			assert_eq!(entry(&init), in_band);
		}

		assert_eq!(video_muxer().codec().unwrap(), "vp8");
		let audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		assert_eq!(Muxer::audio(&audio).unwrap().codec().unwrap(), "opus");
	}
}
