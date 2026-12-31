use bytes::{Bytes, BytesMut};
use hang::catalog::{AudioConfig, Container, VideoConfig};
use moq_net::Timestamp;
use mp4_atom::{Atom, DecodeMaybe, Encode, Moof, Moov, Trak};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::{Error, Kind, edit::Edit, sample};
use crate::Result;
use crate::catalog::Estimator;
use crate::container::isobmff::Captioned;
use crate::container::producer::{Streamed, finish_group, lost};
use crate::container::rotation::Shared;

/// Imports fragmented MP4 (fMP4/CMAF) into a MoQ broadcast.
///
/// By default each fragment is unwrapped: every sample becomes one
/// [`Legacy`](Container::Legacy) frame carrying the codec payload, timed at its presentation time,
/// so a consumer needs no ISO BMFF parser. Either way, each track's edit list is applied to the
/// frame timestamps and left out of the catalog. [`with_cmaf`](Self::with_cmaf) instead
/// republishes each fragment whole as one [`Cmaf`](Container::Cmaf) frame, for a source whose exact
/// `trun` timing must survive.
///
/// ## Supported Codecs
///
/// **Video:**
/// - H.264 (AVC1/AVC3)
/// - H.265 (HEV1/HVC1)
/// - VP8
/// - VP9
/// - AV1
///
/// **Audio:**
/// - AAC (MP4A)
/// - Opus
/// - FLAC
///
/// **Text:** WebVTT (`wvtt`), reconstructed as timed text, and TTML (`stpp`) documents moved onto the
/// catalog clock; unsupported subtitle codecs, including other XML namespaces, are skipped.
pub struct Import<E: crate::catalog::hang::CatalogExt = ()> {
	/// The broadcast being produced
	broadcast: moq_net::broadcast::Producer,

	/// The catalog being produced
	catalog: crate::catalog::Producer<E>,

	/// Held until the first fragment anchors the clock, so the catalog is withheld from the broadcast
	/// until every rendition is in and its root `clock` is final (and, when composed with other
	/// importers, until they release theirs too).
	initial_reservation: Option<crate::catalog::Reserved<E>>,

	/// The source's timestamp base: the first fragment anchors it, and every sample's timestamp
	/// shifts by its offset onto the catalog clock. The `tfdt` inside a passthrough fragment stays
	/// verbatim.
	timebase: crate::catalog::Timebase<E>,

	// Which track roles to publish. `None` imports every supported track.
	select: Option<crate::select::Broadcast>,

	audio_lang: Option<String>,
	audio_label: Option<String>,
	audio_preference: i32,
	/// The least jitter each track declares.
	jitter: Option<Duration>,

	// Republish each fragment whole as CMAF instead of unwrapping its samples.
	cmaf: bool,

	// A lookup to tracks in the broadcast
	tracks: HashMap<u32, Fmp4Track<E>>,
	text: HashMap<u32, super::text::Track>,

	// Track ids skipped by `select`, so their moof fragments are ignored rather
	// than treated as referencing an unknown track.
	skipped: HashSet<u32>,

	// The moov atom at the start of the file.
	moov: Option<Moov>,

	// The latest moof header
	moof: Option<Moof>,
	// Bytes consumed since that moof began, including intervening boxes.
	moof_span: usize,

	// Bytes carried across calls: a partial atom at the tail of one `decode` waits
	// here for the rest to arrive on the next call.
	buffer: BytesMut,
	body: Option<Body>,

	// Whether input is still accepted. A refused chunk may contain unread bytes, so no later chunk
	// can resume its framing.
	input: crate::container::Input,

	// A segment boundary (a styp or an explicit `cut()`) waiting to land on the next fragment.
	pending_cut: bool,

	// Which segment the fragments arriving now belong to. Bumped at each boundary; a track whose
	// open group belongs to an older one rolls, so every track segments identically.
	segment: u64,

	// An audio-only import's open segment closes once any track's `span` carries a join, since
	// nothing in the container says where a segment ends.
	join: crate::container::Join,

	dropped_metadata: u64,

	// A rejoin or discontinuity waiting for the fragment still publishing.
	deferred: Deferred,
}

/// The catalog entry for one passthrough track, whichever section it lives in, retired on drop.
enum Rendition<E: crate::catalog::hang::CatalogExt> {
	Video(crate::catalog::VideoTrack<E>),
	Audio(crate::catalog::AudioTrack<E>),
}

impl<E: crate::catalog::hang::CatalogExt> Rendition<E> {
	fn raise_jitter(&mut self, jitter: Duration) -> crate::Result<()> {
		match self {
			Self::Video(rendition) => rendition.raise_jitter(jitter),
			Self::Audio(rendition) => rendition.raise_jitter(jitter),
		}
	}

	/// Note where the track's media is; see [`crate::catalog::Change`].
	fn mark(&mut self, change: crate::catalog::Change) {
		match self {
			Self::Video(rendition) => rendition.mark(change),
			Self::Audio(rendition) => rendition.mark(change),
		}
	}

	/// Keep the finished `track` listed with what it presented.
	fn finish(self, span: crate::catalog::Span, track: &moq_net::track::Producer) -> crate::Result<Option<Self>> {
		match self {
			Self::Video(rendition) => Ok(rendition.finish(span, track)?.map(Self::Video)),
			Self::Audio(rendition) => Ok(rendition.finish(span, track)?.map(Self::Audio)),
		}
	}

	/// Drop the finished renditions the catalog no longer keeps now that media reached `edge`.
	fn expire(&self, edge: Option<Timestamp>) {
		match self {
			Self::Video(rendition) => rendition.expire(edge),
			Self::Audio(rendition) => rendition.expire(edge),
		}
	}

	/// Take what the track measured toward an initial catalog waiting for it.
	fn measure(&mut self, estimator: &Estimator, ended: bool) {
		match self {
			Self::Video(rendition) if rendition.measuring() => rendition.measure(estimator.measurement(ended)),
			Self::Audio(rendition) if rendition.measuring() => rendition.measure(estimator.measurement(ended)),
			_ => {}
		}
	}
}

struct Fmp4Track<E: crate::catalog::hang::CatalogExt> {
	kind: Kind,

	/// The `trex` values this track's samples fall back to.
	defaults: sample::Defaults,

	/// The `mdhd` timescale the samples count in.
	timescale: moq_net::Timescale,

	/// The edit list, applied to every sample's presentation time.
	edit: Edit,

	/// No sync sample precedes the next sample, since the import joined mid-GOP or the edit list
	/// dropped the last one, so the samples decoding from it go too.
	orphaned: bool,

	// The decode time of the last fragment, which the next one has to advance past.
	last_decode_time: Option<u64>,

	// The shortest declared sample duration, used when a final sample leaves its end open.
	sample_duration: Option<Timestamp>,

	// The segment this track's open group belongs to. A mismatch with `Import::segment` rolls the
	// group, which is what keeps audio on the same boundaries as video.
	segment: Option<u64>,

	// Where this track's media in an audio-only import's open segment starts and ends, on the
	// catalog clock. Measured per track, so one lagging another never holds the segment open, and
	// the end bounds its group when the segment closes.
	span: Option<(Timestamp, Timestamp)>,

	output: Output<E>,

	/// The CEA-608 captions in an H.264 or H.265 track's SEI.
	captions: Option<Box<Captioned>>,

	/// An unwrapped AV1 track's sequence header, restored to each sync sample without one.
	av1: Option<super::av1::Av1>,
}

/// Where a track's samples are published.
enum Output<E: crate::catalog::hang::CatalogExt> {
	/// One CMAF frame per fragment.
	Passthrough(Box<Passthrough<E>>),
	/// One Legacy frame per sample.
	Video(crate::container::Producer<crate::catalog::hang::Wire, VideoConfig>),
	/// One Legacy frame per sample.
	Audio(crate::container::Producer<crate::catalog::hang::Wire, AudioConfig>),
}

/// A track republishing its source fragments whole, writing groups by hand.
struct Passthrough<E: crate::catalog::hang::CatalogExt> {
	/// The catalog entry, which removes itself on drop.
	rendition: Option<Rendition<E>>,

	track: moq_net::track::Producer,
	group: Group,
	plan: Plan,

	// This track's place in the broadcast's join interval. Passthrough writes groups by hand (no
	// `container::Producer`), so it reports what its estimator measured itself.
	member: Option<crate::catalog::interval::Member>,

	// Measures the track's bitrate, for its bandwidth claim, and its join interval from the
	// fragments.
	estimator: Estimator,

	/// Peak-hold claim on the connection allocator. Passthrough writes groups by
	/// hand, so this sits beside the estimator the same way it does on a
	/// [`container::Producer`](crate::container::Producer).
	claim: crate::catalog::Claim,

	/// What the fragments written presented, which the catalog entry declares once the track finishes.
	reach: crate::catalog::Reach,

	/// The samples and sample bytes the catalog reports this track has written.
	sent: std::sync::Arc<crate::stats::Sent>,
}

#[derive(Default)]
enum Group {
	#[default]
	Empty,
	/// The frame owns its group until its last byte arrives.
	Writing {
		frame: moq_net::frame::Producer,
		end: Option<Timestamp>,
	},
	Open {
		group: moq_net::group::Producer,
		end: Option<Timestamp>,
	},
	/// Full, waiting for a successor to bound its last sample if they overlap.
	Closed {
		group: moq_net::group::Producer,
		end: Option<Timestamp>,
	},
	/// The cache took the group back while a fragment was streaming into it. The fragments that
	/// continue it are dropped, until one opens the next group.
	Lost,
}

/// Where the fragments planned so far leave the track, even before their bytes arrive.
#[derive(Default)]
struct Plan {
	open: bool,
	/// The latest group's start, which the next group may not start below.
	start: Option<Timestamp>,
	/// The latest group's key, which the next group's has to pass.
	key: Option<u64>,
	/// The newest sample, which the next group starts after.
	newest: Option<Timestamp>,
	/// Every sample of the latest group presents after this sample of an earlier group.
	ceiling: Option<Timestamp>,
	/// The latest sync sample planned, whose leading pictures present before it.
	keyframe: Option<Timestamp>,
	/// Later leading pictures may depend on a leading picture that was dropped.
	tainted: bool,
}

impl<E: crate::catalog::hang::CatalogExt> Passthrough<E> {
	/// Claim the measured bitrate, and report the longest group into the join interval and every
	/// estimate into an initial catalog waiting for them.
	fn report(&mut self) {
		self.claim
			.update(&self.track.demand(), self.estimator.estimate().bitrate);
		if let Some(member) = self.member.as_mut() {
			member.report(self.estimator.interval());
		}
		if let Some(rendition) = &mut self.rendition {
			rendition.measure(&self.estimator, false);
		}
		if let Some(rendition) = &self.rendition {
			rendition.expire(self.plan.newest);
		}
	}

	/// Stop appending to this group and wait to see where its successor starts.
	fn close(&mut self, end: Option<Timestamp>) -> crate::Result<()> {
		self.cut_estimate(end);
		self.plan.open = false;
		self.seal();
		Ok(())
	}

	/// Take no more fragments into the open group, which is whole.
	fn seal(&mut self) {
		self.group = match std::mem::take(&mut self.group) {
			Group::Open { group, end } => Group::Closed { group, end },
			group => group,
		};
	}

	/// A rejoin can leave a partial group, so only an earlier cut can attest it was whole.
	fn rejoin(&mut self) -> crate::Result<()> {
		self.cut_estimate(None);
		self.plan.open = false;
		self.group = match std::mem::take(&mut self.group) {
			Group::Open { group, .. } => {
				#[expect(deprecated, reason = "a group cut short by a rejoin has no known end")]
				group.finish()?;
				Group::Empty
			}
			group => group,
		};
		Ok(())
	}

	fn cut_estimate(&mut self, end: Option<Timestamp>) {
		self.estimator.cut(end);
		self.report();
	}

	fn abort_writing(&mut self) {
		self.group = match std::mem::take(&mut self.group) {
			Group::Writing { frame, .. } => {
				frame.abort();
				Group::Empty
			}
			group => group,
		};
	}

	/// Close the open group and finish the track, or give up the open group when that fails.
	fn finish(mut self) -> crate::Result<Option<crate::catalog::Kept>> {
		self.abort_writing();
		let result: crate::Result<()> = (|| {
			self.cut_estimate(None);
			match std::mem::take(&mut self.group) {
				Group::Open { group, end } | Group::Closed { group, end } => {
					finish_group(group, end, None)?;
				}
				Group::Empty | Group::Lost => {}
				Group::Writing { .. } => unreachable!("aborted incomplete fragment"),
			}
			// The importer keeps its own clone, whose appends the end refuses.
			drop(self.track.clone().finish()?);
			Ok(())
		})();
		if let Err(err) = result {
			self.give_up();
			return Err(err);
		}
		// A track that ended before measuring declares what it saw, and no longer holds the join
		// interval back.
		if let Some(mut member) = self.member.take() {
			member.finish(self.estimator.partial_interval());
		}
		if let Some(rendition) = &mut self.rendition {
			rendition.measure(&self.estimator, true);
		}
		// The importer may be kept around, but its media stops holding the other tracks back.
		self.estimator.discontinuity();
		let Some(rendition) = self.rendition.take() else {
			return Ok(None);
		};
		let Some(rendition) = rendition.finish(self.reach.span(), &self.track)? else {
			return Ok(None);
		};
		Ok(Some(crate::catalog::Kept {
			_rendition: Some(Box::new(rendition)),
			_track: self.track,
		}))
	}

	/// Give up the track's open group after a failure; the track drops unfinished with the importer.
	fn give_up(&mut self) {
		match std::mem::take(&mut self.group) {
			// A group closed by a cut is whole even if its successor never opens.
			Group::Closed { group, end } => {
				let _ = finish_group(group, end, None);
			}
			Group::Open { group, .. } => drop(group),
			Group::Writing { frame, .. } => frame.abort(),
			Group::Empty | Group::Lost => {}
		}
	}
}

/// Forward a call to whichever unwrapped producer a track writes.
macro_rules! media {
	($output:expr, $producer:ident => $body:expr, $passthrough:pat => $other:expr) => {
		match $output {
			Output::Video($producer) => $body,
			Output::Audio($producer) => $body,
			Output::Passthrough($passthrough) => $other,
		}
	};
}

/// One sample of a fragment, resolved against the track's defaults.
struct Sample {
	/// Decode time, in media ticks.
	dts: u64,
	/// Composition time, in media ticks.
	pts: u64,
	/// Presentation time once the edit list applies, at the track's scale.
	timestamp: Timestamp,
	duration: Option<u32>,
	flags: u32,
	sync: bool,
	/// The sample's bytes within the `mdat` payload.
	range: std::ops::Range<usize>,
}

impl Sample {
	/// The decode time once the edit list applies, when it differs from the presentation time.
	///
	/// An edit list usually starts presentation at the first sample, so the samples decoding before
	/// it decode at its time instead: decode times stay in order and never pass a presentation time.
	fn decode(&self) -> Option<Timestamp> {
		let scale = self.timestamp.scale()?;
		let value = match self.pts.checked_sub(self.dts) {
			Some(0) => return None,
			Some(offset) => self.timestamp.value().saturating_sub(offset),
			None => self.timestamp.value().checked_add(self.dts - self.pts)?,
		};
		Timestamp::new(value, scale).ok()
	}
}

/// The samples one `traf` places in its `mdat`.
struct Run {
	samples: Vec<Sample>,
	/// The earliest presentation time, which a passthrough fragment is stamped with.
	earliest: Timestamp,
	/// The latest presentation time of any sample.
	latest: Timestamp,
	/// The furthest presentation end any sample reaches.
	end: Timestamp,
	/// The edit list dropped some of the fragment's samples.
	dropped: bool,
}

impl Run {
	/// How late the fragment's earliest sample is, having waited for every other to be muxed: the
	/// media it spans. `None` for a lone sample, which waited for nothing.
	fn jitter(&self) -> Result<Option<Duration>> {
		if self.samples.len() < 2 {
			return Ok(None);
		}
		let span: Duration = self.end.checked_sub(self.earliest)?.try_into()?;
		Ok((!span.is_zero()).then_some(span))
	}

	/// Whether the final sample says how long it lasts, which makes `end` more than an estimate.
	fn exact(&self) -> bool {
		self.samples.last().is_some_and(|sample| sample.duration.is_some())
	}

	/// After both trims, use the same durations for the written trun and the content end.
	fn normalize(&mut self, scale: moq_net::Timescale, cadence: Option<Timestamp>) -> Result<Option<Timestamp>> {
		// The resolver requires every duration before the final sample, so the source reach
		// is exact when that sample has a duration too.
		let exact = self.exact();
		if !self.dropped {
			return Ok(exact.then_some(self.end));
		}
		let mut samples = self.samples.iter_mut().peekable();
		self.end = self.latest;
		while let Some(sample) = samples.next() {
			if let Some(next) = samples.peek() {
				let gap = next.dts.checked_sub(sample.dts).ok_or(Error::PtsOverflow)?;
				sample.duration = Some(u32::try_from(gap).map_err(|_| Error::PtsOverflow)?);
			}
			let duration = sample
				.duration
				.map(|ticks| Timestamp::new(ticks as u64, scale))
				.transpose()?;
			let reach = match duration.or(cadence) {
				Some(duration) => sample.timestamp.checked_add(duration)?,
				None => sample.timestamp,
			};
			self.end = crate::container::later(self.end, reach);
		}
		Ok(exact.then_some(self.end))
	}
}

impl<E: crate::catalog::hang::CatalogExt> Import<E> {
	/// Create a new fMP4 importer that will write to the given broadcast.
	///
	/// The broadcast will be populated with tracks as they're discovered in the fMP4 file.
	pub fn new(broadcast: moq_net::broadcast::Producer, reserved: crate::catalog::Reserved<E>) -> Self {
		Self {
			catalog: reserved.producer(),
			timebase: reserved.producer().timebase(),
			initial_reservation: Some(reserved),
			select: None,
			audio_lang: None,
			audio_label: None,
			audio_preference: 0,
			jitter: None,
			cmaf: false,
			tracks: HashMap::default(),
			text: HashMap::default(),
			skipped: HashSet::default(),
			moov: None,
			moof: None,
			moof_span: 0,
			broadcast,
			buffer: BytesMut::new(),
			body: None,
			input: crate::container::Input::Open,
			pending_cut: false,
			segment: 0,
			join: crate::container::Join::default(),
			dropped_metadata: 0,
			deferred: Deferred::default(),
		}
	}

	/// Return the number of metadata units discarded by this importer.
	#[cfg(test)]
	pub(crate) fn dropped_metadata(&self) -> u64 {
		self.dropped_metadata
	}

	/// Declare that the next fragment starts a new segment, for callers that know the source's
	/// segmentation out of band (e.g. an HLS import following its playlist).
	///
	/// A `styp` atom (a CMAF segment on disk) does this on its own, so an importer reading a
	/// segmented file needs no help. Each track's HLS records then start a segment where that track
	/// opens its group for the new segment, following the source's segmentation instead of the
	/// minimum-duration pacing.
	///
	/// This is where audio groups are drawn too: audio rolls its group at a segment boundary, so
	/// it follows the same segmentation as video. A passthrough video track rolls there as well,
	/// while an unwrapped one opens a group at each sync sample.
	pub fn cut(&mut self) -> Result<()> {
		self.input.check()?;
		self.pending_cut = true;
		Ok(())
	}

	/// Shift this input's timestamps through `timebase`, a timestamp base of the catalog `reserved`
	/// belongs to, instead of a fresh one: importers of one source share its offset.
	///
	/// Set it before the first [`decode`](Self::decode), which may anchor the timebase.
	pub fn with_timebase(mut self, timebase: crate::catalog::Timebase<E>) -> Self {
		self.timebase = timebase;
		self
	}

	/// Restrict which track roles are published.
	///
	/// fMP4 import selects whole roles: a [`select::Broadcast`](crate::select::Broadcast)
	/// that doesn't select video drops every video track, and likewise for audio. The
	/// rendition-level narrowing inside a [`select::Video`](crate::select::Video) /
	/// [`select::Audio`](crate::select::Audio) (by name or codec) is a consume-side
	/// concern and is ignored here. Without this, every supported track is imported.
	pub fn with_select(mut self, select: crate::select::Broadcast) -> Self {
		self.select = Some(select);
		self
	}

	/// BCP-47 language for every audio track. When set, overrides any container metadata.
	/// Blank values are ignored.
	pub fn with_audio_lang(mut self, lang: impl Into<String>) -> Self {
		let lang = lang.into();
		if !lang.trim().is_empty() {
			self.audio_lang = Some(lang);
		}
		self
	}

	/// Display label for every audio track. When set, overrides any container metadata.
	/// Blank values are ignored.
	pub fn with_audio_label(mut self, label: impl Into<String>) -> Self {
		let label = label.into();
		if !label.trim().is_empty() {
			self.audio_label = Some(label);
		}
		self
	}

	/// Preference for every imported audio track. HLS uses this to promote DEFAULT=YES.
	pub fn with_audio_preference(mut self, preference: i32) -> Self {
		self.audio_preference = preference;
		self
	}

	/// Declare at least `jitter` on every track, for a source handed over in larger
	/// batches than its fragments say, such as HLS segments read whole. A first fragment that spans
	/// longer still raises it.
	pub fn with_jitter(mut self, jitter: Duration) -> Self {
		self.jitter = Some(jitter).filter(|jitter| !jitter.is_zero());
		self
	}

	/// Republish each fragment whole as one [`Cmaf`](Container::Cmaf) frame instead of
	/// unwrapping it into one [`Legacy`](Container::Legacy) frame per sample.
	///
	/// Keeps the source's exact `trun` timing (sample durations, composition offsets) at the cost
	/// of every consumer parsing ISO BMFF. Text tracks are reconstructed as timed text either way.
	pub fn with_cmaf(mut self, cmaf: bool) -> Self {
		self.cmaf = cmaf;
		self
	}

	/// Whether `kind` is selected for import (every role when unset).
	fn selects(&self, kind: &Kind) -> bool {
		match (&self.select, kind) {
			(None, _) => true,
			(Some(select), Kind::Video) => select.has_video(),
			(Some(select), Kind::Audio) => select.has_audio(),
		}
	}

	/// Decode a buffer of bytes.
	///
	/// Samples must be nonempty, have forwards per-track byte ranges, and use moof-relative
	/// offsets; absolute `base_data_offset` addressing is unsupported. With ffmpeg, use
	/// `default_base_moof`. Forward gaps and interleaved tracks are supported.
	///
	/// Media samples stream into their frames as bytes arrive. What must be held whole is
	/// bounded: a `moov` or `moof` body larger than 2 MiB, or a text sample larger than the
	/// transport's 32 MiB frame bound, is
	/// refused before it is held. A fragment's final text sample with no duration is held until
	/// its track's next fragment ends it, so it is refused above 128 KiB. An unwrapped AV1 sync
	/// sample holds back at most its first 64 KiB to find where its sequence header goes; one whose
	/// leading OBUs run longer publishes as it came. A `moof` declaring more than 131,072 samples, or more than its
	/// size accepts, is refused before they are planned, and a `moov` declaring more than 256
	/// tracks before any is created.
	///
	/// A decode error is terminal: later decodes, cuts, rejoins and discontinuities return the same
	/// error without reading input or changing the tracks.
	/// The refusing call may leave bytes unread, so even box-aligned callers must replace the
	/// importer to resume. [`finish`](Self::finish) returns the error and drops the tracks unfinished.
	pub fn decode(&mut self, data: &[u8]) -> Result<()> {
		self.input.check()?;
		let result = self.drain(data);
		if let Err(err) = &result {
			if let Some(Body::Media(mut mdat)) = self.body.take() {
				mdat.abort(&mut self.tracks);
			}
			self.buffer = BytesMut::new();
			self.moof = None;
			self.deferred = Deferred::default();
			self.input = crate::container::Input::Refused(err.clone());
		}
		result
	}

	fn drain(&mut self, mut data: &[u8]) -> Result<()> {
		loop {
			let Some(body) = self.body.take() else {
				let needed = if self.buffer.len() >= 4 && self.buffer[..4] == [0, 0, 0, 1] {
					16
				} else {
					8
				};
				let count = (needed - self.buffer.len()).min(data.len());
				self.buffer.extend_from_slice(&data[..count]);
				data = &data[count..];
				let Some(header) =
					mp4_atom::Header::decode_maybe(&mut self.buffer.as_ref()).map_err(crate::Error::mp4)?
				else {
					if data.is_empty() {
						return Ok(());
					}
					continue;
				};
				let header_size = self.buffer.len();
				self.buffer.clear();
				if self.moof.is_some() {
					self.moof_span = self
						.moof_span
						.checked_add(header_size)
						.ok_or(Error::InvalidDataOffset)?;
				}
				let body = match header.kind.as_ref() {
					b"moov" | b"moof" => self.begin_metadata(header.kind, header.size, header_size),
					b"mdat" => self.begin_mdat(header.size).map(Body::Media),
					kind => {
						if kind == b"styp" {
							self.pending_cut = true;
						}
						if kind == b"emsg" {
							self.dropped_metadata += 1;
							if self.dropped_metadata == 1 {
								tracing::warn!(count = self.dropped_metadata, "discarding fMP4 emsg metadata");
							}
						}
						Ok(Body::Skip(header.size))
					}
				};
				self.body = Some(body?);
				continue;
			};
			match body {
				Body::Skip(mut remaining) => {
					let count = remaining.unwrap_or(data.len()).min(data.len());
					data = &data[count..];
					if self.moof.is_some() {
						self.moof_span = self.moof_span.checked_add(count).ok_or(Error::InvalidDataOffset)?;
					}
					if let Some(remaining) = &mut remaining {
						*remaining -= count;
					}
					if remaining != Some(0) {
						self.body = Some(Body::Skip(remaining));
					}
				}
				Body::Metadata {
					kind,
					mut remaining,
					header_size,
				} => {
					let count = remaining.min(data.len());
					self.buffer.extend_from_slice(&data[..count]);
					data = &data[count..];
					remaining -= count;
					if remaining == 0 {
						let body = std::mem::take(&mut self.buffer).freeze();
						self.end_metadata(kind, body, header_size)?;
					} else {
						self.body = Some(Body::Metadata {
							kind,
							remaining,
							header_size,
						});
					}
				}
				Body::Media(mut mdat) => {
					let count = mdat.remaining.unwrap_or(data.len()).min(data.len());
					let written = self.write_mdat(&mut mdat, &data[..count]);
					data = &data[count..];
					if let Some(remaining) = &mut mdat.remaining {
						*remaining -= count;
					}
					if let Err(err) = written {
						mdat.abort(&mut self.tracks);
						return Err(err);
					}
					let published = mdat.chunks.is_empty();
					if mdat.remaining != Some(0) {
						self.body = Some(Body::Media(mdat));
					}
					if published {
						self.settle()?;
					}
				}
			}
			if data.is_empty() {
				return Ok(());
			}
		}
	}

	// Start holding a moov or moof body, refusing one too large to hold before buffering any of it.
	fn begin_metadata(&mut self, kind: mp4_atom::FourCC, size: Option<usize>, header_size: usize) -> Result<Body> {
		if kind == Moov::KIND && self.moov.is_some() {
			return Err(Error::DuplicateMoov.into());
		}
		if kind == Moof::KIND && self.moof.is_some() {
			return Err(Error::DuplicateMoof.into());
		}
		let size = size.ok_or(mp4_atom::Error::InvalidSize).map_err(crate::Error::mp4)?;
		if size > super::MAX_METADATA_BYTES {
			return Err(Error::MetadataTooLarge {
				kind: kind.to_string(),
				size,
			}
			.into());
		}
		Ok(Body::Metadata {
			kind,
			remaining: size,
			header_size,
		})
	}

	// Parse a held moov or moof body once its last byte has arrived.
	fn end_metadata(&mut self, kind: mp4_atom::FourCC, body: Bytes, header_size: usize) -> Result<()> {
		super::metadata::body(kind, &body)?;
		if kind == Moov::KIND {
			return self.init(Moov::decode_body(&mut body.as_ref()).map_err(crate::Error::mp4)?);
		}
		if self.moof.is_some() {
			return Err(Error::DuplicateMoof.into());
		}
		let moof = Moof::decode_body(&mut body.as_ref()).map_err(crate::Error::mp4)?;
		self.moof = Some(moof);
		self.moof_span = header_size.checked_add(body.len()).ok_or(Error::InvalidDataOffset)?;
		Ok(())
	}

	fn init(&mut self, moov: Moov) -> Result<()> {
		// A second moov would re-declare a track set the catalog already advertises.
		if self.moov.is_some() {
			return Err(Error::DuplicateMoov.into());
		}
		if moov.trak.len() > super::MAX_TRACKS {
			return Err(Error::TooManyTracks(moov.trak.len()).into());
		}
		// Only `finish()` releases the reservation before a moov, since a fragment needs one.
		let reserved = self.initial_reservation.clone().ok_or(crate::Error::Finished)?;

		// The rotation goes first, so no catalog lists a track without it.
		if self.selects(&Kind::Video) {
			let video = moov.trak.iter().filter(|trak| trak.mdia.hdlr.handler == b"vide".into());
			Shared::from_traks(video)?.publish(&mut self.catalog)?;
		}

		for trak in &moov.trak {
			let track_id = trak.tkhd.track_id;
			let handler = &trak.mdia.hdlr.handler;

			if matches!(handler.as_ref(), b"sbtl" | b"subt" | b"text") {
				if self.init_text(trak, &moov, &reserved)? {
					continue;
				}
				tracing::warn!(track_id, handler = %handler, "unsupported fMP4 subtitle encoding, skipping");
				self.skipped.insert(track_id);
				continue;
			}

			let kind = Kind::from_handler(*handler)?;

			// Drop tracks whose role isn't selected before minting or publishing them; their
			// moof fragments are ignored in `extract`.
			if !self.selects(&kind) {
				self.skipped.insert(track_id);
				continue;
			}

			let timescale = moq_net::Timescale::new(trak.mdia.mdhd.timescale as u64)?;
			let edit = Edit::new(trak, moov.mvhd.timescale)?;
			let output = match self.cmaf {
				true => Output::Passthrough(Box::new(
					self.init_passthrough(trak, &moov, &reserved, kind, timescale)?,
				)),
				false => self.init_unwrap(trak, &moov, &reserved, kind)?,
			};

			let captions = match kind {
				Kind::Video => Captioned::new(trak, &self.catalog),
				_ => None,
			};
			// A passthrough fragment keeps its init segment's av1C, which the decoder reads.
			let av1 = match (&output, super::config::sample_entry(trak)?) {
				(Output::Video(_), mp4_atom::Codec::Av01(av01)) => Some(super::av1::Av1::new(&av01.av1c.config_obus)),
				_ => None,
			};

			self.tracks.insert(
				track_id,
				Fmp4Track {
					kind,
					defaults: sample::Defaults::from_moov(&moov, track_id),
					timescale,
					edit,
					// Audio samples decode alone, whatever their sync flags say.
					orphaned: kind == Kind::Video,
					last_decode_time: None,
					sample_duration: None,
					segment: None,
					span: None,
					output,
					captions,
					av1,
				},
			);
		}

		// The reservation stays held until the first fragment anchors the clock, unless no track
		// was declared: then no fragment ever will.
		if self.tracks.is_empty() && self.text.is_empty() {
			self.initial_reservation = None;
		}

		self.moov = Some(moov);

		Ok(())
	}

	fn init_passthrough(
		&mut self,
		trak: &Trak,
		moov: &Moov,
		reserved: &crate::catalog::Reserved<E>,
		kind: Kind,
		timescale: moq_net::Timescale,
	) -> Result<Passthrough<E>> {
		// Declare the track at the fMP4's native timescale, which the moq-hang draft requires
		// of a CMAF track: frame timestamps are emitted at this same scale (see `extract`), so
		// each one carries its fragment's earliest presentation time exactly.
		let track = self.broadcast.unique_track(
			".m4s",
			self.catalog.track_info(kind.priority()).with_timescale(timescale),
		);

		// Join the broadcast's join interval, measured: an fMP4 declares no GOP.
		let member = Some(self.catalog.join(None));

		// Only what the descriptor declares (a bitrate) reaches the catalog.
		let rendition = match kind {
			Kind::Video => {
				let config = self.init_video(trak, moov)?;
				let mut rendition = reserved.init(track.name())?;
				rendition.set(config)?;
				Rendition::Video(rendition)
			}
			Kind::Audio => {
				let config = self.init_audio(trak, moov)?;
				let mut rendition = reserved.init(track.name())?;
				rendition.set(config)?;
				Rendition::Audio(rendition)
			}
		};

		Ok(Passthrough {
			reach: Default::default(),
			sent: self.catalog.counters(track.name()),
			rendition: Some(rendition),
			track,
			group: Group::Empty,
			plan: Plan::default(),
			member,
			estimator: self.catalog.estimator(),
			claim: crate::catalog::Claim::new(self.catalog.bandwidth()),
		})
	}

	fn init_unwrap(
		&mut self,
		trak: &Trak,
		moov: &Moov,
		reserved: &crate::catalog::Reserved<E>,
		kind: Kind,
	) -> Result<Output<E>> {
		// Legacy frames carry microseconds, which the track's default timescale already is.
		let (suffix, wire_kind) = match kind {
			Kind::Video => (".mp4-v", crate::container::Kind::Video),
			Kind::Audio => (".mp4-a", crate::container::Kind::Audio),
		};
		let track = self
			.broadcast
			.unique_track(suffix, self.catalog.track_info(kind.priority()));
		let wire = crate::catalog::hang::Wire::new(&Container::Legacy, wire_kind)?;
		Ok(match kind {
			Kind::Video => Output::Video(reserved.video(track, wire, self.init_video(trak, moov)?)?),
			Kind::Audio => Output::Audio(reserved.audio(track, wire, self.init_audio(trak, moov)?)?),
		})
	}

	fn init_text(&mut self, trak: &Trak, moov: &Moov, reserved: &crate::catalog::Reserved<E>) -> Result<bool> {
		let (format, mut config) = match trak.mdia.minf.stbl.stsd.codecs.as_slice() {
			[mp4_atom::Codec::Wvtt(codec)] => {
				if codec.plaintext.data_reference_index != 1 {
					return Err(Error::InvalidSubtitle("external subtitle data reference").into());
				}
				let header = crate::container::text::header(&codec.config.config).map_err(Error::InvalidSubtitle)?;
				let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt);
				config.role = crate::container::text::role(&header);
				(super::text::Format::Vtt { header }, config)
			}
			[mp4_atom::Codec::Unknown(kind, body)] if kind.as_ref() == b"stpp" && super::text::stpp(body)? => (
				super::text::Format::Ttml,
				hang::catalog::TextConfig::new(hang::catalog::TextFormat::Ttml),
			),
			_ => return Ok(false),
		};
		let edit = Edit::new(trak, moov.mvhd.timescale)?;
		config.lang = super::config::lang(trak);
		// The picker label is the HandlerBox name; `vlab` is an opaque source identifier.
		config.label = (!trak.mdia.hdlr.name.is_empty()).then(|| trak.mdia.hdlr.name.clone());
		config.jitter = config.jitter.max(self.jitter);
		let wire = crate::catalog::hang::Wire::new(&config.container, crate::container::Kind::Data)?;
		let track = self
			.broadcast
			.unique_track(".mp4-t", self.catalog.track_info(hang::catalog::PRIORITY.text));
		let producer = reserved.text(track, wire, config)?;
		self.text.insert(
			trak.tkhd.track_id,
			super::text::Track {
				producer,
				format,
				defaults: sample::Defaults::from_moov(moov, trak.tkhd.track_id),
				timescale: moq_net::Timescale::new(trak.mdia.mdhd.timescale as u64)?,
				edit,
				end_decode_time: None,
				published_end: None,
				discontinuity: false,
				held: None,
				ended: None,
				fragment_earliest: None,
			},
		);
		Ok(true)
	}

	/// The container a rendition advertises: unwrapped samples are Legacy frames, while a
	/// passthrough track carries its own single-track init segment.
	fn container(&self, trak: &Trak, moov: &Moov) -> Result<Container> {
		if !self.cmaf {
			return Ok(Container::Legacy);
		}

		// Build a single-track init segment (ftyp+moov) for this track.
		{
			let ftyp = mp4_atom::Ftyp {
				major_brand: b"isom".into(),
				minor_version: 0x200,
				compatible_brands: vec![b"isom".into(), b"iso6".into(), b"mp41".into()],
			};

			// Build a moov with just this single track and matching mvex/trex.
			let track_id = trak.tkhd.track_id;
			let trex = moov
				.mvex
				.as_ref()
				.and_then(|mvex| mvex.trex.iter().find(|trex| trex.track_id == track_id))
				.cloned()
				.unwrap_or(mp4_atom::Trex {
					track_id,
					default_sample_description_index: 1,
					..Default::default()
				});

			// The importer applies the edit list to every frame timestamp, so a consumer applying it
			// again would shift the track twice.
			let mut trak = trak.clone();
			trak.edts = None;

			let single_moov = Moov {
				mvhd: moov.mvhd.clone(),
				trak: vec![trak],
				mvex: Some(mp4_atom::Mvex {
					mehd: None,
					trex: vec![trex],
				}),
				ainf: None,
				meta: None,
				udta: None,
			};

			let mut buf = Vec::new();
			ftyp.encode(&mut buf).map_err(crate::Error::mp4)?;
			single_moov.encode(&mut buf).map_err(crate::Error::mp4)?;

			Ok(Container::Cmaf { init: buf.into() })
		}
	}

	fn init_video(&mut self, trak: &Trak, moov: &Moov) -> Result<VideoConfig> {
		let container = self.container(trak, moov)?;
		let mut config = super::config::video(super::config::sample_entry(trak)?, container)?;
		config.jitter = config.jitter.max(self.jitter);
		Ok(config)
	}

	fn init_audio(&mut self, trak: &Trak, moov: &Moov) -> Result<AudioConfig> {
		let container = self.container(trak, moov)?;
		let mut config = super::config::audio(trak, container)?;
		config.lang = self.audio_lang.clone().or(config.lang);
		config.label = self.audio_label.clone().or(config.label);
		config.preference = self.audio_preference;
		config.jitter = config.jitter.max(self.jitter);
		Ok(config)
	}

	/// Whether the fragments in `moof` open a new segment, and so roll a group on every track.
	///
	/// A segment is the unit a group carries, which is what lets audio (whose samples are all
	/// independently decodable, so it has no boundary of its own) follow the same segmentation as
	/// video instead of opening a group per fragment.
	///
	/// The scan is bounded across the whole moof: `end_metadata` refuses a moof declaring more than
	/// [`MAX_FRAGMENT_SAMPLES`](super::MAX_FRAGMENT_SAMPLES) samples before it becomes `self.moof`,
	/// so forged field-less runs of billions of samples, however many trafs repeat them, aren't
	/// walked here. `mdat_len` tightens that to one sample per mdat byte when the mdat declares its
	/// size; a size-0 (to end of file) mdat passes `usize::MAX`.
	fn starts_segment(&self, moof: &Moof, has_video: bool, mdat_len: usize) -> bool {
		if self.pending_cut {
			return true;
		}

		if !has_video {
			// Audio-only: a segment rolls once it carries a join (see `settle`), never per fragment,
			// which with ffmpeg's `-frag_duration` is a group per packet.
			return false;
		}

		// A video keyframe starts a segment, but only once the current segment already has its
		// video group open. Otherwise this IS that segment's opening fragment, arriving after a
		// `styp` or a `cut()` that already declared the boundary, and bumping a second time would
		// strand video a segment ahead of the audio that rolled on the declaration.
		if !self.video_rolled() {
			return false;
		}

		let mut budget = mdat_len;
		moof.traf.iter().any(|traf| {
			let Some(track) = self.tracks.get(&traf.tfhd.track_id) else {
				return false;
			};
			track.kind == Kind::Video
				&& traf
					.trun
					.iter()
					.flat_map(|trun| trun.samples.iter())
					.take_while(|_| {
						let more = budget > 0;
						budget = budget.saturating_sub(1);
						more
					})
					.any(|entry| track.defaults.resolve(&traf.tfhd, &entry).is_sync())
		})
	}

	/// Whether every video track has already opened its group for the current segment.
	fn video_rolled(&self) -> bool {
		self.tracks
			.values()
			.filter(|track| track.kind == Kind::Video)
			.all(|track| track.segment == Some(self.segment))
	}

	// Publish the samples an mdat carries for each traf of the preceding moof.
	fn begin_mdat(&mut self, len: Option<usize>) -> Result<Mdat> {
		let moof = self.moof.take().ok_or(Error::NoMoof)?;
		if self.moov.is_none() {
			return Err(Error::NoMoov.into());
		}
		// Resolve the segment boundary BEFORE the per-track loop. A moof can carry both an audio
		// and a video traf, and whichever comes first must see the same answer, or the other rolls
		// a fragment late and the two tracks stop agreeing on where segments fall.
		let has_video = self.tracks.values().any(|t| t.kind == Kind::Video);
		if self.starts_segment(&moof, has_video, len.unwrap_or(usize::MAX)) {
			self.segment += 1;
			self.pending_cut = false;
			self.reset_audio();
		}
		let mut resolver = sample::Resolver::new(self.moof_span, len.unwrap_or(usize::MAX));
		resolver.streaming();
		// `end_metadata` bounded the count, so the plan is sized once instead of growing.
		let samples = moof.traf.iter().map(sample::count).sum::<u64>() as usize;
		let mut mdat = Mdat {
			remaining: len,
			position: 0,
			tracks: Vec::new(),
			text: Vec::new(),
			staged: BytesMut::new(),
			chunks: std::collections::VecDeque::with_capacity(samples),
		};
		// Validate every track before opening any payload writer. Otherwise a later traf's
		// backwards run or reused bytes could fail after earlier tracks published data.
		let mut anchored = false;
		for traf in &moof.traf {
			let id = traf.tfhd.track_id;
			if let Some(track) = self.text.get_mut(&id) {
				let samples = track.prepare(traf, &mut resolver, &mut self.timebase)?;
				mdat.text.reserve(samples.len());
				for sample in samples {
					mdat.chunks.push_back(Chunk {
						range: sample.range.clone(),
						output: ChunkOutput::Text(mdat.text.len()),
					});
					mdat.text.push((id, sample));
				}
				anchored = true;
				continue;
			}
			let track = match self.tracks.get_mut(&id) {
				Some(track) => track,
				None if self.skipped.contains(&id) => continue,
				None => return Err(Error::UnknownTrack(id).into()),
			};
			// A fragment wholly before the edit or the first sync sample publishes nothing.
			let Some(mut run) = track.run(traf, &mut resolver)? else {
				continue;
			};
			// The moov declared every track, so any track's anchored fragment releases the catalog.
			let offset = self.timebase.anchor(run.earliest)?;
			anchored = true;
			if !has_video {
				let start = offset.apply(run.earliest)?;
				let end = offset.apply(run.end)?;
				track.span = Some(match track.span {
					Some((start, reached)) => (start, crate::container::later(reached, end)),
					None => (start, end),
				});
			}
			let placement = Placement {
				offset,
				new_segment: track.segment != Some(self.segment),
			};
			let fragment = match &mut track.output {
				Output::Passthrough(output) => {
					// A sync-led fragment at a new segment rolls the segment whether it opens a group,
					// continues one, or is dropped, as an unwrapped track's keyframe does, so the next
					// keyframe moof starts a segment and audio rolls with it.
					let leads = match run.samples.first() {
						Some(first) => placement.new_segment && placement.keyframe(track.kind, first),
						None => false,
					};
					let land = output.plan(&mut run, placement, track.kind)?;
					// A group the plan opened belongs to the segment, so a later run of this track in
					// the same moof continues it.
					if leads || matches!(land, Some(Land::Opens)) {
						track.segment = Some(self.segment);
					}
					match land {
						Some(land) => {
							let end = run.normalize(track.timescale, track.sample_duration)?;
							let end = end.map(|end| placement.offset.apply(end)).transpose()?;
							let prefix = fragment(traf, &moof, &run, &track.defaults)?;
							Some(PendingFragment { prefix, land, end })
						}
						None => {
							// With no group open, video waits for a sync sample past what was published.
							if !output.plan.open && track.kind == Kind::Video {
								track.orphaned = true;
							}
							continue;
						}
					}
				}
				_ => None,
			};
			let index = mdat.tracks.len();
			for (sample, value) in run.samples.iter().enumerate() {
				mdat.chunks.push_back(Chunk {
					range: value.range.clone(),
					output: ChunkOutput::Media { track: index, sample },
				});
			}
			let size = fragment.as_ref().map_or(0, |fragment| fragment.prefix.len())
				+ run.samples.iter().map(|sample| sample.range.len()).sum::<usize>();
			mdat.tracks.push(PendingTrack {
				size,
				id,
				run,
				placement,
				fragment,
				lead: BytesMut::new(),
				writer: None,
			});
		}
		// Once all trafs validate, flush held cues and start one span per track for the whole moof.
		for track in self.text.values_mut() {
			track.begin_fragment()?;
		}
		mdat.chunks
			.make_contiguous()
			.sort_unstable_by_key(|chunk| chunk.range.start);
		for pending in &mdat.tracks {
			let Some(jitter) = pending.run.jitter()? else {
				continue;
			};
			let track = self.tracks.get_mut(&pending.id).expect("planned media track");
			media!(&mut track.output, producer => producer.reorder(jitter), output => output.estimator.burst(jitter));
			// The catalog is static: only the fragment it waited for declares the source's cadence.
			if self.initial_reservation.is_some() {
				media!(&mut track.output, producer => producer.raise_jitter(jitter)?, output => output.rendition.as_mut().expect("published passthrough rendition").raise_jitter(jitter)?);
			}
		}
		if anchored {
			self.initial_reservation = None;
		}
		Ok(mdat)
	}

	fn write_mdat(&mut self, mdat: &mut Mdat, mut data: &[u8]) -> Result<()> {
		while !data.is_empty() {
			let Some(chunk) = mdat.chunks.front_mut() else {
				mdat.position = mdat.position.checked_add(data.len()).ok_or(Error::InvalidDataOffset)?;
				return Ok(());
			};
			if mdat.position < chunk.range.start {
				let skip = (chunk.range.start - mdat.position).min(data.len());
				mdat.position += skip;
				data = &data[skip..];
				continue;
			}
			let count = (chunk.range.end - mdat.position).min(data.len());
			let complete = mdat.position + count == chunk.range.end;
			match &mut chunk.output {
				ChunkOutput::Text(index) => {
					mdat.staged.extend_from_slice(&data[..count]);
					if complete {
						let (id, sample) = &mdat.text[*index];
						let staged = std::mem::take(&mut mdat.staged);
						self.text
							.get_mut(id)
							.expect("planned text track")
							.write(sample, &staged)?;
					}
				}
				ChunkOutput::Media {
					track: index,
					sample: sample_index,
				} => {
					let pending = &mut mdat.tracks[*index];
					let track = self.tracks.get_mut(&pending.id).expect("planned media track");
					let last = *sample_index + 1 == pending.run.samples.len();
					match &mut track.output {
						Output::Passthrough(output) => {
							if let Some(fragment) = pending.fragment.take() {
								output.start(fragment, pending)?;
							}
							output.write(&data[..count])?;
							if complete && last {
								output.complete(pending, track.kind)?;
							}
						}
						output => {
							let mut bytes = &data[..count];
							if pending.writer.is_none() {
								let sample = &pending.run.samples[*sample_index];
								let staged = match &mut track.av1 {
									Some(av1) if sample.sync => {
										av1.stage(&mut pending.lead, &mut bytes, sample.range.len())
									}
									_ => Some(super::av1::Staged {
										lead: Bytes::new(),
										header: None,
									}),
								};
								// An AV1 sync sample opens once its leading OBUs have arrived.
								if let Some(staged) = staged {
									open_staged(
										output,
										&mut track.segment,
										track.timescale,
										pending,
										*sample_index,
										self.segment,
										&staged,
									)?;
								}
							}
							if let Some(writer) = &mut pending.writer {
								writer.write(bytes)?;
							}
							if complete {
								media!(output, producer => {
									producer.commit(pending.writer.take().expect("opened writer"))?;
								}, _ => unreachable!());
							}
						}
					}
					if let Some(captioned) = &mut track.captions {
						captioned.scanner.push(&data[..count]);
						if complete {
							let access = captioned.scanner.finish();
							let sample = &pending.run.samples[*sample_index];
							let offset = pending.placement.offset;
							// The video already placed this sample on the catalog clock.
							if let Ok(pts) = offset.apply(sample.timestamp) {
								// A sample decoding when it presents still has a decode time to wait on; one
								// before the clock's zero leaves only the presentation time.
								let decode = match sample.decode() {
									Some(decode) => offset.apply(decode).ok(),
									None if sample.pts == sample.dts => Some(pts),
									None => None,
								};
								captioned.captions.push(pts, decode, sample.sync, access);
							}
						}
					}
				}
			}
			mdat.position += count;
			data = &data[count..];
			if complete {
				mdat.chunks.pop_front();
				if mdat.chunks.is_empty() {
					mdat.tracks.clear();
				}
			}
		}
		Ok(())
	}
}

// Framing never retains skipped payload; media bytes go straight into the transport's cache.
enum Body {
	Skip(Option<usize>),
	Metadata {
		kind: mp4_atom::FourCC,
		remaining: usize,
		header_size: usize,
	},
	Media(Mdat),
}

struct Mdat {
	remaining: Option<usize>,
	position: usize,
	tracks: Vec<PendingTrack>,
	/// Each planned text sample and the track it belongs to.
	text: Vec<(u32, super::text::Sample)>,
	/// The bytes of the text sample arriving now, which is rewritten once whole.
	staged: BytesMut,
	/// Every planned sample in `mdat` order, kept small since a fragment may plan many.
	chunks: std::collections::VecDeque<Chunk>,
}

impl Mdat {
	/// Give up every frame still being written, and the groups they hold.
	fn abort<E: crate::catalog::hang::CatalogExt>(&mut self, tracks: &mut HashMap<u32, Fmp4Track<E>>) {
		for pending in &mut self.tracks {
			if let Some(sample) = pending.writer.take() {
				sample.abort();
			}
			if let Output::Passthrough(output) = &mut tracks.get_mut(&pending.id).expect("planned media track").output {
				output.abort_writing();
			}
		}
	}
}

struct PendingTrack {
	size: usize,
	id: u32,
	run: Run,
	placement: Placement,
	fragment: Option<PendingFragment>,
	/// The leading bytes of an AV1 sync sample, held until they show where its header goes.
	lead: BytesMut,
	writer: Option<Streamed>,
}

struct PendingFragment {
	prefix: Bytes,
	land: Land,
	end: Option<Timestamp>,
}

struct Chunk {
	range: std::ops::Range<usize>,
	output: ChunkOutput,
}

enum ChunkOutput {
	/// A sample of `Mdat::tracks[track]`.
	Media { track: usize, sample: usize },
	/// The sample at this index of `Mdat::text`.
	Text(usize),
}

/// Where [`Passthrough::plan`] lands a fragment in its track's groups.
#[derive(Clone, Copy)]
enum Land {
	/// In the open group.
	Continues,
	/// In a new group, keyed by its own timestamp.
	Opens,
}

/// Where a fragment lands on its track.
#[derive(Clone, Copy)]
struct Placement {
	/// Shifts the source's timestamps onto the catalog clock.
	offset: crate::catalog::Offset,
	/// The fragment is this track's first in the current segment.
	new_segment: bool,
}

impl Placement {
	/// Video opens only on a sync sample; audio follows the source's segment boundary.
	fn keyframe(self, kind: Kind, sample: &Sample) -> bool {
		match kind {
			Kind::Video => sample.sync,
			Kind::Audio => self.new_segment,
		}
	}
}

impl<E: crate::catalog::hang::CatalogExt> Fmp4Track<E> {
	/// Apply this track's edit list to the resolved samples, or return `None` if none remain.
	fn run(&mut self, traf: &mp4_atom::Traf, resolver: &mut sample::Resolver) -> Result<Option<Run>> {
		let tfdt = traf.tfdt.as_ref().ok_or(Error::MissingTfdt)?;
		let timescale = self.timescale;
		let mut dts = tfdt.base_media_decode_time;

		// Every fragment restates its decode time, so a stale one puts two different samples
		// on the same timestamp, which reads downstream as an undeclared hole.
		if let Some(previous) = self.last_decode_time
			&& dts <= previous
		{
			return Err(Error::NonMonotonicDecodeTime {
				track: traf.tfhd.track_id,
				decode_time: Timestamp::new(dts, timescale)?,
				previous: Timestamp::new(previous, timescale)?,
			}
			.into());
		}

		self.last_decode_time = Some(dts);

		let mut earliest = None;
		let mut latest = None;
		let mut end = None;
		let mut samples = Vec::with_capacity(sample::count(traf) as usize);
		let mut dropped = false;
		for resolved in resolver.resolve(traf, self.defaults)? {
			let sample::Resolved { sample, cts, range } = resolved?;
			let duration = sample.duration;

			// Checked: a negative composition offset must not wrap into a huge u64 PTS.
			let pts = dts.checked_add_signed(cts).ok_or(Error::PtsOverflow)?;
			let duration_ts = duration
				.map(|duration| Timestamp::new(duration as u64, timescale))
				.transpose()?;
			if let Some(duration) = duration_ts {
				self.sample_duration = Some(
					self.sample_duration
						.map_or(duration, |min| crate::container::earlier(min, duration)),
				);
			}

			let presented = self.edit.present(pts)?;
			if sample.is_sync() {
				self.orphaned = presented.is_none();
			}
			if let Some(presented) = presented.filter(|_| !self.orphaned) {
				let timestamp = Timestamp::new(presented, timescale)?;
				let sample_end = match duration_ts.or(self.sample_duration) {
					Some(duration) => timestamp.checked_add(duration)?,
					None => timestamp,
				};
				end = Some(end.map_or(sample_end, |max| crate::container::later(max, sample_end)));
				earliest = Some(earliest.map_or(timestamp, |min| crate::container::earlier(min, timestamp)));
				latest = Some(latest.map_or(timestamp, |max| crate::container::later(max, timestamp)));

				samples.push(Sample {
					dts,
					pts,
					timestamp,
					duration,
					flags: sample.flags,
					sync: sample.is_sync(),
					range,
				});
			} else {
				dropped = true;
			}

			if let Some(duration) = duration {
				dts = dts.checked_add(duration as u64).ok_or(Error::PtsOverflow)?;
			}
		}

		let (Some(earliest), Some(latest), Some(end)) = (earliest, latest, end) else {
			return match dropped {
				true => Ok(None),
				false => Err(Error::MissingTrun.into()),
			};
		};
		Ok(Some(Run {
			samples,
			earliest,
			latest,
			end,
			dropped,
		}))
	}
}

/// Re-encode the header of a standalone per-track fragment addressing only its own bytes.
///
/// The mdat holds `run`'s samples back to back in decode order, whatever separated them in the
/// source (padding, another track's runs), so each rewritten `data_offset` is the sizes before it.
fn fragment(traf: &mp4_atom::Traf, moof: &Moof, run: &Run, defaults: &sample::Defaults) -> Result<Bytes> {
	// Build a per-track moof containing only this traf, and a per-track mdat
	// with only the samples belonging to this track.
	let mut adjusted_moof = Moof {
		mfhd: moof.mfhd.clone(),
		traf: vec![match run.dropped {
			true => kept(traf, run)?,
			false => traf.clone(),
		}],
	};

	// Apply structural (flag-presence) changes BEFORE measuring the encoded
	// size, otherwise the rewritten data_offset values are computed from a
	// stale size and the resulting fragment misaddresses sample data.
	// Ensuring trun.data_offset is Some(...) reserves 4 bytes per trun.
	for traf_mut in &mut adjusted_moof.traf {
		// Strip a zero duration only when its absence does not inherit a known one.
		let inherited = |tfhd: &mp4_atom::Tfhd| defaults.resolve(tfhd, &mp4_atom::TrunEntry::default()).duration;
		if traf_mut.tfhd.default_sample_duration == Some(0) && inherited(&mp4_atom::Tfhd::default()).is_none() {
			traf_mut.tfhd.default_sample_duration = None;
		}
		let unknown_default = inherited(&traf_mut.tfhd).is_none();
		for trun_mut in &mut traf_mut.trun {
			// Reserve the data_offset field; the real value is filled in below.
			trun_mut.data_offset = Some(0);
			// Only explicit entries carry a duration; an inherited run takes the tfhd's, cleared above.
			if unknown_default && let mp4_atom::TrunSamples::Explicit(entries) = &mut trun_mut.samples {
				for entry in entries {
					if entry.duration == Some(0) {
						entry.duration = None;
					}
				}
			}
		}
	}

	let mut moof_buf = Vec::new();
	adjusted_moof.encode(&mut moof_buf).map_err(crate::Error::mp4)?;
	let new_moof_size = moof_buf.len();

	// A payload past 4 GiB takes the 16-byte largesize header.
	let mut mdat = Vec::new();
	mp4_atom::Header {
		kind: (*b"mdat").into(),
		size: Some(run.samples.iter().map(|sample| sample.range.len()).sum()),
	}
	.encode(&mut mdat)
	.map_err(crate::Error::mp4)?;

	// Re-encode moof with corrected per-trun data_offset for the per-track fragment.
	// Each trun's data_offset points to the start of that run's data within the new mdat.
	let mut cumulative_offset = (new_moof_size + mdat.len()) as u64;
	for traf_mut in &mut adjusted_moof.traf {
		for trun_mut in &mut traf_mut.trun {
			trun_mut.data_offset = Some(i32::try_from(cumulative_offset).map_err(|_| Error::InvalidDataOffset)?);

			// Advance past this trun's sample data
			let trun_data_size: u64 = trun_mut
				.samples
				.iter()
				.map(|entry| u64::from(defaults.resolve(&traf_mut.tfhd, &entry).size))
				.sum();
			cumulative_offset += trun_data_size;
		}
	}

	moof_buf.clear();
	adjusted_moof.encode(&mut moof_buf).map_err(crate::Error::mp4)?;
	// Each data_offset was reserved above, so restating them keeps the moof's size.
	debug_assert_eq!(moof_buf.len(), new_moof_size);
	moof_buf.extend_from_slice(&mdat);

	Ok(Bytes::from(moof_buf))
}

/// `traf` restated as one run of `run`'s samples, for a fragment the edit list dropped some of.
///
/// Each sample keeps its decode and composition time: `tfdt` starts at the first kept sample, and
/// each kept sample lasts until the next one decodes. The per-sample tables (`sbgp`,
/// `subs`, sample auxiliary information) would index the wrong samples, and no consumer reads
/// them, so they go.
fn kept(traf: &mp4_atom::Traf, run: &Run) -> Result<mp4_atom::Traf> {
	let mut entries = Vec::with_capacity(run.samples.len());
	for sample in &run.samples {
		let cts = i128::from(sample.pts) - i128::from(sample.dts);
		entries.push(mp4_atom::TrunEntry {
			// An unknown final duration must not pick up a concrete tfhd/trex default.
			duration: Some(sample.duration.unwrap_or(0)),
			size: Some(sample.range.len() as u32),
			flags: Some(sample.flags),
			cts: Some(i64::try_from(cts).map_err(|_| Error::PtsOverflow)?),
		});
	}
	let first = run.samples.first().ok_or(Error::MissingTrun)?;
	Ok(mp4_atom::Traf {
		tfhd: traf.tfhd.clone(),
		tfdt: Some(mp4_atom::Tfdt {
			base_media_decode_time: first.dts,
		}),
		trun: vec![mp4_atom::Trun {
			data_offset: None,
			samples: entries.into(),
		}],
		..Default::default()
	})
}

impl<E: crate::catalog::hang::CatalogExt> Passthrough<E> {
	/// Plan where `run`'s fragment lands, advancing the planned state past it.
	///
	/// Every sample of a group presents after every sample of the groups before it. A fragment
	/// that would start a group at or before the newest sample continues the open group, as
	/// `container::Producer` does for a keyframe, and with none open it is dropped whole. The
	/// samples presenting at or before the groups before the one the fragment lands in, such as
	/// leading pictures after a splice, are dropped from `run`. Dropped samples count as skipped.
	/// Returns `None` when nothing is left to publish.
	fn plan(&mut self, run: &mut Run, placement: Placement, kind: Kind) -> Result<Option<Land>> {
		let plan = &mut self.plan;
		let first = run.samples.first().ok_or(Error::MissingTrun)?;
		// Audio follows segment boundaries; video also waits for a sync first sample so a new
		// group's first fragment can be decoded independently.
		let keyframe = placement.keyframe(kind, first);
		let at = placement.offset.apply(first.timestamp)?;
		let earliest = placement.offset.apply(run.earliest)?;
		let mut opens = !plan.open || (placement.new_segment && keyframe);
		// A keyframe below the latest group's start is a restart whether it would open, continue, or
		// be dropped, refused before anything of it publishes, as an unwrapped track's keyframe is.
		if keyframe
			&& let Some(floor) = plan.start
			&& at < floor
		{
			return Err(crate::container::TimestampRewind { timestamp: at, floor }.into());
		}
		if opens && plan.newest.is_some_and(|newest| at <= newest) {
			if !plan.open {
				tracing::debug!(timestamp = ?at, "dropping a fragment with no group to continue");
				self.sent.skip(run.samples.len() as u64);
				return Ok(None);
			}
			opens = false;
		}

		// A group is keyed by its earliest sample past the newest, which `at` already passes, and
		// the key has to pass the latest group's. A fragment whose key doesn't pass it continues the open
		// group, decided before trimming so that it keeps the samples only the groups before it
		// bound; with none open it is refused.
		let mut key = None;
		if opens {
			let mut first = at;
			for sample in &run.samples {
				let timestamp = placement.offset.apply(sample.timestamp)?;
				if plan.newest.is_none_or(|newest| timestamp > newest) {
					first = crate::container::earlier(first, timestamp);
				}
			}
			let next = crate::start::key(&self.track, first)?;
			match plan.key {
				Some(latest) if next <= latest && plan.open => opens = false,
				Some(latest) if next <= latest => {
					let floor = plan.start.unwrap_or(first);
					return Err(crate::container::TimestampRewind {
						timestamp: first,
						floor,
					}
					.into());
				}
				_ => key = Some(next),
			}
		}

		// A group may not start below the one before it, so a fragment that really opens one with a
		// sample below the latest group's start is a restart. One that continues the open group
		// instead has its samples at or before the ceiling trimmed below.
		if opens
			&& let Some(floor) = plan.start
			&& earliest < floor
		{
			return Err(crate::container::TimestampRewind {
				timestamp: earliest,
				floor,
			}
			.into());
		}

		let ceiling = match opens {
			true => plan.newest,
			false => plan.ceiling,
		};
		{
			let before = run.samples.len();
			let mut kept = Vec::with_capacity(before);
			for sample in std::mem::take(&mut run.samples) {
				let timestamp = placement.offset.apply(sample.timestamp)?;
				if ceiling.is_some_and(|ceiling| timestamp <= ceiling) {
					// A later leading picture of the same sync sample may reference this one.
					plan.tainted |= !sample.sync;
					continue;
				}
				if sample.sync {
					plan.keyframe = Some(timestamp);
					plan.tainted = false;
				} else if plan.tainted && plan.keyframe.is_some_and(|keyframe| timestamp < keyframe) {
					continue;
				}
				kept.push(sample);
			}
			run.samples = kept;
			let dropped = before - run.samples.len();
			if dropped > 0 {
				tracing::debug!(dropped, "dropping samples that present before an earlier group ends");
				self.sent.skip(dropped as u64);
				run.dropped = true;
				let mut timestamps = run.samples.iter().map(|sample| sample.timestamp);
				let Some(first) = timestamps.next() else {
					return Ok(None);
				};
				let (earliest, latest) = timestamps.fold((first, first), |(min, max), timestamp| {
					(
						crate::container::earlier(min, timestamp),
						crate::container::later(max, timestamp),
					)
				});
				run.earliest = earliest;
				run.latest = latest;
			}
		}

		let earliest = placement.offset.apply(run.earliest)?;
		let land = match opens {
			true => {
				plan.key = key;
				Land::Opens
			}
			false => Land::Continues,
		};
		if let Land::Opens = land {
			plan.start = Some(earliest);
			plan.ceiling = plan.newest;
		}
		plan.open = true;
		let latest = placement.offset.apply(run.latest)?;
		plan.newest = Some(
			plan.newest
				.map_or(latest, |newest| crate::container::later(newest, latest)),
		);
		if let Some(rendition) = &mut self.rendition {
			rendition.mark(crate::catalog::Change::Past(latest));
		}
		Ok(Some(land))
	}

	/// Open the fragment's frame where the plan landed it.
	fn start(&mut self, PendingFragment { prefix, land, end }: PendingFragment, pending: &PendingTrack) -> Result<()> {
		// Carry the fragment's earliest presentation time as the frame timestamp, in the
		// track's native timescale and shifted onto the catalog clock. Consumers present the
		// fragment at it; `tfdt` only places the samples relative to each other.
		let timestamp = pending.placement.offset.apply(pending.run.earliest)?;
		let info = moq_net::frame::Info {
			timestamp,
			size: pending.size as u64,
		};
		match land {
			Land::Opens => {
				// A successor's keyframe shows the predecessor is whole, so a failed open below
				// leaves it for the track's abort to finish at its own end.
				self.seal();
				let next = crate::start::key(&self.track, timestamp)?;
				let frame = self.track.append_frame(info)?;
				match std::mem::replace(&mut self.group, Group::Writing { frame, end }) {
					Group::Closed { group, end } => {
						finish_group(group, end, Some(next))?;
					}
					Group::Empty | Group::Lost => {}
					// The resolver keeps a track's samples disjoint and in byte order across its
					// trafs, so its previous fragment completed before this one starts.
					Group::Open { .. } | Group::Writing { .. } => unreachable!("sealed, and fragments write in order"),
				}
				self.estimator.cut(Some(timestamp));
			}
			Land::Continues if matches!(self.group, Group::Lost) => {}
			Land::Continues => {
				if !matches!(self.group, Group::Open { .. }) {
					return Err(Error::NoKeyframe.into());
				}
				let Group::Open { group, end: previous } = std::mem::take(&mut self.group) else {
					unreachable!("checked open group");
				};
				let end = previous.zip(end).map(|(a, b)| crate::container::later(a, b));
				let frame = group.create_frame(info)?;
				self.group = Group::Writing { frame, end };
			}
		}
		self.write(&prefix)
	}

	fn write(&mut self, data: &[u8]) -> Result<()> {
		match &mut self.group {
			// Before the write, so a lost fragment stops buffering bytes nobody can read.
			Group::Writing { frame, .. } if lost(frame) => self.group = Group::Lost,
			Group::Writing { frame, .. } => frame.write(data)?,
			Group::Lost => {}
			_ => unreachable!("opened fragment"),
		}
		Ok(())
	}

	fn complete(&mut self, pending: &PendingTrack, kind: Kind) -> Result<()> {
		let run = &pending.run;
		let timestamp = pending.placement.offset.apply(run.earliest)?;
		let end = pending.placement.offset.apply(run.end)?;

		let written = match std::mem::take(&mut self.group) {
			Group::Writing { frame, .. } if frame.remaining() > 0 => return Err(moq_net::Error::WrongSize.into()),
			// A whole frame is refused only once its group ended under it.
			Group::Writing { frame, end } => frame.finish().ok().map(|group| (group, end)),
			Group::Lost => None,
			_ => unreachable!("opened fragment"),
		};
		let Some((group, exact)) = written else {
			tracing::debug!(?timestamp, "the cache dropped the group being written");
			self.group = Group::Lost;
			self.sent.skip(run.samples.len() as u64);
			return Ok(());
		};
		self.group = Group::Open { group, end: exact };

		// Audio is always independently decodable; video counts the IDRs it carries.
		let keyframes = match kind {
			Kind::Video => run.samples.iter().filter(|sample| sample.sync).count() as u64,
			Kind::Audio => 0,
		};
		let frames = run
			.samples
			.iter()
			.map(|sample| pending.placement.offset.apply(sample.timestamp));
		self.reach.frame(timestamp, None);
		self.reach.frame(pending.placement.offset.apply(run.latest)?, None);
		if run.exact() {
			self.reach.end(end);
		}
		self.estimator
			.batch(timestamp, pending.size, frames.collect::<Result<Vec<_>>>()?);
		let bytes = run.samples.iter().map(|sample| sample.range.len()).sum();
		self.sent.add(run.samples.len() as u64, bytes, keyframes);
		self.estimator.reach(end);
		self.report();
		Ok(())
	}
}

/// Open `pending`'s sample `index`, writing the bytes staging held back and any header it restores,
/// and record that the track has published into `segment`.
fn open_staged<E: crate::catalog::hang::CatalogExt>(
	output: &mut Output<E>,
	published: &mut Option<u64>,
	timescale: moq_net::Timescale,
	pending: &mut PendingTrack,
	index: usize,
	segment: u64,
	staged: &super::av1::Staged,
) -> Result<()> {
	if index == 0 {
		pending.placement.new_segment = *published != Some(segment);
	}
	let (mut writer, opened) = open_sample(output, pending, index, timescale, staged.added())?;
	match &staged.header {
		Some((at, header)) => {
			writer.write(&staged.lead[..*at])?;
			writer.write(header)?;
			writer.write(&staged.lead[*at..])?;
		}
		None => writer.write(&staged.lead)?,
	}
	pending.writer = Some(writer);
	if opened {
		*published = Some(segment);
	}
	Ok(())
}

/// Open one sample's frame without retaining its payload in the importer.
fn open_sample<E: crate::catalog::hang::CatalogExt>(
	output: &mut Output<E>,
	pending: &PendingTrack,
	index: usize,
	timescale: moq_net::Timescale,
	added: usize,
) -> Result<(Streamed, bool)> {
	let kind = if matches!(output, Output::Video(_)) {
		Kind::Video
	} else {
		Kind::Audio
	};
	let run = &pending.run;
	let placement = pending.placement;
	let sample = &run.samples[index];
	media!(output, producer => {
		let keyframe = match kind {
			Kind::Video => sample.sync,
			Kind::Audio => (index == 0 && placement.new_segment) || producer.needs_keyframe(),
		};
		// A decode-order container learns the delay from `decode`; the others need it told.
		if sample.pts > sample.dts {
			producer.reorder(Timestamp::new(sample.pts - sample.dts, timescale)?.try_into()?);
		}
		let timestamp = placement.offset.apply(sample.timestamp)?;
		// Mapped only where read: an edit list can place the first decode time before the
		// clock's zero even though its presentation time maps to it.
		let decode = match producer.decode_order() {
			true => sample.decode().map(|decode| placement.offset.apply(decode)).transpose()?,
			false => None,
		};
		let duration = sample.duration.map(|duration| Timestamp::new(duration as u64, timescale)).transpose()?;
		let frame = crate::container::Frame {
			timestamp,
			decode,
			duration,
			payload: bytes::Bytes::new(),
			keyframe,
		};
		// A restored sequence header lengthens the sample.
		let streamed = producer.open(frame, sample.range.len() + added)?;
		Ok((streamed, keyframe))
	}, _ => unreachable!("passthrough tracks write whole fragments"))
}

impl<E: crate::catalog::hang::CatalogExt> Import<E> {
	/// Finish all tracks, flushing current groups, and return the [`Finished`] import.
	///
	/// Ending inside a `moov` or `moof`, or before a listed sample arrives, returns
	/// [`UnexpectedEof`](mp4_atom::Error::UnexpectedEof). A refused [`decode`](Self::decode)
	/// returns its original error here. Both drop the tracks unfinished, so readers see
	/// complete groups followed by an incomplete end. A text cue that no fragment ended
	/// fails only its own track, which [`Finished::failed`] lists.
	pub fn finish(mut self) -> Result<Finished<E>> {
		self.input.check()?;
		let truncated = match &self.body {
			Some(Body::Media(mdat)) => !mdat.chunks.is_empty(),
			Some(Body::Metadata { .. }) => true,
			// An extended-size header already names its box before the size arrives.
			None => matches!(self.buffer.get(4..8), Some(b"moov" | b"moof")),
			Some(Body::Skip(_)) => false,
		};
		if truncated
			|| self.moof.as_ref().is_some_and(|moof| {
				moof.traf
					.iter()
					.flat_map(|traf| &traf.trun)
					.any(|run| !run.samples.is_empty())
			}) {
			// A sync sample still held to read its AV1 lead opens with the bytes that arrived, as
			// it would have without the hold, so the group before it closes whole. The input's
			// truncation is the error to report either way.
			if let Err(err) = self.open_held() {
				tracing::warn!(%err, "could not open the AV1 sample held when input ended");
			}
			return Err(crate::Error::mp4(mp4_atom::Error::UnexpectedEof));
		}
		self.finish_tracks()
	}

	/// Finish at the last complete media while cooperatively stopping an import.
	///
	/// Complete groups are finished and every track ends cleanly. A group with a frame currently
	/// streaming in `mdat` is aborted because a frame already opened on a live group stream cannot
	/// be retracted, and any text cue still waiting for the next fragment's `tfdt` is discarded so
	/// subtitle tracks finish cleanly. Unlike [`finish`](Self::finish), this intentionally accepts
	/// an incomplete box or unread indexed samples.
	pub fn finish_partial(mut self) -> Result<Finished<E>> {
		self.input.check()?;
		if let Some(Body::Media(mdat)) = &mut self.body {
			mdat.abort(&mut self.tracks);
		}
		self.body = None;
		self.buffer.clear();
		self.moof = None;
		self.moof_span = 0;
		for track in self.text.values_mut() {
			track.rejoin();
		}
		self.finish_tracks()
	}

	fn finish_tracks(mut self) -> Result<Finished<E>> {
		self.buffer = BytesMut::new();
		self.body = None;
		self.deferred = Deferred::default();
		let batch = self.catalog.batch();
		let mut result = Ok(());
		let mut failed = Vec::new();
		let mut hold = None;
		self.text.retain(|_, track| match track.finish() {
			Ok(true) => {
				failed.push(track.producer.name().to_string());
				false
			}
			Ok(false) => {
				crate::Hold::merge(&mut hold, track.take_hold());
				true
			}
			Err(err) => {
				result = std::mem::replace(&mut result, Ok(())).and(Err(err));
				true
			}
		});
		// No frame follows to anchor the clock, so publish the declared track set now.
		self.initial_reservation = None;
		let mut source = crate::catalog::Reach::default();
		for track in self.tracks.values() {
			source.merge(&media!(&track.output, producer => producer.reach(), passthrough => passthrough.reach));
		}
		for track in self.tracks.values_mut() {
			media!(&mut track.output, producer => producer.until(&source), passthrough => passthrough.reach.until(&source));
			if let Some(captioned) = &mut track.captions {
				let reach = media!(&track.output, producer => producer.reach(), passthrough => passthrough.reach);
				let kept = captioned.captions.end(reach.span().end);
				crate::Hold::merge(&mut hold, crate::Hold::new(kept));
			}
		}
		let tracks = std::mem::take(&mut self.tracks);
		for track in tracks.into_values() {
			let finished = match track.output {
				Output::Video(mut producer) => producer.end().map(|()| producer.take_hold()),
				Output::Audio(mut producer) => producer.end().map(|()| producer.take_hold()),
				Output::Passthrough(passthrough) => passthrough.finish().map(|kept| kept.map(crate::Hold::one)),
			};
			match finished {
				Ok(part) => crate::Hold::merge(&mut hold, part),
				Err(err) => result = result.and(Err(err)),
			}
		}
		drop(batch);
		result?;
		Ok(Finished {
			failed,
			hold,
			_marker: std::marker::PhantomData,
		})
	}

	/// Open the sample whose leading bytes staging holds, if input stopped inside one.
	fn open_held(&mut self) -> Result<()> {
		let Some(Body::Media(mdat)) = &mut self.body else {
			return Ok(());
		};
		let Some(Chunk {
			output: ChunkOutput::Media { track: index, sample },
			..
		}) = mdat.chunks.front()
		else {
			return Ok(());
		};
		let (index, sample) = (*index, *sample);
		let pending = &mut mdat.tracks[index];
		if pending.writer.is_some() || pending.lead.is_empty() {
			return Ok(());
		}
		let track = self.tracks.get_mut(&pending.id).expect("planned media track");
		let staged = super::av1::Staged {
			lead: pending.lead.split().freeze(),
			header: None,
		};
		open_staged(
			&mut track.output,
			&mut track.segment,
			track.timescale,
			pending,
			sample,
			self.segment,
			&staged,
		)
	}

	/// Close the current group on every track, keying the groups after it at their own times: for
	/// a source that lost what came between and can't name where it resumes until it reads it,
	/// such as an HLS reader that fell behind its playlist. Video resumes at its next sync sample,
	/// dropping the samples before it.
	///
	/// An open group closes without declaring an end across the gap. A rejoin waits for any
	/// fragment still arriving to finish publishing.
	pub fn rejoin(&mut self) -> Result<()> {
		self.input.check()?;
		if self.publishing() {
			self.deferred.rejoin = true;
			return Ok(());
		}
		self.apply_rejoin()
	}

	fn apply_rejoin(&mut self) -> Result<()> {
		self.reset_audio();
		for track in self.text.values_mut() {
			track.rejoin();
			track.producer.cut(None)?;
		}
		for captioned in self.tracks.values_mut().filter_map(|track| track.captions.as_mut()) {
			captioned.captions.rejoin();
		}
		for track in self.tracks.values_mut() {
			// The next group opens on a sync sample, so video drops the samples before one.
			if track.kind == Kind::Video {
				track.orphaned = true;
			}
			// What the gap carried is unknown, a new sequence header included, so restoration falls
			// back to the av1C's until a sample carries one.
			if let Some(av1) = &mut track.av1 {
				av1.reset();
			}
			media!(&mut track.output, producer => producer.cut(None)?, passthrough => passthrough.rejoin()?);
		}
		Ok(())
	}

	/// The source signalled a new timeline (an HLS `EXT-X-DISCONTINUITY`), so the next
	/// fragment's decode time is not compared with the last one on each track. A timeline that
	/// restarts below where it was still fails with
	/// [`TimestampRewind`](crate::container::TimestampRewind): a track refuses a group that
	/// rewinds, before publishing any of it. Like [`rejoin`](Self::rejoin), it waits for a fragment
	/// still arriving to finish publishing.
	pub fn discontinuity(&mut self) -> Result<()> {
		self.input.check()?;
		if self.publishing() {
			self.deferred.discontinuity = true;
			return Ok(());
		}
		self.apply_discontinuity();
		Ok(())
	}

	/// Forget the open audio-only segment, whose groups close some other way.
	fn reset_audio(&mut self) {
		for track in self.tracks.values_mut() {
			track.span = None;
		}
	}

	fn apply_discontinuity(&mut self) {
		// An audio-only segment never continues across a new timeline, so a group never spans one.
		if !self.tracks.values().any(|track| track.kind == Kind::Video) {
			self.reset_audio();
			self.pending_cut = true;
		}
		for track in self.text.values_mut() {
			track.end_decode_time = None;
			track.published_end = None;
			track.discontinuity = true;
		}
		for track in self.tracks.values_mut() {
			track.last_decode_time = None;
			if let Some(captioned) = &mut track.captions {
				captioned.captions.discontinuity();
			}
		}
	}

	/// Whether a fragment has samples still to arrive, whose open frames hold their groups.
	fn publishing(&self) -> bool {
		matches!(&self.body, Some(Body::Media(mdat)) if !mdat.chunks.is_empty())
	}

	/// Apply the controls deferred while a fragment was publishing, in the order HLS issues them.
	///
	/// An audio-only segment that now carries a join closes here. Passthrough holds its end until
	/// the next group opens, so its span cannot overlap the next start.
	fn settle(&mut self) -> Result<()> {
		let full = self
			.tracks
			.values()
			.filter_map(|track| track.span)
			.any(|(start, end)| self.join.full(start, end));
		if full {
			self.pending_cut = true;
			// Each group ends where its own media does, which the catalog's bitrate divides by.
			for track in self.tracks.values_mut() {
				let end = track.span.take().map(|(_, end)| end);
				media!(&mut track.output, producer => producer.cut(end)?, passthrough => passthrough.close(end)?);
			}
		}
		let Deferred { rejoin, discontinuity } = std::mem::take(&mut self.deferred);
		if discontinuity {
			self.apply_discontinuity();
		}
		if rejoin {
			self.apply_rejoin()?;
		}
		Ok(())
	}
}

/// Controls called while a fragment was still publishing, applied once it has.
#[derive(Default)]
struct Deferred {
	rejoin: bool,
	discontinuity: bool,
}

/// An fMP4 import that [finished](Import::finish): every track has ended, and they can still be
/// read, but it takes no more input.
///
/// Dropping it releases only the tracks in [`hold`](Self::hold). The catalog owns the rest, which stay
/// published, or leave its history, whether or not this is held.
///
/// ```compile_fail,E0599
/// # fn cannot_decode(mut import: moq_mux::container::fmp4::Finished) {
/// import.decode(b"").unwrap();
/// # }
/// ```
#[must_use = "dropping it releases the tracks in `hold`, which the catalog does not retain"]
pub struct Finished<E: crate::catalog::hang::CatalogExt = ()> {
	/// Track names that failed to end cleanly while the other tracks finished.
	pub failed: Vec<String>,
	/// Ownership of tracks whose catalog renditions had no usable end.
	pub hold: Option<crate::Hold>,
	_marker: std::marker::PhantomData<fn() -> E>,
}

impl<E: crate::catalog::hang::CatalogExt> Finished<E> {
	/// The tracks that failed instead of ending cleanly, by name: a text cue no later fragment
	/// ended ([`Error::UnendedTextSample`](super::Error::UnendedTextSample)) drops only its own
	/// track unfinished.
	pub fn failed(&self) -> &[String] {
		&self.failed
	}
}

impl<E: crate::catalog::hang::CatalogExt> Drop for Import<E> {
	/// Drop each track unfinished, unless [`Import::finish`] ended it, with its HLS records:
	/// every track takes a fresh name, so nothing publishes it again.
	fn drop(&mut self) {
		// As in `finish`, a sync sample held for its AV1 lead opens first, so the group before it
		// closes whole even when the publisher drops the import after a read error.
		if let Err(err) = self.open_held() {
			tracing::debug!(%err, "could not open the AV1 sample held when the import dropped");
		}
		if let Some(Body::Media(mdat)) = &mut self.body {
			mdat.abort(&mut self.tracks);
		}
		for mut track in std::mem::take(&mut self.tracks).into_values() {
			media!(&mut track.output, _producer => {}, passthrough => passthrough.give_up());
			drop(track);
		}
	}
}

#[cfg(test)]
mod tests {
	mod jitter;

	use super::*;

	fn importer() -> Import {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		Import::new(broadcast, catalog.reserve())
	}

	#[test]
	fn skipped_boxes_do_not_retain_their_payload() {
		for kind in [b"free", b"skip", b"sidx", b"emsg", b"uuid"] {
			let mut import = importer();
			let mut header = Vec::new();
			mp4_atom::Header {
				kind: (*kind).into(),
				size: Some(1usize << 62),
			}
			.encode(&mut header)
			.unwrap();
			for byte in &header {
				import.decode(&[*byte]).unwrap();
			}
			// Each call can be another segment: a never-ending ignored box must not
			// pin that segment, or any earlier segment, in the importer's buffer.
			for _ in 0..256 {
				import.cut().unwrap();
				import.decode(&[0xA5; 1024]).unwrap();
				assert!(import.buffer.is_empty(), "{kind:?}: {} held bytes", import.buffer.len());
			}
		}
	}

	fn initialized(passthrough: bool) -> (Import, u32, moq_net::cache::Pool) {
		let (import, ids, pool) = initialized_tracks(passthrough, 1);
		(import, ids[0], pool)
	}

	/// An import of `count` copies of the test file's audio track, returning their ids.
	fn initialized_tracks(passthrough: bool, count: u32) -> (Import, Vec<u32>, moq_net::cache::Pool) {
		let mut info = moq_net::broadcast::Info::new();
		info.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_capacity(1024 * 1024));
		let pool = info.pool.clone();
		let (import, ids) = initialized_on(info.produce(), passthrough, count);
		(import, ids, pool)
	}

	/// [`initialized_tracks`] into `broadcast`.
	fn initialized_on(
		mut broadcast: moq_net::broadcast::Producer,
		passthrough: bool,
		count: u32,
	) -> (Import, Vec<u32>) {
		let _clock = crate::clock::mock();
		use mp4_atom::Decode;
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		let mut data = include_bytes!("test_data/bbb.mp4").as_slice();
		mp4_atom::Ftyp::decode(&mut data).unwrap();
		let mut moov = Moov::decode(&mut data).unwrap();
		moov.trak.retain(|trak| trak.mdia.hdlr.handler.as_ref() == b"soun");
		let id = moov.trak[0].tkhd.track_id;
		let ids: Vec<u32> = (0..count).map(|i| id + 100 * i).collect();
		for &copy in &ids[1..] {
			let mut trak = moov.trak[0].clone();
			trak.tkhd.track_id = copy;
			moov.trak.push(trak);
			if let Some(mvex) = moov.mvex.as_mut()
				&& let Some(trex) = mvex.trex.iter().find(|trex| trex.track_id == id).cloned()
			{
				mvex.trex.push(mp4_atom::Trex { track_id: copy, ..trex });
			}
		}
		import.init(moov).unwrap();
		(import, ids)
	}

	/// Codec configs that fit a `moov` can still be more than a catalog carries.
	#[test]
	fn codec_configs_over_the_catalog_limit_are_refused() {
		use mp4_atom::Decode;
		let mut data = include_bytes!("test_data/bbb.mp4").as_slice();
		mp4_atom::Ftyp::decode(&mut data).unwrap();
		let mut moov = Moov::decode(&mut data).unwrap();
		moov.trak.retain(|trak| trak.mdia.hdlr.handler.as_ref() == b"vide");
		for codec in &mut moov.trak[0].mdia.minf.stbl.stsd.codecs {
			if let mp4_atom::Codec::Avc1(avc1) = codec {
				avc1.avcc.picture_parameter_sets = vec![vec![0x68; 60_000]];
			}
		}
		// Each track keeps no more than it may, but nine are over 1 MiB as hex.
		let id = moov.trak[0].tkhd.track_id;
		for copy in 1..9 {
			let mut trak = moov.trak[0].clone();
			trak.tkhd.track_id = id + 100 * copy;
			moov.trak.push(trak);
		}
		let err = importer().init(moov).unwrap_err();
		assert!(
			matches!(err, crate::Error::Hang(hang::Error::TooLarge(1048576))),
			"{err:?}"
		);
	}

	// Only the headers are supplied. The declared mdat may never finish.
	fn media_header(id: u32, decode_time: u64, offsets: &[usize], size: u32, len: Option<usize>) -> Vec<u8> {
		media_header_lasting(id, decode_time, 1024, offsets, size, len)
	}

	/// A [`media_header`] whose samples each last `duration` ticks.
	fn media_header_lasting(
		id: u32,
		decode_time: u64,
		duration: u32,
		offsets: &[usize],
		size: u32,
		len: Option<usize>,
	) -> Vec<u8> {
		let mut moof = Moof {
			mfhd: Default::default(),
			traf: vec![mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: id,
					default_sample_size: Some(size),
					default_sample_duration: Some(duration),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: decode_time,
				}),
				trun: offsets
					.iter()
					.map(|_| mp4_atom::Trun {
						data_offset: Some(0),
						samples: vec![mp4_atom::TrunEntry::default()].into(),
					})
					.collect(),
				..Default::default()
			}],
		};
		let mut header = Vec::new();
		mp4_atom::Header {
			kind: (*b"mdat").into(),
			size: len,
		}
		.encode(&mut header)
		.unwrap();
		let mut data = Vec::new();
		moof.encode(&mut data).unwrap();
		let start = data.len() + header.len();
		for (trun, offset) in moof.traf[0].trun.iter_mut().zip(offsets) {
			trun.data_offset = Some((start + offset) as i32);
		}
		data.clear();
		moof.encode(&mut data).unwrap();
		data.extend_from_slice(&header);
		data
	}

	#[test]
	fn backwards_ranges_fail_before_publishing() {
		use futures_util::FutureExt;
		for passthrough in [false, true] {
			let (mut import, id, _) = initialized(passthrough);
			let mut consumer = match &import.tracks[&id].output {
				Output::Audio(output) => output.consume(),
				Output::Passthrough(output) => output.track.subscribe(None),
				_ => unreachable!(),
			};
			let header = media_header(id, 0, &[4, 0], 4, Some(8));
			let err = import.decode(&header).unwrap_err();
			assert!(matches!(err, crate::Error::Cmaf(Error::BackwardsDataOffset)), "{err:?}");
			assert!(consumer.recv_group().now_or_never().is_none());
			assert_eq!(import.decode(&[0xA5; 8]).unwrap_err().to_string(), err.to_string());
			assert!(import.finish().is_err());
			assert!(consumer.recv_group().now_or_never().unwrap().is_err());
		}
	}

	fn box_header(kind: &[u8; 4], size: Option<usize>) -> Vec<u8> {
		let mut header = Vec::new();
		mp4_atom::Header {
			kind: (*kind).into(),
			size,
		}
		.encode(&mut header)
		.unwrap();
		header
	}

	/// The refusing call can also carry a prefix of the next box. None of that input may
	/// disappear behind a successful decode, regardless of where the caller splits it.
	#[test]
	fn a_refusal_is_terminal_across_chunk_boundaries() {
		let mut data = box_header(b"mdat", Some(4));
		data.extend_from_slice(&[0xA5; 4]);
		data.extend_from_slice(&box_header(b"styp", Some(0)));
		for split in 8..=data.len() {
			let mut import = importer();
			let first = import.decode(&data[..split]).unwrap_err().to_string();
			assert_eq!(
				import.decode(&data[split..]).unwrap_err().to_string(),
				first,
				"split: {split}"
			);
			assert_eq!(import.cut().unwrap_err().to_string(), first);
			assert_eq!(import.rejoin().unwrap_err().to_string(), first);
			assert_eq!(import.discontinuity().unwrap_err().to_string(), first);
			assert!(import.finish().is_err());
		}
	}

	#[test]
	fn oversized_metadata_is_refused_at_its_header() {
		for kind in [b"moov", b"moof"] {
			for size in [super::super::MAX_METADATA_BYTES + 1, 1usize << 62] {
				let mut import = importer();
				let header = box_header(kind, Some(size));
				let (last, prefix) = header.split_last().unwrap();
				for byte in prefix {
					import.decode(&[*byte]).unwrap();
				}
				let err = import.decode(&[*last]).unwrap_err();
				assert!(
					matches!(err, crate::Error::Cmaf(Error::MetadataTooLarge { size: refused, .. }) if refused == size),
					"{kind:?}: {err:?}"
				);
				assert_eq!(import.decode(&[0xA5; 1024]).unwrap_err().to_string(), err.to_string());
				assert!(import.buffer.is_empty());
				assert!(import.body.is_none());
			}
		}
	}

	#[test]
	fn metadata_at_the_bound_holds_only_what_arrived() {
		let mut import = importer();
		import
			.decode(&box_header(b"moof", Some(super::super::MAX_METADATA_BYTES)))
			.unwrap();
		import.decode(&[0xA5; 1024]).unwrap();
		assert!(matches!(import.body, Some(Body::Metadata { .. })));
		assert_eq!(import.buffer.len(), 1024);
	}

	// A moof of one traf on track `id` carrying `trun`, whose samples are a byte and 1024 ticks each.
	fn runs_moof(id: u32, trun: Vec<mp4_atom::Trun>) -> Vec<u8> {
		let moof = Moof {
			mfhd: Default::default(),
			traf: vec![mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: id,
					default_sample_size: Some(1),
					default_sample_duration: Some(1024),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: 0,
				}),
				trun,
				..Default::default()
			}],
		};
		let mut data = Vec::new();
		moof.encode(&mut data).unwrap();
		data
	}

	// A moof whose runs carry no per-sample fields, each declaring `count` samples in a few bytes.
	fn inherited_moof(id: u32, counts: &[u32]) -> Vec<u8> {
		let trun = counts
			.iter()
			.map(|&count| mp4_atom::Trun {
				data_offset: None,
				samples: mp4_atom::TrunSamples::Inherited {
					count,
					first_flags: None,
				},
			})
			.collect();
		runs_moof(id, trun)
	}

	#[test]
	fn huge_trun_sample_counts_are_refused() {
		let max = super::super::MAX_FRAGMENT_SAMPLES;
		let half = (max / 2) as u32;
		for counts in [vec![u32::MAX], vec![half, half + 1], vec![u32::MAX; 4]] {
			let (mut import, id, _) = initialized(false);
			let moof = inherited_moof(id, &counts);
			assert!(moof.len() < 256, "the declaration costs only a few bytes");
			let err = import.decode(&moof).unwrap_err();
			let total: u64 = counts.iter().map(|&count| count as u64).sum();
			assert!(
				matches!(err, crate::Error::Cmaf(Error::TooManySamples(count)) if count == total),
				"{counts:?}: {err:?}"
			);
			assert!(import.moof.is_none());
			assert!(import.buffer.is_empty());
			assert_eq!(
				import.decode(&box_header(b"mdat", Some(4))).unwrap_err().to_string(),
				err.to_string()
			);
			assert!(import.finish().is_err());
		}

		// A short moof declares one field-less sample per body byte past the base, and no more.
		let (_, id, _) = initialized(false);
		let fit = (super::super::FRAGMENT_SAMPLE_BASE as usize + inherited_moof(id, &[0]).len() - 8) as u32;
		let (mut import, _, _) = initialized(false);
		import.decode(&inherited_moof(id, &[fit])).unwrap();
		assert!(import.moof.is_some());
		let (mut import, _, _) = initialized(false);
		let err = import.decode(&inherited_moof(id, &[fit + 1])).unwrap_err();
		assert!(
			matches!(err, crate::Error::Cmaf(Error::TooManySamples(count)) if count == u64::from(fit) + 1),
			"{err:?}"
		);
	}

	/// A fragment within the bounds plans within [`MAX_HELD_BYTES`](super::super::MAX_HELD_BYTES)
	/// however its runs declare their samples, and a `moof` at the byte bound that declares too
	/// many parses within it before it is refused.
	#[test]
	fn fragment_plans_within_the_held_bound() {
		use super::super::{MAX_FRAGMENT_SAMPLES, MAX_HELD_BYTES, MAX_METADATA_BYTES};
		let entries = |count: usize, entry: mp4_atom::TrunEntry| {
			vec![mp4_atom::Trun {
				data_offset: None,
				samples: vec![entry; count].into(),
			}]
		};
		// Parsing expands a 4-byte entry most; all four fields are the most a real run carries.
		let small = mp4_atom::TrunEntry {
			size: Some(1),
			..Default::default()
		};
		let full = mp4_atom::TrunEntry {
			duration: Some(1024),
			size: Some(1),
			flags: Some(0),
			cts: Some(0),
		};
		// Room for the boxes around the runs.
		let room = MAX_METADATA_BYTES - 1024;
		let (_, id, _) = initialized(false);
		// One sample per run, each a byte past the last, so no two samples' bytes are adjacent.
		let gapped = |start: usize| {
			(0..room / 20)
				.map(|index| mp4_atom::Trun {
					data_offset: Some((start + 2 * index) as i32),
					samples: mp4_atom::TrunSamples::Inherited {
						count: 1,
						first_flags: None,
					},
				})
				.collect()
		};
		let start = runs_moof(id, gapped(0)).len() + 8;
		// Field-less samples past the base need a byte each, which entries supply here.
		let mut paid = entries(MAX_FRAGMENT_SAMPLES as usize / 4, small);
		paid.push(mp4_atom::Trun {
			data_offset: None,
			samples: mp4_atom::TrunSamples::Inherited {
				count: (MAX_FRAGMENT_SAMPLES - MAX_FRAGMENT_SAMPLES / 4) as u32,
				first_flags: None,
			},
		});
		let inputs = [
			(
				"field-less runs",
				inherited_moof(id, &[MAX_FRAGMENT_SAMPLES as u32]),
				Some(MAX_FRAGMENT_SAMPLES as usize),
			),
			("field-less runs paid in bytes", runs_moof(id, paid), None),
			("full entries", runs_moof(id, entries(room / 16, full)), None),
			(
				"4-byte entries",
				runs_moof(id, entries(room / 4, small)),
				Some(room / 4),
			),
			("one-sample runs", runs_moof(id, gapped(start)), None),
		];
		for passthrough in [false, true] {
			for (name, moof, refused) in &inputs {
				let (mut import, _, _) = initialized(passthrough);
				let mut data = moof.clone();
				assert!(data.len() <= MAX_METADATA_BYTES + 8, "{name}: {} bytes", data.len());
				data.extend_from_slice(&box_header(b"mdat", None));
				let (result, usage) = crate::allocation::measure(|| import.decode(&data));
				match refused {
					None => result.unwrap(),
					Some(count) => assert!(
						matches!(result, Err(crate::Error::Cmaf(Error::TooManySamples(refused))) if refused == *count as u64),
						"{name}: {result:?}"
					),
				}
				assert!(
					usage.peak <= MAX_HELD_BYTES,
					"{name}, passthrough {passthrough}: held {} bytes",
					usage.peak
				);
			}
		}
	}

	// A moov of bbb.mp4's audio track, repeated `count` times under fresh ids.
	fn tracks_moov(count: usize) -> Vec<u8> {
		use mp4_atom::Decode;
		let mut data = include_bytes!("test_data/bbb.mp4").as_slice();
		mp4_atom::Ftyp::decode(&mut data).unwrap();
		let mut moov = Moov::decode(&mut data).unwrap();
		let audio = moov
			.trak
			.iter()
			.find(|trak| trak.mdia.hdlr.handler.as_ref() == b"soun")
			.unwrap()
			.clone();
		moov.mvex = None;
		moov.trak = (1..=count as u32)
			.map(|id| {
				let mut trak = audio.clone();
				trak.tkhd.track_id = id;
				trak
			})
			.collect();
		let mut data = Vec::new();
		moov.encode(&mut data).unwrap();
		data
	}

	/// Each track a moov declares costs the same, whatever came before it, and a moov declaring
	/// more than [`MAX_TRACKS`](super::super::MAX_TRACKS) creates none, even at the byte bound.
	#[test]
	fn moov_tracks_are_bounded() {
		use super::super::{MAX_HELD_BYTES, MAX_METADATA_BYTES, MAX_TRACKS};
		let decode = |count: usize| {
			let mut import = importer();
			let data = tracks_moov(count);
			let (result, usage) = crate::allocation::measure(|| import.decode(&data));
			(import, data.len(), result, usage)
		};

		let (import, _, result, half) = decode(MAX_TRACKS / 2);
		result.unwrap();
		assert_eq!(import.tracks.len(), MAX_TRACKS / 2);
		let (import, _, result, all) = decode(MAX_TRACKS);
		result.unwrap();
		assert_eq!(import.tracks.len(), MAX_TRACKS);
		// Twice the tracks; a step revisiting every earlier track would cost about four times.
		assert!(
			all.allocated < 3 * half.allocated,
			"{} tracks allocated {}, {} allocated {}",
			MAX_TRACKS / 2,
			half.allocated,
			MAX_TRACKS,
			all.allocated
		);
		assert!(all.peak <= MAX_HELD_BYTES, "held {} bytes", all.peak);

		let per_track = tracks_moov(2).len() - tracks_moov(1).len();
		let fill = (MAX_METADATA_BYTES - 1024) / per_track;
		for count in [MAX_TRACKS + 1, fill] {
			let (import, len, result, usage) = decode(count);
			assert!(len <= MAX_METADATA_BYTES + 8);
			assert!(
				matches!(result, Err(crate::Error::Cmaf(Error::TooManyTracks(refused))) if refused == count),
				"{count}: {result:?}"
			);
			assert!(import.tracks.is_empty() && import.text.is_empty());
			assert!(usage.peak <= MAX_HELD_BYTES, "{count} tracks held {} bytes", usage.peak);
		}
	}

	/// A fragment whose group the cache takes back while it streams in is discarded, and the
	/// import carries on into the track's next group, as when one HLS rendition's write takes back
	/// what another is still receiving.
	#[tokio::test]
	async fn a_fragment_survives_losing_its_group() {
		const SIZE: usize = 10_000;
		for passthrough in [false, true] {
			let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
			let origin = origin.with_live_edges(Some(SIZE as u64));
			let route = |path: &str| origin.route(path, moq_net::origin::RouteOptions::default()).unwrap();
			let (lost, other) = (route("lost"), route("other"));
			let (mut import, ids) = initialized_on(lost.broadcast().clone(), passthrough, 1);
			let (mut writer, others) = initialized_on(other.broadcast().clone(), passthrough, 1);
			let whole = |id: u32, at: u64, size: usize| {
				let mut data = media_header(id, at, &[0], size as u32, Some(size));
				data.resize(data.len() + size, 0xA5);
				data
			};

			import
				.decode(&media_header(ids[0], 0, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE / 2]).unwrap();
			// Past the budget, which only the fragment still streaming in can pay.
			writer.decode(&whole(others[0], 0, 2 * SIZE)).unwrap();
			import.decode(&[0xA5; SIZE / 2]).unwrap();
			// The next fragment continues a lost passthrough group, so the one after opens another.
			import.decode(&whole(ids[0], 1024, 8)).unwrap();
			import.cut().unwrap();
			import.decode(&whole(ids[0], 2048, 8)).unwrap();

			let name = media!(&import.tracks[&ids[0]].output, producer => producer.name().to_string(), output => {
				output.track.name().to_string()
			});
			let track = lost.broadcast().consume().track(&name).unwrap();
			let mut reader = track.subscribe(None).await.unwrap();
			let mut group = reader.recv_group().await.unwrap().expect("the next group");
			assert!(group.start > 0, "passthrough {passthrough}");
			assert!(group.read_frame().await.unwrap().is_some(), "passthrough {passthrough}");
			let _finished = import.finish().unwrap();
		}
	}

	#[test]
	fn media_is_owned_by_the_output_before_mdat_finishes() {
		const SIZE: usize = 64 * 1024;
		for passthrough in [false, true] {
			for len in [Some(1usize << 62), None] {
				let (mut import, id, pool) = initialized(passthrough);
				let header = media_header(id, 0, &[0, SIZE + 17], SIZE as u32, len);
				for byte in &header {
					import.decode(&[*byte]).unwrap();
				}
				import.decode(&[0xA5; 1024]).unwrap();
				assert!(import.buffer.is_empty());
				let Some(Body::Media(mdat)) = &import.body else {
					panic!("missing mdat");
				};
				let writing = match &import.tracks[&id].output {
					Output::Passthrough(output) => matches!(output.group, Group::Writing { .. }),
					_ => mdat.tracks[0].writer.is_some(),
				};
				assert!(writing, "sample must reach its output incrementally");
				assert!(
					pool.used() >= 1024,
					"streamed bytes must be charged to the output cache"
				);
				let remaining = SIZE * 2 + 17 - 1024;
				for chunk in vec![0xA5; remaining].chunks(509) {
					import.decode(chunk).unwrap();
				}
				let held = pool.used();
				for _ in 0..256 {
					import.cut().unwrap();
					import.decode(&[0xCC; 1024]).unwrap();
					assert!(import.buffer.is_empty());
					assert_eq!(
						pool.used(),
						held,
						"unreferenced payload must not enter the output cache"
					);
				}
				let _finished = import.finish().unwrap();
			}
		}
	}

	fn replay(output: &Output<()>) -> moq_net::track::Subscriber {
		let replay = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(std::time::Duration::from_secs(30)),
			},
		)
		.with_order(moq_net::track::Order::Ascending)]);
		match output {
			Output::Audio(output) => output.subscribe(replay),
			Output::Passthrough(output) => output.track.subscribe(replay),
			_ => unreachable!(),
		}
	}

	/// Where a group at `ticks` of the source's 44.1 kHz audio starts on `consumer`'s track.
	fn start(consumer: &moq_net::track::Subscriber, ticks: u64) -> u64 {
		let timescale = consumer.info().timescale.expect("a timed track");
		Timestamp::from_scale(ticks, 44_100)
			.unwrap()
			.convert(timescale)
			.unwrap()
			.value()
	}

	#[test]
	fn a_passthrough_group_ends_at_its_last_sample_across_a_pause() {
		use futures_util::FutureExt;

		let (mut import, id, _) = initialized(true);
		let mut consumer = replay(&import.tracks[&id].output);
		for (decode_time, duration) in [(0, 4_410), (44_100, 8_820), (52_000, 4_410)] {
			import
				.decode(&media_header_lasting(id, decode_time, duration, &[0], 64, Some(64)))
				.unwrap();
			import.decode(&[0xA5; 64]).unwrap();
		}
		let _finished = import.finish().unwrap();

		for (at, end) in [(0, 4_410), (44_100, 52_000), (52_000, 56_410)] {
			let group = consumer.recv_group().now_or_never().unwrap().unwrap().unwrap();
			assert_eq!(group.start, start(&consumer, at));
			assert_eq!(group.end(), Some(start(&consumer, end)));
		}
		assert!(consumer.recv_group().now_or_never().unwrap().unwrap().is_none());
	}

	#[test]
	fn a_drop_preserves_a_cut_passthrough_group_even_after_planning_its_successor() {
		use futures_util::FutureExt;

		for successor in [None, Some(2_000)] {
			let (mut import, id, _) = initialized(true);
			let mut consumer = replay(&import.tracks[&id].output);
			import
				.decode(&media_header_lasting(id, 0, 4_410, &[0], 64, Some(64)))
				.unwrap();
			import.decode(&[0xA5; 64]).unwrap();
			let mut group = consumer.recv_group().now_or_never().unwrap().unwrap().unwrap();
			if let Some(next) = successor {
				// Its header was accepted, but no bytes opened the successor.
				import.decode(&media_header(id, next, &[0], 64, Some(64))).unwrap();
			}
			drop(import);
			assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());
			assert!(group.read_frame().now_or_never().unwrap().unwrap().is_none());
			assert_eq!(group.end(), Some(start(&consumer, 4_410)));
		}
	}

	#[test]
	fn a_drop_fails_an_open_or_writing_passthrough_group() {
		use futures_util::FutureExt;

		for bytes in [32, 64] {
			let (mut import, id, _) = initialized(true);
			let mut consumer = replay(&import.tracks[&id].output);
			import.decode(&media_header(id, 0, &[0], 64, Some(64))).unwrap();
			import.decode(&[0xA5; 64][..bytes]).unwrap();
			let mut group = consumer.recv_group().now_or_never().unwrap().unwrap().unwrap();
			if bytes == 64 {
				assert!(group.read_frame().now_or_never().unwrap().unwrap().is_some());
			} else {
				assert!(group.read_frame().now_or_never().is_none());
			}
			drop(import);
			assert!(matches!(group.read_frame().now_or_never(), Some(Err(_))));
			assert_eq!(group.end(), None);
		}
	}

	#[test]
	fn a_passthrough_group_with_an_unknown_duration_has_no_end() {
		use futures_util::FutureExt;

		let (mut import, id, _) = initialized(true);
		let mut consumer = replay(&import.tracks[&id].output);
		for (decode_time, duration) in [(0, 1_024), (1_024, 0)] {
			import
				.decode(&media_header_lasting(id, decode_time, duration, &[0], 64, Some(64)))
				.unwrap();
			import.decode(&[0xA5; 64]).unwrap();
		}
		let _finished = import.finish().unwrap();
		let group = consumer.recv_group().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(group.end(), None);
	}

	/// Each closed group's start and frame count, or `None` for a group that failed.
	fn groups(consumer: &mut moq_net::track::Subscriber) -> Vec<(u64, Option<usize>)> {
		use futures_util::FutureExt;
		let mut groups = Vec::new();
		while let Some(mut group) = consumer.recv_group().now_or_never().and_then(|r| r.ok().flatten()) {
			let mut frames = Some(0);
			loop {
				match group.next_frame().now_or_never() {
					Some(Ok(Some(_))) => frames = frames.map(|count| count + 1),
					Some(Ok(None)) => break,
					Some(Err(_)) => {
						frames = None;
						break;
					}
					None => panic!("group {} left open", group.start),
				}
			}
			groups.push((group.start, frames));
		}
		groups
	}

	#[test]
	fn rejoin_waits_for_the_publishing_fragment() {
		const SIZE: usize = 64;
		for passthrough in [false, true] {
			let (mut import, id, _) = initialized(passthrough);
			let mut consumer = replay(&import.tracks[&id].output);
			let sample = [0xA5; SIZE];
			import
				.decode(&media_header(id, 0, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&sample[..SIZE / 2]).unwrap();
			// The open frame holds group 0, so neither control may close it underneath the sample.
			import.discontinuity().unwrap();
			import.rejoin().unwrap();
			import.decode(&sample[SIZE / 2..]).unwrap();
			assert_eq!(groups(&mut consumer), [(0, Some(1))], "passthrough: {passthrough}");
			// The discontinuity lets the next fragment restate a decode time inside the last
			// fragment, past its start: group starts strictly increase.
			import
				.decode(&media_header(id, 512, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&sample).unwrap();
			let _finished = import.finish().unwrap();
			// The rejoined group is keyed by its own fragment: 512 ticks of the 22.05 kHz track
			// passed through, or that in the unwrapped track's microseconds.
			let start = if passthrough { 512 } else { 23_219 };
			assert_eq!(groups(&mut consumer), [(start, Some(1))], "passthrough: {passthrough}");
		}
	}

	/// A group the join closes ends where its last fragment's media does, so the bitrate estimate
	/// divides its bytes by all of its media rather than by the time between its first and last
	/// fragments, a fifth short at five fragments a group.
	#[test]
	fn audio_only_bitrate_counts_the_last_fragment() {
		const SIZE: usize = 64;
		for passthrough in [false, true] {
			let (mut import, id, _) = initialized(passthrough);
			let mut bytes = 0;
			// 50 fragments of 1024 samples at 44.1 kHz: past the estimator's one second window.
			for fragment in 0..50 {
				let header = media_header(id, fragment * 1024, &[0], SIZE as u32, Some(SIZE));
				import.decode(&header).unwrap();
				import.decode(&[0xA5; SIZE]).unwrap();
				// Passthrough republishes each fragment whole, its header included.
				bytes += SIZE + if passthrough { header.len() } else { 0 };
			}
			let bitrate = match &import.tracks[&id].output {
				Output::Audio(producer) => producer.estimate().bitrate,
				Output::Passthrough(output) => output.estimator.estimate().bitrate,
				_ => unreachable!(),
			};
			let expected = (bytes * 8) as u64 * 44_100 / (50 * 1024);
			assert_eq!(bitrate, Some(expected), "passthrough: {passthrough}");
		}
	}

	/// A fragment overlapping the group the join closed publishes its sample at that group's end,
	/// past where the fragment itself ends. When another audio track then fills the join, the
	/// first track's group closes past that sample rather than failing the import.
	#[test]
	fn an_overlapping_splice_closes_with_another_track() {
		const SIZE: usize = 64;
		let (mut import, ids, _) = initialized_tracks(false, 2);
		let (a, b) = (ids[0], ids[1]);
		let mut consumer = replay(&import.tracks[&a].output);
		let mut fragment = |id: u32, decode_time: u64, duration: u32| {
			import
				.decode(&media_header_lasting(
					id,
					decode_time,
					duration,
					&[0],
					SIZE as u32,
					Some(SIZE),
				))
				.unwrap();
			import.decode(&[0xA5; SIZE]).unwrap();
		};
		// 100 ms at 44.1 kHz fills the join and closes the group at its end.
		fragment(a, 0, 4410);
		// Overlaps that group, so its sample publishes at 4410, past this fragment's end.
		fragment(a, 2000, 1000);
		// The other track fills the join that started at 2000.
		fragment(b, 2000, 4410);
		let _finished = import.finish().unwrap();

		assert_eq!(groups(&mut consumer), [(0, Some(1)), (start(&consumer, 4410), Some(1))]);
	}

	/// Each audio track's group fills from its own first fragment, so one track lagging another's
	/// clock never holds the shared segment open past a join.
	#[test]
	fn a_lagging_track_fills_its_own_join() {
		const SIZE: usize = 64;
		let (mut import, ids, _) = initialized_tracks(false, 2);
		let (a, b) = (ids[0], ids[1]);
		let mut consumer = replay(&import.tracks[&b].output);
		let mut fragment = |id: u32, decode_time: u64| {
			import
				.decode(&media_header(id, decode_time, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE]).unwrap();
		};
		// Ten seconds ahead of the other track.
		fragment(a, 441_000);
		for i in 0..5 {
			fragment(b, i * 1024);
		}
		// Five fragments carry 116 ms of the lagging track, so its group is already closed.
		assert_eq!(groups(&mut consumer), [(0, Some(5))]);
	}

	/// Audio-only fragments of one 23 ms sample, as ffmpeg's `-frag_duration` writes them, share a
	/// group until it carries 100 ms.
	#[test]
	fn audio_only_fragments_share_a_group_until_it_fills() {
		const SIZE: usize = 64;
		for passthrough in [false, true] {
			let (mut import, id, _) = initialized(passthrough);
			let mut consumer = replay(&import.tracks[&id].output);
			for fragment in 0..5 {
				import
					.decode(&media_header(id, fragment * 1024, &[0], SIZE as u32, Some(SIZE)))
					.unwrap();
				import.decode(&[0xA5; SIZE]).unwrap();
			}
			if passthrough {
				let Output::Passthrough(output) = &import.tracks[&id].output else {
					unreachable!()
				};
				assert!(matches!(output.group, Group::Closed { .. }));
			} else {
				assert_eq!(groups(&mut consumer), [(0, Some(5))]);
			}
			for fragment in 5..7 {
				import
					.decode(&media_header(id, fragment * 1024, &[0], SIZE as u32, Some(SIZE)))
					.unwrap();
				import.decode(&[0xA5; SIZE]).unwrap();
			}
			let _finished = import.finish().unwrap();
			let second = start(&consumer, 5 * 1024);
			let expected = if passthrough {
				vec![(0, Some(5)), (second, Some(2))]
			} else {
				vec![(second, Some(2))]
			};
			assert_eq!(groups(&mut consumer), expected, "passthrough: {passthrough}");
		}
	}

	#[test]
	fn truncated_metadata_or_missing_media_fails_finish() {
		let data = include_bytes!("test_data/bbb.mp4");
		// Inside moov, inside moof, and after a complete moof without its mdat.
		for end in [50, 2050, 2139] {
			let mut import = importer();
			import.decode(&data[..end]).unwrap();
			assert!(matches!(import.finish(), Err(crate::Error::Mp4(_))), "cut at {end}");
		}
	}

	#[test]
	fn truncated_sample_fails_its_group_and_leaves_the_track_unfinished() {
		const SIZE: usize = 64;
		for passthrough in [false, true] {
			let (mut import, id, _) = initialized(passthrough);
			let mut consumer = replay(&import.tracks[&id].output);
			import
				.decode(&media_header(id, 0, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE]).unwrap();
			// This fragment brings the group to 100 ms, so the next opens a group of its own.
			import
				.decode(&media_header(id, 4_410, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE]).unwrap();
			import
				.decode(&media_header(id, 5_512, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE / 2]).unwrap();
			assert!(matches!(import.finish(), Err(crate::Error::Mp4(_))));
			assert_eq!(groups(&mut consumer), [(0, Some(2))], "passthrough: {passthrough}");
			use futures_util::FutureExt;
			assert!(matches!(consumer.recv_group().now_or_never(), Some(Err(_))));
		}
	}

	#[test]
	fn a_partial_finish_aborts_only_the_open_fragment_and_ends_the_track() {
		const SIZE: usize = 64;
		for passthrough in [false, true] {
			let (mut import, id, _) = initialized(passthrough);
			let mut consumer = replay(&import.tracks[&id].output);
			import
				.decode(&media_header(id, 0, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE]).unwrap();
			import
				.decode(&media_header(id, 4_410, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE]).unwrap();
			import
				.decode(&media_header(id, 5_512, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE / 2]).unwrap();
			let _finished = import.finish_partial().unwrap();
			use futures_util::FutureExt;
			loop {
				match consumer.recv_group().now_or_never() {
					Some(Ok(Some(group))) => assert!(group.end().is_some()),
					Some(Ok(None)) => break,
					Some(Err(err)) => panic!("partial finish left an unfinished group: {err:?}"),
					None => break,
				}
			}
		}
	}

	#[test]
	fn refused_fragment_leaves_the_track_unfinished() {
		use futures_util::FutureExt;
		const SIZE: usize = 64;
		for passthrough in [false, true] {
			let (mut import, id, _) = initialized(passthrough);
			let mut consumer = replay(&import.tracks[&id].output);
			import
				.decode(&media_header_lasting(id, 48_000, 4_410, &[0], SIZE as u32, Some(SIZE)))
				.unwrap();
			import.decode(&[0xA5; SIZE]).unwrap();
			// A new timeline that restarts below the published one is refused at its first sample,
			// or at its header by a passthrough track, which plans where its fragment lands.
			import.discontinuity().unwrap();
			let header = import.decode(&media_header(id, 0, &[0], SIZE as u32, Some(SIZE)));
			let err = match passthrough {
				true => header.unwrap_err(),
				false => {
					header.unwrap();
					import.decode(&[0xA5; SIZE / 2]).unwrap_err()
				}
			};
			assert_eq!(
				import.decode(&[0xA5; SIZE / 2]).unwrap_err().to_string(),
				err.to_string()
			);
			assert!(import.finish().is_err());
			let first = start(&consumer, 48_000);
			assert_eq!(groups(&mut consumer), [(first, Some(1))], "passthrough: {passthrough}");
			assert!(matches!(consumer.recv_group().now_or_never(), Some(Err(_))));
		}
	}
}
