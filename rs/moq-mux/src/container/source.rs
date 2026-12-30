//! Per-rendition export source that normalizes frame shape and exposes the
//! resolved codec configuration record.
//!
//! Exporters declare what wire shape they want their frames in (currently:
//! length-prefixed NAL units for H.264/H.265) and call [`ExportSource::poll_read`]
//! to pull normalized frames. For Annex-B sources (no catalog `description`,
//! whatever the codec string says) the source attaches
//! an [`Avc1`] / [`Hvc1`] transform that strips parameter sets into an avcC or
//! hvcC and length-prefixes the rest; frames wait until that record exists. fMP4
//! instead attaches an [`InBand`] transform, keeping the sets in the samples, when
//! the catalog codec string and dimensions already determine the record.
//!
//! `description()` returns the resolved codec config: the catalog description,
//! a record derived from the codec string, or an avcC/hvcC synthesized from
//! in-band parameter sets.

use std::ops::Bound;
use std::task::{Poll, ready};

use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioConfig, Container, Reference, VideoCodec, VideoConfig};

use super::consumer::{Event, Item, Reached};
use crate::catalog::hang::Wire as HangWire;
use crate::codec::annexb::{InBand, InBandCodec};
use crate::codec::h264::Avc1;
use crate::codec::h265::Hvc1;
use crate::container::{Consumer, Frame};

/// Per-track video transform that bridges between codec shapes.
pub(crate) enum VideoTransform {
	Avc1(Avc1),
	Hvc1(Hvc1),
	/// Parameter sets stay in the samples, under a record derived from the catalog.
	InBand(InBand),
}

impl VideoTransform {
	pub(crate) fn codec_private(&self) -> Option<&Bytes> {
		match self {
			VideoTransform::Avc1(t) => t.avcc(),
			VideoTransform::Hvc1(t) => t.hvcc(),
			VideoTransform::InBand(_) => None,
		}
	}

	pub(crate) fn transform(&mut self, payload: Bytes, keyframe: bool) -> crate::Result<Option<Bytes>> {
		match self {
			VideoTransform::Avc1(t) => Ok(t.transform(payload)?),
			VideoTransform::Hvc1(t) => Ok(t.transform(payload)?),
			VideoTransform::InBand(t) => Ok(t.transform(payload, keyframe)?),
		}
	}
}

/// Waiting for the target broadcast (the catalog broadcast, or a cross-broadcast reference) to
/// resolve, then for [`Target::track`]'s subscription to (the publisher's SUBSCRIBE_OK),
/// following a cold claim onto its job.
struct Requesting {
	binding: crate::Binding,
	start: Start,
	subscribing: Opening,
	/// Whether the subscription starts where the splice does, which takes the track's scale to say.
	placed: bool,
}

/// How far the subscription a source opens got.
enum Opening {
	/// Opened on the first poll, once the start is configured.
	Unasked,
	Asked(Box<crate::binding::Open<moq_net::track::Subscribing>>),
	/// Waiting to hear where the live edge is before starting at an instant instead: the publisher of
	/// a track with no group yet says so only to a range from its oldest.
	Answering(Box<moq_net::track::Subscriber>),
}

/// A subscription that resolves on first poll, then the live consumer.
enum SourceState {
	/// Waiting for the track's subscription to answer, boxed like [`SourceState::Active`].
	Requesting(Box<Requesting>),
	/// The resolved consumer, reading frames. Boxed because it's much larger than
	/// the other variants (clippy `large_enum_variant`).
	Active(Box<Active>),
	/// The track ended or the source was stopped.
	Ended,
	/// The track itself failed: its subscription was refused, or it ended with an error once the
	/// groups already here were read. Media that failed to decode is the export's own error instead.
	Lost,
}

/// Which group a source starts at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
	/// The oldest group the delay still reaches.
	Delay,
	/// The newest group.
	Live,
	/// The oldest group held, whatever the delay.
	Oldest,
}

/// How a source subscribes, fixed before its first poll.
struct Start {
	/// Wire format the consumer decodes.
	media: HangWire,
	join: Join,
	/// Read only groups from this one, so a resubscription skips groups already read.
	floor: Bound<u64>,
	/// Where the groups read before ended, so the first group after them reads as continuing.
	reached: Reached,
}

/// A resolved subscription.
struct Active {
	consumer: Consumer<HangWire>,
	/// Keeps the subscription's priority registered while it reads.
	_priority: crate::source::Priority,
}

/// The track a source reads: its broadcast's path and the track's name there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
	path: moq_net::Path,
	track: String,
}

impl Target {
	/// Where rendition `name` reads, or `None` when its reference escapes the root.
	fn of(source: &crate::Source, name: &str, config: &impl Reference) -> Option<Self> {
		Some(Self {
			path: source.resolve_reference(config.broadcast())?,
			track: config.track(name).to_string(),
		})
	}

	fn request(&self, source: &crate::Source, media: HangWire) -> SourceState {
		SourceState::Requesting(Box::new(Requesting {
			binding: source.request_path(&self.path),
			subscribing: Opening::Unasked,
			placed: false,
			start: Start {
				media,
				join: Join::Delay,
				floor: Bound::Unbounded,
				reached: Reached::default(),
			},
		}))
	}
}

/// Where a rendition's source stopped reading ([`ExportSource::resume`]).
pub(crate) struct Resume {
	target: Target,
	/// Where in the track the last frame delivered was.
	cursor: Option<Cursor>,
	/// The latest presentation time delivered.
	latest: Option<Duration>,
	/// Where the groups read through ended.
	reached: Reached,
}

/// What a source starting at `floor` asks for under `delay`.
///
/// A reader with a staleness budget joins live, reaching back as far as the budget allows, and
/// leaves out what precedes the floor itself: a group goes stale once what it could still present
/// falls the budget behind the live edge, by when its frames are late anyway, so the join still
/// reaches everything after the floor that can go out on time. A history reader asks from the
/// group at the floor: a time start names the group containing it, so the request reaches that
/// group too, and the reader leaves it out if excluded.
fn floor_range(floor: Bound<u64>, delay: crate::container::Delay) -> moq_net::track::Range {
	use moq_net::track::{Range, Start};
	match (floor, delay.max) {
		(Bound::Unbounded, _) => Range::ALL,
		(_, Some(max)) => Range::from(Start::Live {
			min: None,
			max: Some(max),
		}),
		(Bound::Included(group) | Bound::Excluded(group), None) => Range::from(Start::Time(group)),
	}
}

/// Where a source stopped in its track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cursor {
	/// Past all of this group: it ended, or was cut short.
	After(u64),
	/// Within this group, past its first `taken` frames and ends.
	Within { group: u64, taken: u64 },
}

impl Resume {
	/// Whether the source read anything to resume after.
	pub(crate) fn read(&self) -> bool {
		self.cursor.is_some()
	}

	/// Resume past `group` rather than within it, returning whether the source stopped partway
	/// through it.
	pub(crate) fn past_group(&mut self, group: u64) -> bool {
		if !matches!(self.cursor, Some(Cursor::Within { group: at, .. }) if at == group) {
			return false;
		}
		self.cursor = Some(Cursor::After(group));
		true
	}
}

/// The group a source is reading.
#[derive(Clone, Copy, Debug)]
struct Reading {
	group: u64,
	/// How many of its frames and ends went out, here or by the source this one resumes.
	taken: u64,
	/// How many of those the source this one resumes delivered that this one has yet to read
	/// past: the same group carries the same content, so they are dropped.
	replay: u64,
}

/// Where a source stood before an event it holds back ([`ExportSource::poll_until`]).
#[derive(Clone, Copy)]
struct Mark {
	reading: Option<Reading>,
	delivered: Option<u64>,
	latest: Option<Duration>,
	reached: Reached,
}

/// What a source skips before its first frame: media a previous track of its rendition delivered,
/// and media from before the catalog listed it.
#[derive(Default)]
struct Splice {
	/// The latest presentation time the previous track delivered.
	read: Option<Duration>,
	/// When the catalog listed the rendition.
	at: Option<Duration>,
	/// Read from the group holding this instant, when the rendition replaced another.
	replaced: Option<Duration>,
	/// The group of the first frame read, the only one that may overlap `read`.
	group: Option<u64>,
}

/// A per-rendition source that normalizes frame shape (Annex-B →
/// length-prefixed for H.264/H.265) and exposes the resolved codec config
/// record alongside the frame stream.
pub(crate) struct ExportSource {
	/// The rendition's ID in the catalog.
	name: String,
	source: crate::Source,
	target: Target,
	state: SourceState,
	/// Where the subscription starts behind the live edge, and how late a group may fall.
	delay: crate::container::Delay,
	/// A muxer with its own release clock can choose its skip budget and delivery order
	/// independently of where it joins.
	delivery: Option<(crate::container::Delay, moq_net::track::Order)>,
	transform: Option<VideoTransform>,
	/// Resolved codec configuration record (avcC / hvcC / AudioSpecificConfig /
	/// OpusHead). Some once the codec config is available - from the catalog
	/// `description`, or synthesized by the transform.
	description: Option<Bytes>,
	/// Video codec used to derive geometry from its configuration or keyframes.
	video_codec: Option<VideoCodec>,
	/// Geometry resolved from the initial catalog or codec data received afterward.
	video_dimensions: Option<(u32, u32)>,
	/// The transform absorbed a keyframe that carried no picture (parameter sets sent
	/// as their own frame), so the next frame it emits is the sync point.
	absorbed_keyframe: bool,
	skips: u64,
	markers: u64,
	/// What the upstream delivery said since the last frame handed out ([`Self::take_heard`]).
	heard: crate::jitter::Delivered,
	/// Whether a frame of the group being read went out and the group has not ended since.
	open: bool,
	/// Whether any frame was read, including one the transform absorbed or the splice dropped.
	read: bool,
	cuts: u64,
	// A stopped encoder may still emit final packets in this group on the old timeline.
	ends: Option<(u64, u64)>,
	/// The counters the export source reports for this rendition, as received, before any transform.
	received: std::sync::Arc<crate::stats::Received>,
	/// The latest presentation time delivered, here or by the source this one resumes.
	latest: Option<Duration>,
	/// The group of the last frame or end delivered.
	delivered: Option<u64>,
	/// The group being read, until it ends or a later one is read.
	reading: Option<Reading>,
	/// Where the groups read through ended, here or by the source this one resumes.
	reached: Reached,
	/// An event read but held back until the catalog update its media reached applies, with where the
	/// source stood before it.
	held: Option<(Event, Mark)>,
	/// Where the group last read ended, until a later frame is read.
	boundary: Option<Duration>,
	/// Set while continuing another source, until the first sync frame past what it delivered.
	splice: Option<Splice>,
	/// Whether this reads a recording from the start, keeping up with nothing: it has no max delay,
	/// and [`Self::oldest`] promises it none.
	history: bool,
	/// Whether the splice dropped any media, kept once it is past.
	overlapped: bool,
	/// Counts the payload of its frames the export emits, once subscribed under a
	/// [billed](crate::Source::bill) source.
	bill: moq_net::stats::Bill,
	/// The media outside the rendition's window, which never goes out. The output has no way to say
	/// so, and a track may run past where its publisher cut it short.
	clip: crate::catalog::Clip,
	/// Whether a video keyframe reached the window's end: no picture before it needs one after.
	clipped: bool,
}

impl Splice {
	/// Whether a frame presenting at `time` lies past everything skipped.
	fn passed(&self, time: Duration) -> bool {
		self.read.is_none_or(|read| time > read) && self.at.is_none_or(|at| time >= at)
	}
}

impl ExportSource {
	/// Subscribe to a video rendition and build an `ExportSource`.
	///
	/// Fails with [`Error::EscapingBroadcast`](crate::Error::EscapingBroadcast) if the catalog
	/// `broadcast` reference escapes above the root, naming no broadcast to subscribe on. The
	/// catalog stream rejects such a reference first, so this is a backstop for a caller that
	/// built the config itself.
	pub fn for_video(
		source: &crate::Source,
		name: &str,
		config: &VideoConfig,
		delay: crate::container::Delay,
	) -> Result<Option<Self>, crate::Error> {
		Self::video(source, name, config, delay, build_video_transform(config))
	}

	/// Subscribe to a video rendition for fMP4 export.
	///
	/// Annex-B H.264 and H.265 whose catalog codec string and dimensions determine
	/// the sample entry keep their parameter sets in the samples and expose that
	/// record immediately. Every other source matches [`Self::for_video`].
	pub(crate) fn for_fmp4_video(
		source: &crate::Source,
		name: &str,
		config: &VideoConfig,
		delay: crate::container::Delay,
	) -> Result<Option<Self>, crate::Error> {
		let record = annexb_catalog_record(config);
		let transform = match (&config.codec, record.is_some()) {
			(VideoCodec::H264(_), true) => Some(VideoTransform::InBand(InBand::new(InBandCodec::H264))),
			(VideoCodec::H265(_), true) => Some(VideoTransform::InBand(InBand::new(InBandCodec::H265))),
			_ => build_video_transform(config),
		};
		let mut source = Self::video(source, name, config, delay, transform)?;
		if let (Some(source), Some(record)) = (source.as_mut(), record) {
			source.description = Some(record);
		}
		Ok(source)
	}

	/// Subscribe to a video rendition without attaching any codec-shape
	/// transform. Payloads pass through untouched (Annex-B stays Annex-B,
	/// length-prefixed stays length-prefixed). The Annex-B exporter
	/// uses this to keep parameter sets in-band.
	///
	/// Rejects an escaping `broadcast` reference like [`Self::for_video`].
	pub fn for_video_raw(
		source: &crate::Source,
		name: &str,
		config: &VideoConfig,
		delay: crate::container::Delay,
	) -> Result<Option<Self>, crate::Error> {
		Self::video(source, name, config, delay, None)
	}

	fn video(
		source: &crate::Source,
		name: &str,
		config: &VideoConfig,
		delay: crate::container::Delay,
		transform: Option<VideoTransform>,
	) -> Result<Option<Self>, crate::Error> {
		let media: HangWire = config.try_into()?;
		let Some(target) = Target::of(source, name, config) else {
			return Ok(None);
		};

		check_record(config)?;
		let mut export = Self::new(source, name, target, media, delay);
		export.transform = transform;
		export.description = config.description.as_ref().filter(|b| !b.is_empty()).cloned();
		export.video_codec = Some(config.codec.clone());
		export.video_dimensions = catalog_dimensions(config);
		export.resolve_record_dimensions()?;
		// Pictures from before the start are still decoded for those after it.
		export.clip = crate::catalog::Clip {
			start: None,
			..crate::catalog::Clip::of(config)
		};
		Ok(Some(export))
	}

	/// Subscribe to an audio rendition. Audio has no codec-shape transform;
	/// `description` is taken straight from the catalog.
	///
	/// Rejects an escaping `broadcast` reference like [`Self::for_video`].
	pub fn for_audio(
		source: &crate::Source,
		name: &str,
		config: &AudioConfig,
		delay: crate::container::Delay,
	) -> Result<Option<Self>, crate::Error> {
		let media: HangWire = config.try_into()?;
		let Some(target) = Target::of(source, name, config) else {
			return Ok(None);
		};

		let mut export = Self::new(source, name, target, media, delay);
		export.description = config.description.as_ref().filter(|b| !b.is_empty()).cloned();
		export.clip = crate::catalog::Clip::of(config);
		Ok(Some(export))
	}

	/// Subscribe to a text rendition. Text has no codec-shape transform or description.
	///
	/// Rejects an escaping `broadcast` reference like [`Self::for_video`].
	pub(crate) fn for_text(
		source: &crate::Source,
		name: &str,
		config: &hang::catalog::TextConfig,
		delay: crate::container::Delay,
	) -> Result<Option<Self>, crate::Error> {
		let media = HangWire::new(&config.container, crate::container::Kind::Data)?;
		let Some(target) = Target::of(source, name, config) else {
			return Ok(None);
		};
		// The decoder cuts the cues to the window: a frame says only where its cues arrive.
		Ok(Some(Self::new(source, name, target, media, delay)))
	}

	/// Subscribe to a verbatim `mpegts` stream rendition (SCTE-35, private PES, ...).
	/// No codec-shape transform and no description: the frames are Legacy-framed
	/// verbatim bytes the muxer writes back out as PES or private sections.
	///
	/// Such a rendition has no catalog `broadcast` field, so it always lives on the
	/// catalog broadcast and can never carry an escaping reference.
	pub fn for_stream(
		source: &crate::Source,
		name: &str,
		delay: crate::container::Delay,
	) -> Result<Self, crate::Error> {
		let target = Target {
			path: source.path().clone(),
			track: name.to_string(),
		};
		let media = HangWire::legacy(crate::container::Kind::Data);
		Ok(Self::new(source, name, target, media, delay))
	}

	/// Read a whole-multiplex track as TS packet runs.
	#[cfg(feature = "ts")]
	pub(crate) fn for_mpeg2ts(
		source: &crate::Source,
		name: &str,
		path: moq_net::Path,
		delay: crate::container::Delay,
	) -> Self {
		let target = Target {
			path,
			track: name.to_string(),
		};
		Self::new(source, name, target, HangWire::mpeg2ts(), delay)
	}

	/// A source of rendition `name` reading `target`, with no codec configuration yet.
	fn new(
		source: &crate::Source,
		name: &str,
		target: Target,
		media: HangWire,
		delay: crate::container::Delay,
	) -> Self {
		Self {
			name: name.to_string(),
			source: source.clone(),
			state: target.request(source, media),
			target,
			delay,
			delivery: None,
			transform: None,
			description: None,
			video_codec: None,
			video_dimensions: None,
			absorbed_keyframe: false,
			skips: 0,
			heard: Default::default(),
			markers: 0,
			open: false,
			read: false,
			cuts: 0,
			ends: None,
			received: source.received(name),
			latest: None,
			delivered: None,
			reading: None,
			reached: Reached::default(),
			held: None,
			boundary: None,
			splice: None,
			history: delay.max.is_none(),
			overlapped: false,
			bill: Default::default(),
			clip: Default::default(),
			clipped: false,
		}
	}

	/// Whether this source reads the track `config` names for rendition `name`. A catalog update
	/// that moves the rendition to another track or broadcast needs a new source.
	pub(crate) fn reads(&self, source: &crate::Source, name: &str, config: &impl Reference) -> bool {
		config.track(name) == self.target.track
			&& source
				.resolve_reference(config.broadcast())
				.is_some_and(|path| path == self.target.path)
	}

	/// Carry on from `previous`, the source this rendition read before the catalog moved it to
	/// this source's track, as [`Self::resuming`] does. Its counters run on, the move counting as
	/// a skip that cuts the group `previous` was reading, if any.
	pub(crate) fn continuing(mut self, previous: &ExportSource) -> Self {
		let ends = previous.ends.map_or(0, |(_, count)| count);
		self.skips = previous.skips + ends + 1;
		self.markers = previous.markers + ends;
		self.cuts = previous.cuts + u64::from(previous.open);
		self.resuming(&previous.resume())
	}

	/// Where this source stopped reading, for a later source of the same rendition.
	pub(crate) fn resume(&self) -> Resume {
		// An event held back never went out, so it is still to be read.
		let mark = self.held.as_ref().map_or_else(|| self.mark(), |(_, mark)| *mark);
		Resume {
			target: self.target.clone(),
			cursor: match mark.reading {
				Some(Reading { group, taken, .. }) => Some(Cursor::Within { group, taken }),
				None => mark.delivered.map(Cursor::After),
			},
			latest: mark.latest,
			reached: mark.reached,
		}
	}

	fn mark(&self) -> Mark {
		Mark {
			reading: self.reading,
			delivered: self.delivered,
			latest: self.latest,
			reached: self.reached,
		}
	}

	/// Pick up where an earlier source of this rendition stopped.
	///
	/// On the same track, continue right after the last frame it delivered, so nothing the
	/// publisher cached is replayed: past the group it ended, or within the group it was reading,
	/// which is read again from its start and dropped up to there. The cursor is handed on until
	/// this source delivers a frame of its own. A group that no longer reaches there counts as a
	/// skip that cut it. Another track is new content, and the rendition never goes back in time:
	/// frames are dropped until a sync frame past the latest one delivered. With a max delay it is
	/// read from its live edge, where on a shared clock the first group read may overlap that, but a
	/// later group that still does fails with
	/// [`Error::RenditionRewound`](crate::Error::RenditionRewound). Without one it is read from
	/// where the last track ended, however much of it was published before.
	pub(crate) fn resuming(mut self, resume: &Resume) -> Self {
		if resume.target == self.target {
			self.start().floor = match resume.cursor {
				Some(Cursor::After(group)) => Bound::Excluded(group),
				Some(Cursor::Within { group, .. }) => Bound::Included(group),
				None => Bound::Unbounded,
			};
			self.start().reached = resume.reached;
			self.reached = resume.reached;
			match resume.cursor {
				Some(Cursor::After(group)) => self.delivered = Some(group),
				Some(Cursor::Within { group, taken }) => {
					self.delivered = Some(group);
					self.reading = Some(Reading {
						group,
						taken,
						replay: taken,
					});
				}
				None => {}
			}
		} else {
			if self.delay.max.is_some() {
				self.start().join = Join::Live;
			}
			self.splice = resume.latest.map(|read| Splice {
				read: Some(read),
				..Default::default()
			});
		}
		self.latest = resume.latest;
		self
	}

	/// Leave out media from before `at`, when the catalog listed this rendition. `None` leaves
	/// nothing out.
	pub(crate) fn listed(mut self, at: Option<Duration>) -> Self {
		if at.is_some() {
			let read = self.latest;
			let splice = self.splice.get_or_insert_default();
			splice.at = at;
			splice.read = read;
		}
		self
	}

	/// Take over from the source this one [continues](Self::continuing) or [resumes](Self::resuming),
	/// which the catalog replaced `at` this instant. A group already open there is read from its
	/// start, so none is lost to a stamp a little late, unless nothing was read before it.
	pub(crate) fn replacing(self, at: Option<Duration>) -> Self {
		match self.latest {
			Some(_) => self.around(at),
			None => self.listed(at),
		}
	}

	/// Start at the group holding the instant `at`. `None` leaves nothing out.
	pub(crate) fn around(mut self, at: Option<Duration>) -> Self {
		if at.is_some() {
			let read = self.latest;
			let splice = self.splice.get_or_insert_default();
			splice.read = read;
			splice.replaced = at;
		}
		self
	}

	/// Leave out media up to `read`, the latest time a source of another output track delivered.
	pub(crate) fn past(mut self, read: Duration) -> Self {
		self.latest = Some(read);
		self
	}

	/// Start at the newest group, the live edge, rather than the oldest one the max delay still
	/// reaches. The subscription joins at the edge too, so no hop spends its path on groups this
	/// reader skips. A zero budget has every hop drop each group a newer one supersedes, so the
	/// reader holds the subscription at the group it starts on at once, which recovers those.
	pub fn live(mut self) -> Self {
		self.start().join = Join::Live;
		self
	}

	/// Start at the oldest group held and skip none, whatever the delay, until [`Self::set_delay`].
	pub(crate) fn oldest(mut self) -> Self {
		self.start().join = Join::Oldest;
		self.history = false;
		self.delay = crate::container::Delay::default().with_max(None);
		self
	}

	/// Skip groups at `delay` from here on, keeping where this source started.
	pub(crate) fn set_delay(&mut self, delay: crate::container::Delay) {
		self.delay = delay;
		if let SourceState::Active(active) = &mut self.state {
			active.consumer.set_delay(delay);
		}
	}

	/// The latest presentation time delivered, here or by the source this one resumes.
	pub(crate) fn latest(&self) -> Option<Duration> {
		// An event held back never went out.
		(self.held.as_ref()).map_or(self.latest, |(_, mark)| mark.latest)
	}

	/// The presentation time of an event held at a catalog boundary, if it is a media event.
	/// Unlike [`Self::latest`], this includes the frame that has not gone out yet. Exporters use
	/// it to establish a caption origin without waiting for a source whose first frame is already
	/// available behind the boundary.
	pub(crate) fn pending_latest(&self) -> Option<Duration> {
		let (event, _) = self.held.as_ref()?;
		match event {
			Event::Frame { frame, .. } => crate::container::time(frame.timestamp),
			Event::FrameEnd { end, .. } => crate::container::time(*end),
			Event::GroupEnd | Event::Cut { .. } => None,
		}
	}

	/// Ask for groups in `order` and skip at `delay`, independently of the subscription's join.
	pub(crate) fn delivery(mut self, delay: crate::container::Delay, order: moq_net::track::Order) -> Self {
		self.delivery = Some((delay, order));
		self
	}

	/// The subscription options a builder sets. Each builder consumes a source no poll has
	/// moved out of [`SourceState::Requesting`], since only the constructors hand one out.
	fn start(&mut self) -> &mut Start {
		match &mut self.state {
			SourceState::Requesting(requesting) => &mut requesting.start,
			_ => unreachable!("configured after polling"),
		}
	}

	/// The group start of the last frame read, or None until the subscription resolves.
	/// Meaningful only once a frame was read.
	pub(crate) fn group(&self) -> Option<u64> {
		match &self.state {
			SourceState::Active(active) => Some(active.consumer.group()),
			_ => None,
		}
	}

	/// What counts the payload of a frame read here once the export emits it: nothing unless
	/// the source is [billed](crate::Source::bill), since the read counted it then.
	pub(crate) fn bill(&self) -> moq_net::stats::Bill {
		self.bill.clone()
	}

	/// Gaps and declared ends this source has advanced past.
	pub fn skips(&self) -> u64 {
		self.skips
	}

	/// What the upstream delivery said of the frame last handed out: whether a frame read since
	/// the one before it opened an upstream group, and whether the upstream skipped media (an
	/// expired or lost group, not a declared end, a restart, or a move). Taken once per frame.
	pub(crate) fn take_heard(&mut self) -> crate::jitter::Delivered {
		std::mem::take(&mut self.heard)
	}

	/// Whether media before the event last read may have been lost, as [`Consumer::take_missed`] says.
	pub(crate) fn take_missed(&mut self) -> bool {
		match &mut self.state {
			SourceState::Active(active) => active.consumer.take_missed(),
			_ => false,
		}
	}

	/// How far the last group read through presents, which a declared end can put past its frames.
	pub(crate) fn group_end(&self) -> Option<Duration> {
		self.reached.end()
	}

	/// Whether any frame was read, even one that never came out as an [`Event::Frame`].
	pub(crate) fn read(&self) -> bool {
		self.read
	}

	/// The resolved codec-config record, if available.
	pub fn description(&self) -> Option<&Bytes> {
		self.description.as_ref()
	}

	/// Refresh a catalog-derived record after the catalog entry changes.
	///
	/// Returns false when this source was described from the catalog and the new
	/// entry no longer carries everything that record needs. The previous record
	/// is left in place so the caller can fail the export against it.
	pub(crate) fn note_catalog(&mut self, config: &VideoConfig) -> bool {
		if !matches!(self.transform, Some(VideoTransform::InBand(_))) {
			return true;
		}
		match annexb_catalog_record(config) {
			Some(record) => {
				self.description = Some(record);
				true
			}
			None => false,
		}
	}

	/// Declared ends this source has advanced past.
	pub fn markers(&self) -> u64 {
		self.markers
	}

	/// Gaps that lost the rest of a group this source had begun delivering, rather than whole
	/// groups after one that ended.
	pub fn cuts(&self) -> u64 {
		self.cuts
	}

	/// True if the codec config is resolved (either present in the catalog,
	/// no transform attached, or the transform has built its record).
	pub fn header_ready(&self) -> bool {
		self.transform.is_none() || self.description.is_some()
	}

	/// Combine the latest catalog config with geometry resolved from codec data.
	pub fn video_config(&self, config: &VideoConfig) -> Option<VideoConfig> {
		if catalog_dimensions(config).is_some() {
			return Some(config.clone());
		}

		let (width, height) = self.video_dimensions?;
		let mut config = config.clone();
		config.coded_width = Some(width);
		config.coded_height = Some(height);
		Some(config)
	}

	/// True when this codec is unsupported or has enough geometry to build a video header.
	pub fn video_geometry_ready(&self, config: &VideoConfig) -> bool {
		!matches!(
			config.codec,
			VideoCodec::H264(_) | VideoCodec::H265(_) | VideoCodec::VP8 | VideoCodec::VP9(_) | VideoCodec::AV1(_)
		) || self.video_config(config).is_some()
	}

	/// Pull the next normalized frame.
	///
	/// Parameter-only frames (SPS/PPS-only inputs to the Avc3 transform) are
	/// absorbed and the next frame is polled. Returns `Ready(None)` at
	/// end-of-track.
	#[cfg(test)]
	pub fn poll_read(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Frame>>> {
		loop {
			match ready!(self.poll_event(waiter))? {
				Some(Event::Frame { frame, .. }) => return Poll::Ready(Ok(Some(frame))),
				Some(Event::GroupEnd | Event::FrameEnd { .. } | Event::Cut { .. }) => continue,
				None => return Poll::Ready(Ok(None)),
			}
		}
	}

	/// Receive group handles and wait for all input bytes while frame delivery is backpressured.
	pub fn poll_received(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match &mut self.state {
			SourceState::Active(active) => active.consumer.poll_received(waiter),
			SourceState::Ended | SourceState::Lost => Poll::Ready(()),
			_ => Poll::Pending,
		}
	}

	/// [`Self::poll_event`] up to `cutoff`, when the next catalog update takes effect, holding back
	/// what comes after it until a later cutoff is asked: audio from the first frame there, and video
	/// from the first keyframe, so an open GOP is finished. Pending once it holds one, as
	/// [`Self::gated`] then says.
	pub(crate) fn poll_until(
		&mut self,
		cutoff: Option<Duration>,
		waiter: &kio::Waiter,
	) -> Poll<crate::Result<Option<Event>>> {
		let mark = match &self.held {
			Some((_, mark)) => *mark,
			None => self.mark(),
		};
		let Some(event) = ready!(self.poll_event(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		if cutoff.is_some_and(|cutoff| self.gates(&event, cutoff)) {
			self.held = Some((event, mark));
			return Poll::Pending;
		}
		match &event {
			Event::Frame { .. } => self.boundary = None,
			Event::FrameEnd { end, .. } => self.boundary = self.boundary.max(crate::container::time(*end)),
			Event::GroupEnd | Event::Cut { .. } => self.boundary = self.boundary.max(self.latest),
		}
		Poll::Ready(Ok(Some(event)))
	}

	/// Whether `event` belongs after `cutoff`.
	fn gates(&self, event: &Event, cutoff: Duration) -> bool {
		let at = match event {
			Event::Frame { frame, .. } if frame.keyframe || self.video_codec.is_none() => frame.timestamp,
			Event::FrameEnd { end, opens: true } => *end,
			// It times the last picture before the cutoff.
			Event::Frame { .. } | Event::FrameEnd { .. } | Event::GroupEnd | Event::Cut { .. } => return false,
		};
		crate::container::time(at).is_some_and(|at| at >= cutoff)
	}

	/// Whether everything before `cutoff` was read.
	pub(crate) fn gated(&self, cutoff: Duration) -> bool {
		self.held.is_some() || self.boundary >= Some(cutoff)
	}

	/// Hand `event`, the last one read, out again on the next poll.
	pub(crate) fn unread(&mut self, event: Event) {
		// Only a source that goes on reading takes an event back, so where it stood does not matter.
		self.held = Some((event, self.mark()));
	}

	/// A request has reached the subscription step, past waiting for a broadcast.
	pub(crate) fn awaiting_answer(&self) -> bool {
		matches!(&self.state, SourceState::Requesting(request) if !matches!(request.subscribing, Opening::Unasked))
	}

	/// Whether the resolved subscription still has media to deliver.
	pub(crate) fn in_flight(&mut self, waiter: &kio::Waiter) -> bool {
		matches!(self.state, SourceState::Active(_)) && !self.caught_up(waiter)
	}

	/// Whether a pending read waits on media yet to be published, having read everything up to
	/// the publisher's largest, or nothing is left to read. Wakes `waiter` once a `false` may
	/// change.
	pub(crate) fn caught_up(&mut self, waiter: &kio::Waiter) -> bool {
		if self.held.is_some() {
			return false;
		}
		match &mut self.state {
			SourceState::Requesting(_) => false,
			SourceState::Active(active) => active.consumer.caught_up(waiter),
			SourceState::Ended | SourceState::Lost => true,
		}
	}

	/// Read normalized media or a clean group boundary.
	pub fn poll_event(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Event>>> {
		if let Some((event, _)) = self.held.take() {
			return Poll::Ready(Ok(Some(event)));
		}
		loop {
			let event = ready!(self.poll_track(waiter))?;
			match &event {
				Some(Event::Frame { frame, .. }) => {
					// Pictures inside the window may reference one past its end, so video stops at a keyframe.
					self.clipped |= frame.keyframe && self.video_codec.is_some() && self.clip.passes(frame.timestamp);
					let passes = self.video_codec.is_none() && self.clip.passes(frame.timestamp);
					if self.clipped || passes || self.clip.precedes(frame.timestamp) {
						continue;
					}
					if !self.spliced(frame)? {
						continue;
					}
					let at = Duration::try_from(frame.timestamp)?;
					self.latest = Some(self.latest.map_or(at, |latest| latest.max(at)));
				}
				Some(Event::FrameEnd { end, .. })
					if self.clipped || self.video_codec.is_none() && self.clip.cuts(*end) =>
				{
					continue;
				}
				// The boundaries of frames the splice dropped.
				Some(_) if self.splice.is_some() => continue,
				_ => {}
			}
			return Poll::Ready(Ok(event));
		}
	}

	/// Count a frame or end read in `group` as delivered, returning whether it is new rather than
	/// one the source this one resumes already delivered, which the same group carries again. A
	/// resumed group that no longer reaches past those counts as a skip that cut it.
	fn fresh(&mut self, group: u64) -> bool {
		match &mut self.reading {
			Some(reading) if reading.group == group && reading.replay > 0 => {
				reading.replay -= 1;
				return false;
			}
			Some(reading) if reading.group == group => reading.taken += 1,
			reading => {
				if reading.is_some_and(|reading| reading.replay > 0) {
					self.skips += 1;
					self.cuts += 1;
				}
				*reading = Some(Reading {
					group,
					taken: 1,
					replay: 0,
				});
			}
		}
		self.delivered = Some(group);
		true
	}

	/// Whether this source, [continuing](Self::continuing) another, read media the other had
	/// already reached.
	pub(crate) fn overlapped(&self) -> bool {
		self.overlapped
	}

	/// Whether `frame` goes out, rather than being dropped as media the previous track of a
	/// [continued](Self::continuing) rendition already covered.
	fn spliced(&mut self, frame: &Frame) -> crate::Result<bool> {
		let group = self.group();
		let sync = frame.keyframe || self.video_codec.is_none();
		let Some(splice) = self.splice.as_mut() else {
			return Ok(true);
		};
		let at = Duration::try_from(frame.timestamp)?;
		if sync && splice.passed(at) {
			self.splice = None;
			return Ok(true);
		}
		self.overlapped = true;
		// A recording is read from before the splice, however many groups that is.
		let Some(read) = splice.read.filter(|_| !self.history) else {
			return Ok(false);
		};
		let first = *splice.group.get_or_insert_with(|| group.unwrap_or_default());
		if frame.keyframe && group != Some(first) {
			return Err(crate::Error::RenditionRewound {
				rendition: self.name.clone(),
				start: at,
				read,
			});
		}
		Ok(false)
	}

	/// Read the track's normalized media or a clean group boundary.
	fn poll_track(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Event>>> {
		// Resolve a cross-broadcast reference into a broadcast, then the subscription, before
		// reading any frames.
		while let SourceState::Requesting(requesting) = &mut self.state {
			let Requesting {
				binding,
				start,
				subscribing,
				placed,
			} = &mut **requesting;
			// A reference that cannot resolve fails the export.
			ready!(binding.poll_broadcast(waiter))?;
			let mut track = match subscribing {
				Opening::Answering(track) => {
					// A failed answer is the track's, which the first read reports.
					let _ = ready!(track.poll_answered(waiter));
					let Opening::Answering(track) = std::mem::replace(subscribing, Opening::Unasked) else {
						unreachable!("just matched Answering");
					};
					*track
				}
				Opening::Asked(opening) => {
					let track = match opening.poll_ok(waiter) {
						Poll::Ready(Ok((_, track))) => track,
						Poll::Ready(Err(err)) => return self.lose(err),
						Poll::Pending => return Poll::Pending,
					};
					let moves = self.history && !*placed && self.splice.is_some() && track.info().timescale.is_some();
					if moves {
						*subscribing = Opening::Answering(Box::new(track));
						continue;
					}
					track
				}
				Opening::Unasked => {
					// A live start reads from the newest group, so it joins there: history behind the
					// edge would only be skipped, after crowding out the newest group on a narrow path.
					let delay = match start.join {
						Join::Live => crate::container::Delay::default(),
						Join::Delay | Join::Oldest => self.delay,
					};
					// Drain a buffered join in playback order before its oldest group expires.
					// A live reader needs fresh groups first to keep up on a congested path.
					let order = match self.delivery {
						Some((_, order)) => order,
						None => delay.order(),
					};
					let range = match start.join {
						// A live join rather than history, so a later max delay still reaches it.
						Join::Oldest => {
							moq_net::track::Range::from(moq_net::track::Start::Live { min: None, max: None })
						}
						Join::Delay | Join::Live => floor_range(start.floor, delay),
					};
					let range = range.with_order(order);
					let subscription = self.source.subscription(delay.subscription(range.into()));
					let opening = binding.subscribe(&self.target.track, subscription).into_inner();
					*subscribing = Opening::Asked(Box::new(opening));
					continue;
				}
			};
			let history = self.history;
			let scale = track.info().timescale;
			if let Some(splice) = &mut self.splice
				&& scale.is_none()
			{
				// No start can name the group holding an instant, so leave out what comes before it.
				splice.at = splice.at.max(splice.replaced.take());
			}
			// Ask for nothing the splice leaves out, now that the answer gave the scale a start is in.
			if history
				&& !std::mem::replace(placed, true)
				&& let Some(splice) = &self.splice
				&& let Some(from) = splice.read.max(splice.at).max(splice.replaced)
				&& let Some(scale) = scale
			{
				let from =
					u64::try_from(from.as_nanos() * u128::from(scale.as_u64()) / 1_000_000_000).unwrap_or(u64::MAX);
				let from = match start.floor {
					Bound::Included(group) | Bound::Excluded(group) => from.max(group),
					Bound::Unbounded => from,
				};
				let mut subscription = track.subscription();
				for range in &mut subscription.ranges {
					range.start = moq_net::track::Start::Time(from);
				}
				if track.update(subscription.clone()).is_err() {
					// The track ended, which fixed what this one reads: another starts there.
					let opening = binding.subscribe(&self.target.track, subscription).into_inner();
					*subscribing = Opening::Asked(Box::new(opening));
					continue;
				}
			}
			let priority = self.source.control(track.control())?;
			let SourceState::Requesting(requesting) = std::mem::replace(&mut self.state, SourceState::Ended) else {
				unreachable!("just matched Requesting");
			};
			let Start {
				media,
				join,
				floor,
				reached,
			} = requesting.start;
			let bill = match self.source.billed() {
				true => track.bill(),
				false => Default::default(),
			};
			let opaque = media.is_mpeg2ts() && track.info().timescale.is_none();
			let mut delay = self.delivery.map_or(self.delay, |(delay, _)| delay);
			if floor != Bound::Unbounded {
				// It starts where the last one stopped, however far behind that has fallen.
				delay = crate::container::Delay::default().with_max(delay.max);
			}
			let consumer = Consumer::new(track, media)
				.continuing(reached)
				.skipping_at(delay)
				.with_opaque_groups(opaque);
			let consumer = match self.delivery {
				// Its muxer releases against its own clock, so what it starts behind it stays behind.
				Some(_) => consumer,
				None => consumer.unpaced(),
			};
			// The floor is local to this reader: the subscription keeps its live budget.
			let consumer = match floor {
				Bound::Included(group) => consumer.floored(group),
				Bound::Excluded(group) => consumer.floored(group.saturating_add(1)),
				Bound::Unbounded => consumer,
			};
			let consumer = match join {
				// Joined at the latest group alone, and kept to the max delay from there.
				Join::Live => consumer.live().reaching(self.delay.max),
				Join::Delay | Join::Oldest => consumer,
			};
			self.bill = bill;
			self.state = SourceState::Active(Box::new(Active {
				consumer,
				_priority: priority,
			}));
		}

		loop {
			// Scope the consumer borrow to the poll so `self.transform` /
			// `self.refresh_description` can borrow `self` afterwards.
			let (frame, arrived, fresh) = {
				let SourceState::Active(active) = &mut self.state else {
					return Poll::Ready(Ok(None));
				};
				let consumer = &mut active.consumer;
				// Only the track's own end ends the rendition: a publisher going offline with the
				// track unfinished aborted it.
				let item = match consumer.poll_item(waiter) {
					Poll::Ready(Ok(item)) => item,
					Poll::Ready(Err(err)) if consumer.lost() => return self.lose(err),
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => return Poll::Pending,
				};
				match item {
					Some(Item::Frame { group, frame, arrived }) => {
						if self.ends.is_some_and(|(end_group, _)| end_group != group) {
							self.finish_ends();
						}
						self.open = true;
						self.read = true;
						// Past what was delivered of a group, here or by the source this one resumes, so a
						// group it replays opens nothing.
						self.heard.opens |= self.delivered != Some(group);
						let fresh = self.fresh(group);
						if fresh {
							self.received.frame(frame.timestamp, frame.payload.len());
						}
						(frame, arrived, fresh)
					}
					Some(Item::Gap { timestamp, duration }) => {
						// Say what the export never receives and where.
						tracing::warn!(
							track = consumer.name(),
							at = ?timestamp,
							skipped = ?duration,
							"media skipped upstream; resuming at the next group"
						);
						self.finish_ends();
						self.reading = None;
						self.skips += 1;
						self.heard.gap = true;
						self.cuts += u64::from(std::mem::take(&mut self.open));
						return Poll::Ready(Ok(Some(Event::GroupEnd)));
					}
					Some(Item::End { group, end }) => {
						if self.ends.is_some_and(|(end_group, _)| end_group != group) {
							self.finish_ends();
						}
						if !self.fresh(group) {
							continue;
						}
						self.ends.get_or_insert((group, 0)).1 += 1;
						return Poll::Ready(Ok(Some(Event::FrameEnd { end, opens: true })));
					}
					Some(Item::FrameEnd(end)) => {
						let group = consumer.group();
						if !self.fresh(group) {
							continue;
						}
						return Poll::Ready(Ok(Some(Event::FrameEnd { end, opens: false })));
					}
					Some(Item::GroupEnd) => {
						let reached = consumer.reached();
						self.finish_ends();
						self.reading = None;
						self.open = false;
						self.reached = reached;
						return Poll::Ready(Ok(Some(Event::GroupEnd)));
					}
					// The skip is counted with the gap the next group reads. The cursor stays within
					// the group: a resumption may still find the rest of it.
					Some(Item::Cut { observed }) => {
						self.finish_ends();
						self.cuts += u64::from(std::mem::take(&mut self.open));
						return Poll::Ready(Ok(Some(Event::Cut { observed })));
					}
					None => return self.end(),
				}
			};

			let Some(transform) = self.transform.as_mut() else {
				self.resolve_frame_dimensions(&frame.payload)?;
				if !fresh {
					continue;
				}
				return Poll::Ready(Ok(Some(Event::Frame { frame, arrived })));
			};

			// Spent on the next emitted frame even when that frame is a keyframe itself.
			let keyframe = std::mem::take(&mut self.absorbed_keyframe) | frame.keyframe;
			match transform.transform(frame.payload.clone(), keyframe)? {
				None => {
					// Parameter set absorbed by the transform. Refresh the
					// resolved description (it may have just become available)
					// and pull the next frame.
					self.absorbed_keyframe = keyframe;
					self.refresh_description()?;
					continue;
				}
				Some(payload) => {
					self.refresh_description()?;
					// A replayed frame still passes the transform, which rebuilds the codec config
					// from the group's in-band parameter sets, and the geometry from them.
					if !fresh {
						continue;
					}
					let frame = Frame {
						payload,
						keyframe,
						..frame
					};
					return Poll::Ready(Ok(Some(Event::Frame { frame, arrived })));
				}
			}
		}
	}

	/// Release a replaced identity's subscription while keeping its resolved metadata.
	pub(crate) fn stop(&mut self) {
		self.finish_ends();
		self.state = SourceState::Ended;
	}

	/// End the rendition at its track's end, once what it delivered is read.
	fn end(&mut self) -> Poll<crate::Result<Option<Event>>> {
		self.stop();
		Poll::Ready(Ok(None))
	}

	/// Fail the rendition with its track's own error, which [`Self::lost`] then tells apart from
	/// the export's own errors.
	fn lose(&mut self, err: crate::Error) -> Poll<crate::Result<Option<Event>>> {
		self.stop();
		self.state = SourceState::Lost;
		Poll::Ready(Err(err))
	}

	/// Whether the error this source returned was its track failing, which ends only this
	/// rendition: a publisher that loses a source may list a replacement for it.
	pub(crate) fn lost(&self) -> bool {
		matches!(self.state, SourceState::Lost)
	}

	fn finish_ends(&mut self) {
		if let Some((_, count)) = self.ends.take() {
			self.skips += count;
			self.markers += count;
		}
	}

	fn refresh_description(&mut self) -> crate::Result<()> {
		// Track the transform's record even after it is first set: a mid-stream
		// reconfiguration rebuilds the avcC/hvcC with a new parameter set, and the
		// muxer re-injects from this on every keyframe, so a stale record would
		// carry superseded SPS/PPS.
		if let Some(transform) = self.transform.as_ref()
			&& let Some(d) = transform.codec_private()
			&& self.description.as_ref() != Some(d)
		{
			self.description = Some(d.clone());
			self.resolve_record_dimensions()?;
		}
		Ok(())
	}

	/// Read the picture size off a new record, unless one is known.
	fn resolve_record_dimensions(&mut self) -> crate::Result<()> {
		if let (None, Some(codec), Some(record)) = (self.video_dimensions, &self.video_codec, &self.description) {
			self.video_dimensions = record_dimensions(codec, record)?;
		}
		Ok(())
	}

	/// Read the picture size off a frame, unless one is known.
	fn resolve_frame_dimensions(&mut self, payload: &[u8]) -> crate::Result<()> {
		if let (None, Some(codec)) = (self.video_dimensions, &self.video_codec) {
			self.video_dimensions = frame_dimensions(codec, payload)?;
		}
		Ok(())
	}
}

/// Refuse a rendition whose avcC or hvcC carries more parameter sets than a track may keep, before
/// an export repeats them, whether or not the export parses the record.
pub(crate) fn check_record(config: &VideoConfig) -> crate::Result<()> {
	let codec = match &config.codec {
		VideoCodec::H264(_) => InBandCodec::H264,
		VideoCodec::H265(_) => InBandCodec::H265,
		_ => return Ok(()),
	};
	Ok(codec.check_record(config.description.as_deref().unwrap_or_default())?)
}

pub(crate) fn catalog_dimensions(config: &VideoConfig) -> Option<(u32, u32)> {
	let dimensions = (config.coded_width?, config.coded_height?);
	(dimensions.0 > 0 && dimensions.1 > 0).then_some(dimensions)
}

/// The picture size an avcC or hvcC states, and `None` for any other record. It parses all of the
/// record, so a caller asks once for each.
pub(crate) fn record_dimensions(codec: &VideoCodec, record: &[u8]) -> crate::Result<Option<(u32, u32)>> {
	Ok(match codec {
		VideoCodec::H264(_) => catalog_dimensions(&crate::codec::h264::config(record)?),
		VideoCodec::H265(_) => catalog_dimensions(&crate::codec::h265::config(record)?),
		_ => None,
	})
}

/// The picture size a VP8, VP9 or AV1 keyframe states, and `None` for a frame of any other codec,
/// whose record states it ([`record_dimensions`]).
pub(crate) fn frame_dimensions(codec: &VideoCodec, payload: &[u8]) -> crate::Result<Option<(u32, u32)>> {
	let dimensions = match codec {
		VideoCodec::VP8 if !payload.is_empty() => crate::codec::vp8::FrameHeader::parse(payload)?
			.dimensions
			.map(|(width, height)| (u32::from(width), u32::from(height))),
		VideoCodec::VP9(_) if !payload.is_empty() => crate::codec::vp9::config_from_keyframe(payload)?
			.as_ref()
			.and_then(catalog_dimensions),
		VideoCodec::AV1(_) if !payload.is_empty() => crate::codec::av1::dimensions(payload)?,
		_ => None,
	};

	Ok(dimensions.filter(|(width, height)| *width > 0 && *height > 0))
}

/// The picture size the last (for H.265, base-layer) SPS in a length-prefixed sample declares, for an H.264 or H.265 track
/// that keeps its parameter sets in band beside its config record (avc3, hev1): the record fixes the
/// NAL length size, while any keyframe may redefine the size. `None` for any other track, or a
/// sample carrying no SPS.
pub(crate) fn in_band_dimensions(
	codec: &VideoCodec,
	description: &[u8],
	payload: &[u8],
) -> crate::Result<Option<(u32, u32)>> {
	let (h265, length_size) = match codec {
		VideoCodec::H264(h264) if h264.in_band => (false, crate::codec::h264::avcc_params(description)?.0),
		VideoCodec::H265(h265) if h265.in_band => (true, crate::codec::h265::hvcc_params(description)?.0),
		_ => return Ok(None),
	};
	let is_sps = |nal: &[u8]| match h265 {
		false => nal[0] & 0x1f == 7,
		true => (nal[0] >> 1) & 0x3f == 33 && crate::codec::h265::is_base_layer(nal),
	};
	let Some(sps) = crate::codec::annexb::length_prefixed_nals(payload, length_size)?
		.map_while(|nal| nal.ok())
		.filter(|nal| !nal.is_empty() && is_sps(nal))
		.last()
	else {
		return Ok(None);
	};
	let size = match h265 {
		false => crate::codec::h264::Sps::parse(sps)
			.ok()
			.map(|sps| (sps.coded_width, sps.coded_height)),
		true => crate::codec::h265::sps_size(sps),
	};
	Ok(size.filter(|(width, height)| *width > 0 && *height > 0))
}

/// An avcC or hvcC derived from the catalog codec string, when that string and
/// the catalog dimensions are everything the fMP4 sample entry needs.
///
/// CMAF keeps the init segment it was declared with. A catalog that already
/// carries a description, or that omits dimensions, stays on the path that
/// waits for parameter sets in the bitstream.
fn annexb_catalog_record(config: &VideoConfig) -> Option<Bytes> {
	if !matches!(
		config.container,
		Container::Legacy | Container::Loc | Container::Raw | Container::Cts
	) {
		return None;
	}
	if config
		.description
		.as_ref()
		.is_some_and(|description| !description.is_empty())
	{
		return None;
	}
	catalog_dimensions(config)?;
	match &config.codec {
		VideoCodec::H264(h264) => crate::codec::h264::catalog_avcc(h264),
		VideoCodec::H265(h265) => crate::codec::h265::catalog_hvcc(h265),
		_ => None,
	}
}

/// Build a video transform for an Annex-B source, or `None` if the catalog
/// already provides an out-of-band description.
pub(crate) fn build_video_transform(config: &VideoConfig) -> Option<VideoTransform> {
	let needs_transform = config.description.as_ref().map(|d| d.is_empty()).unwrap_or(true);
	if !needs_transform {
		return None;
	}
	match &config.codec {
		VideoCodec::H264(_) => Some(VideoTransform::Avc1(Avc1::new())),
		VideoCodec::H265(_) => Some(VideoTransform::Hvc1(Hvc1::new())),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use crate::container::test_util::Lazy;
	use hang::catalog::{AudioCodec, Container, H264};
	use moq_net::path::Relative;

	use super::*;
	use crate::container::test_util::Live;

	fn video(broadcast: Option<&str>) -> VideoConfig {
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		config.container = Container::Legacy;
		config.broadcast = broadcast.map(|rel| Relative::new(rel).unwrap());
		config
	}

	fn audio(broadcast: Option<&str>) -> AudioConfig {
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = Container::Legacy;
		config.broadcast = broadcast.map(|rel| Relative::new(rel).unwrap());
		config
	}

	/// A rendition whose `broadcast` escapes the root is skipped, rather than resolving
	/// against whatever broadcast the clamped path lands on. The test origin serves every
	/// path it is asked for, so a clamped request would happily resolve.
	#[tokio::test(start_paused = true)]
	async fn escaping_reference_skips_the_rendition() {
		let live = Live::avc3();
		let source = live.source().await;
		let delay = crate::container::Delay::default();

		let escaping = |result: Result<Option<ExportSource>, crate::Error>, what: &str| match result {
			Ok(None) => {}
			Err(err) => panic!("{what} failed instead of being skipped: {err:?}"),
			Ok(Some(_)) => panic!("{what} should not resolve"),
		};

		// A reference resolves against the catalog's parent, and the source is rooted at a
		// single-segment path, so its parent is the root and any `..` walks above it.
		for reference in ["..", "../source", "../../elsewhere"] {
			let config = video(Some(reference));
			escaping(ExportSource::for_video(&source, "video", &config, delay), reference);
			escaping(ExportSource::for_video_raw(&source, "video", &config, delay), reference);
			escaping(
				ExportSource::for_audio(&source, "audio", &audio(Some(reference)), delay),
				reference,
			);
		}
	}

	/// A legal reference still resolves, as does an absent or empty one (the catalog's own
	/// broadcast). A lone `.` names the parent, which here is the root.
	#[tokio::test(start_paused = true)]
	async fn legal_reference_keeps_the_rendition() {
		let live = Live::avc3();
		let source = live.source().await;
		let delay = crate::container::Delay::default();

		for reference in [None, Some(""), Some("./source"), Some("sub"), Some(".")] {
			ExportSource::for_video(&source, "video", &video(reference), delay)
				.unwrap_or_else(|err| panic!("{reference:?} should keep the rendition: {err:?}"))
				.unwrap_or_else(|| panic!("{reference:?} should keep the rendition"));
			ExportSource::for_audio(&source, "audio", &audio(reference), delay)
				.unwrap_or_else(|err| panic!("{reference:?} should keep the rendition: {err:?}"))
				.unwrap_or_else(|| panic!("{reference:?} should keep the rendition"));
		}
	}

	/// A sibling rendition's first announcement starts it and a replacement is never read. Its
	/// publisher going offline is not its end: the track still delivers until it finishes.
	#[tokio::test(start_paused = true)]
	async fn a_sibling_rendition_starts_late_and_ends_with_its_track() {
		use std::time::Duration;

		use crate::container::test_util::raw_frame;

		let origin = crate::source::produce_origin();
		let _catalog = origin.route("a/pub", Default::default()).unwrap();
		tokio::task::yield_now().await;
		let source = crate::source::resolved(&origin, "a/pub").await;
		let config = audio(Some("./source"));
		let mut export = ExportSource::for_audio(
			&source,
			"audio",
			&config,
			crate::container::Delay::default().with_max(Duration::from_secs(10)),
		)
		.unwrap()
		.unwrap();
		let mut read = async || {
			kio::clock::timeout(Duration::from_millis(100), kio::wait(|waiter| export.poll_read(waiter)))
				.await
				.ok()
				.map(|frame| frame.unwrap().map(|frame| frame.timestamp.as_micros().unwrap()))
		};
		let wire = || HangWire::legacy(crate::container::Kind::Audio);
		let info = || hang::container::track_info(hang::catalog::PRIORITY.audio);

		assert_eq!(read().await, None, "nothing announces the sibling yet");
		let old = origin.route("a/source", Default::default()).unwrap();
		let mut track = crate::container::Producer::new(old.broadcast().create_track("audio", info()).unwrap(), wire());
		track.write(raw_frame(0, b"old", true)).unwrap();
		assert_eq!(read().await, Some(Some(0)), "the late announcement starts it");

		let new = origin.route("a/source", Default::default()).unwrap();
		let mut replacement =
			crate::container::Producer::new(new.broadcast().create_track("audio", info()).unwrap(), wire());
		replacement.write(raw_frame(1_000_000, b"new", true)).unwrap();
		track.write(raw_frame(24_000, b"old", true)).unwrap();
		assert_eq!(read().await, Some(Some(24_000)), "the replacement is never read");

		drop(old);
		track.write(raw_frame(48_000, b"old", true)).unwrap();
		assert_eq!(read().await, Some(Some(48_000)), "going offline is not the end");
		assert_eq!(read().await, None, "nor does it end the track");
		let _finished = track.finish().unwrap();
		assert_eq!(read().await, Some(None), "the track's end ends the rendition");
		drop((replacement, new));
	}

	/// A sibling's failure fails its rendition, whether its media is malformed or its producers
	/// went away unfinished, and whether or not its publisher went offline first: only the
	/// track's own end ends the rendition.
	#[tokio::test(start_paused = true)]
	async fn a_sibling_failure_fails_the_rendition() {
		use std::time::Duration;

		for (failure, offline) in [
			("malformed", false),
			("malformed", true),
			("dropped", false),
			("dropped", true),
		] {
			let origin = crate::source::produce_origin();
			let _catalog = origin.route("a/pub", Default::default()).unwrap();
			tokio::task::yield_now().await;
			let source = crate::source::resolved(&origin, "a/pub").await;
			let config = audio(Some("./source"));
			let mut export = ExportSource::for_audio(
				&source,
				"audio",
				&config,
				crate::container::Delay::default().with_max(Duration::from_secs(10)),
			)
			.unwrap()
			.unwrap();

			let sibling = origin.route("a/source", Default::default()).unwrap();
			let track = sibling
				.broadcast()
				.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			// Subscribe before anything is written, so the failure and the publisher's leaving arrive
			// together.
			let settle = kio::clock::timeout(Duration::from_millis(100), kio::wait(|waiter| export.poll_read(waiter)));
			assert!(settle.await.is_err(), "nothing is written yet");
			let sibling = match offline {
				true => {
					drop(sibling);
					None
				}
				false => Some(sibling),
			};
			let mut group = Lazy::new(&track);
			let held = match failure {
				"malformed" => {
					// An empty Legacy audio frame is malformed.
					group
						.write_frame(moq_net::Timestamp::from_micros(0).unwrap(), bytes::Bytes::new())
						.unwrap();
					Some((group, track))
				}
				_ => {
					drop((group, track));
					None
				}
			};

			let read = kio::clock::timeout(Duration::from_secs(1), kio::wait(|waiter| export.poll_read(waiter)))
				.await
				.expect("the read settles");
			assert!(
				read.is_err(),
				"{failure} offline={offline}: {:?}",
				read.map(|frame| frame.map(|frame| frame.timestamp))
			);
			drop((held, sibling));
		}
	}

	/// A sibling served over a session ends the rendition once its publisher finishes the track,
	/// however it then goes offline, and fails it once the publisher leaves it unfinished.
	#[tokio::test(start_paused = true)]
	async fn a_remote_sibling_ends_with_its_track() {
		use std::time::Duration;

		use crate::container::test_util::{Link, raw_frame};

		for finish in [true, false] {
			let remote = crate::source::produce_origin();
			let origin = crate::source::produce_origin();
			let _catalog = origin.route("a/pub", Default::default()).unwrap();
			tokio::task::yield_now().await;
			let source = crate::source::resolved(&origin, "a/pub").await;
			let _link = Link::new(&remote, &origin).await;
			let sibling = remote.route("a/source", Default::default()).unwrap();
			let mut track = crate::container::Producer::new(
				sibling
					.broadcast()
					.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
					.unwrap(),
				HangWire::legacy(crate::container::Kind::Audio),
			);
			track.write(raw_frame(0, b"x", true)).unwrap();
			let mut export = ExportSource::for_audio(
				&source,
				"audio",
				&audio(Some("./source")),
				crate::container::Delay::default().with_max(Duration::from_secs(10)),
			)
			.unwrap()
			.unwrap();
			let mut read = async || {
				kio::clock::timeout(Duration::from_secs(1), kio::wait(|waiter| export.poll_read(waiter)))
					.await
					.expect("the read settles")
					.map(|frame| frame.map(|frame| frame.timestamp.as_micros().unwrap()))
			};
			assert_eq!(read().await.unwrap(), Some(0));

			track.write(raw_frame(24_000, b"x", true)).unwrap();
			match finish {
				true => {
					let finished = track.finish().unwrap();
					drop(sibling);
					drop(finished);
					assert_eq!(read().await.unwrap(), Some(24_000), "the tail arrives");
					assert_eq!(read().await.unwrap(), None, "its end ends the rendition");
				}
				false => {
					drop(sibling);
					drop(track);
					// An abort may reset the tail's group before it arrives.
					let mut ended = read().await;
					if ended.as_ref().is_ok_and(|frame| *frame == Some(24_000)) {
						ended = read().await;
					}
					assert!(ended.is_err(), "an unfinished track is lost: {ended:?}");
				}
			}
		}
	}

	/// A rendition whose sibling is a cold on-demand path reached through a session reads the
	/// job the claim starts, not the claim's broadcast its job supersedes.
	#[tokio::test(start_paused = true)]
	async fn a_cold_sibling_rendition_reads_the_job() {
		use std::time::Duration;

		use crate::container::test_util::{ColdWorker, Link};

		let worker = ColdWorker::new();
		let _catalog = worker.origin.route("room/pub", Default::default()).unwrap();
		let viewer = crate::container::test_util::origin();
		let _link = Link::new(&worker.origin, &viewer).await;
		let consumer = viewer.consume();
		let catalog = kio::clock::timeout(Duration::from_secs(5), consumer.request("room/pub", None))
			.await
			.expect("the catalog resolves")
			.unwrap();
		let source = crate::Source::new(consumer, catalog);
		let mut export = ExportSource::for_audio(
			&source,
			"audio",
			&audio(Some("../job/cam")),
			crate::container::Delay::default().with_max(Duration::from_secs(10)),
		)
		.unwrap()
		.unwrap();
		let frame = kio::clock::timeout(Duration::from_secs(5), kio::wait(|waiter| export.poll_read(waiter)))
			.await
			.expect("the read settles")
			.expect("the rendition follows onto the job")
			.expect("a frame");
		assert_eq!(frame.timestamp.as_micros().unwrap(), 0, "the first job's frame");
		assert_eq!(worker.served(), 1);
	}

	/// The requested budget must be present on the first SUBSCRIBE: updating it after SUBSCRIBE_OK
	/// cannot recover backlog the publisher already skipped. A live start joins at the edge
	/// instead, since it would skip any history behind it, and on a narrow path that history delays
	/// the newest group by a group or two.
	#[tokio::test(start_paused = true)]
	#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
	async fn latency_is_sent_with_the_initial_subscription() {
		use moq_net::track::{Order, Range, Start};

		let max = Some(Duration::from_secs(10));
		let edge = Some(Duration::ZERO);
		for (min, max, live_start, join, order) in [
			(None, max, false, max, Order::Descending),
			(max, max, false, max, Order::Ascending),
			(edge, max, false, max, Order::Descending),
			(max, max, true, edge, Order::Descending),
			(None, None, false, None, Order::Ascending),
		] {
			let live = Live::avc3();
			let delay = crate::container::Delay::default().with_min(min).with_max(max);
			let export = ExportSource::for_video(&live.source().await, live.track.name(), &video(None), delay)
				.unwrap()
				.expect("fixture should produce a video rendition");
			let mut export = match live_start {
				true => export.live(),
				false => export,
			};

			let observed = kio::wait(|waiter| {
				let _ = export.poll_read(waiter);
				match live.track.subscription() {
					Some(subscription) => Poll::Ready(subscription),
					None => Poll::Pending,
				}
			})
			.await;

			let start = match join {
				Some(Duration::ZERO) => Start::LATEST,
				Some(_) => Start::Live { min: None, max: join },
				None => Start::Oldest,
			};
			assert_eq!(
				observed.ranges,
				[Range::from(start).with_order(order)],
				"min: {min:?}, live start: {live_start}"
			);
		}
	}

	/// A live start reads from the newest group, though the budget delivers older ones too.
	#[tokio::test(start_paused = true)]
	async fn a_live_start_reads_from_the_newest_group() {
		use crate::container::test_util::raw_frame;

		let mut live = Live::audio(audio(None));
		for timestamp in [0, 24_000, 48_000] {
			live.track.write(raw_frame(timestamp, b"audio", true)).unwrap();
		}
		let mut export = ExportSource::for_audio(
			&live.source().await,
			live.track.name(),
			&audio(None),
			crate::container::Delay::default().with_max(std::time::Duration::from_secs(10)),
		)
		.unwrap()
		.unwrap()
		.live();

		let frame = kio::wait(|waiter| export.poll_read(waiter)).await.unwrap().unwrap();
		assert_eq!(frame.timestamp.as_micros().unwrap(), 48_000);
		live.track.write(raw_frame(72_000, b"audio", true)).unwrap();
		let frame = kio::wait(|waiter| export.poll_read(waiter)).await.unwrap().unwrap();
		assert_eq!(frame.timestamp.as_micros().unwrap(), 72_000);
		assert_eq!(export.skips(), 0, "nothing below the start counts as skipped");
	}

	/// A live source joins at the newest group alone, yet loses nothing of a burst written before
	/// the publisher learns where it started: the subscription is held as history from there, where
	/// widening its budget would not recover the groups the publisher already skipped.
	#[tokio::test(start_paused = true)]
	async fn a_live_start_loses_no_group_the_publisher_bursts() {
		use std::time::Duration;

		use crate::container::Container as _;
		use crate::container::test_util::{Link, origin, raw_frame};

		let (publisher, subscriber) = (origin(), origin());
		let _link = Link::new(&publisher, &subscriber).await;

		let broadcast = publisher
			.route("room", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		broadcast.announce().unwrap();
		let consumer = subscriber.consume();
		let remote = consumer
			.follow("room", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let source = crate::Source::new(consumer, remote);
		let mut export = ExportSource::for_audio(
			&source,
			"audio",
			&audio(None),
			crate::container::Delay::default().with_max(Duration::from_secs(1)),
		)
		.unwrap()
		.unwrap()
		.live();

		// One 24 ms frame per group, as the TS import publishes MPEG-1 audio.
		let wire = HangWire::legacy(crate::container::Kind::Audio);
		// Appended, as the importer appends them, so nothing falls between them.
		let write = |sequence: u64| {
			let mut group = Lazy::new(&track);
			wire.write(&mut group.writer(), &[raw_frame(sequence * 24_000, b"audio", true)])
				.unwrap();
			group.finish().unwrap();
		};
		let mut read = async || {
			kio::clock::timeout(Duration::from_millis(100), kio::wait(|waiter| export.poll_read(waiter)))
				.await
				.ok()
				.map(|frame| frame.unwrap().map(|frame| frame.timestamp.as_micros().unwrap()))
		};

		assert_eq!(read().await, None, "subscribed, with nothing published yet");
		write(0);
		kio::clock::sleep(Duration::from_millis(10)).await;
		// A PES carrying several frames publishes them in one pass, before the publisher's
		// session runs again, and the export reads the first group in the meantime.
		for sequence in 1..4 {
			write(sequence);
		}
		let mut timestamps = Vec::new();
		while let Some(Some(timestamp)) = read().await {
			timestamps.push(timestamp);
		}
		for sequence in 4..8 {
			write(sequence);
		}
		let _track = track.finish().unwrap();
		while let Some(Some(timestamp)) = read().await {
			timestamps.push(timestamp);
		}

		let expected: Vec<u128> = (0..8).map(|sequence| sequence * 24_000).collect();
		assert_eq!(timestamps, expected, "the burst reached the export whole");
		assert_eq!(export.skips(), 0);
	}

	/// A live start begins at the publisher's newest group, even when an older group of the
	/// backlog the budget serves arrives first. Starting at that older group reads it, then
	/// skips the groups after it once the next PES moves the live edge a budget past them: a
	/// gap right after the first frame.
	#[tokio::test(start_paused = true)]
	async fn a_live_start_behind_a_backlog_starts_at_the_newest_group() {
		use std::time::Duration;

		use crate::container::Container as _;
		use crate::container::test_util::{Link, origin, raw_frame};

		for relay in [false, true] {
			let (publisher, subscriber) = (origin(), origin());
			// SETUP and the Announce Stream take the first two uni streams; the third is
			// the backlog's oldest group.
			let (held, _downstream) = match relay {
				true => {
					let middle = origin();
					let held = Link::held(&publisher, &middle, 3).await;
					(held, Some(Link::new(&middle, &subscriber).await))
				}
				false => (Link::held(&publisher, &subscriber, 3).await, None),
			};

			let broadcast = publisher
				.route("room", moq_net::origin::RouteOptions::hidden())
				.unwrap();
			let track = broadcast
				.broadcast()
				.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			broadcast.announce().unwrap();
			let consumer = subscriber.consume();
			let remote = consumer
				.follow("room", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let source = crate::Source::new(consumer, remote);

			// MPEG-1 audio from TS: one 24 ms frame per group, a PES of five written at once.
			let wire = HangWire::legacy(crate::container::Kind::Audio);
			let pes = |pes: u64| {
				for sequence in pes * 5..pes * 5 + 5 {
					let mut group = Lazy::new(&track);
					wire.write(&mut group.writer(), &[raw_frame(sequence * 24_000, b"audio", true)])
						.unwrap();
					group.finish().unwrap();
				}
			};
			// About two seconds of it, so the budget's backlog reaches back about 450 ms.
			for n in 0..17 {
				pes(n);
				kio::clock::sleep(Duration::from_millis(120)).await;
			}

			let mut export = ExportSource::for_audio(
				&source,
				"audio",
				&audio(None),
				crate::container::Delay::default().with_max(Duration::from_millis(450)),
			)
			.unwrap()
			.unwrap()
			.live();
			let mut read = async || {
				kio::clock::timeout(Duration::from_millis(100), kio::wait(|waiter| export.poll_read(waiter)))
					.await
					.ok()
					.map(|frame| frame.unwrap().map(|frame| frame.timestamp.as_micros().unwrap()))
			};
			let mut timestamps = Vec::new();
			// Only the backlog's oldest group has landed.
			if let Some(Some(timestamp)) = read().await {
				timestamps.push(timestamp);
			}
			// The next PES moves the live edge on before the rest of the backlog lands.
			pes(17);
			kio::clock::sleep(Duration::from_millis(120)).await;
			pes(18);
			held.open();
			while let Some(Some(timestamp)) = read().await {
				timestamps.push(timestamp);
			}
			let _track = track.finish().unwrap();
			while let Some(Some(timestamp)) = read().await {
				timestamps.push(timestamp);
			}

			// Group 84 was the newest when the export joined. A relay forwards the live join and
			// starts it where the publisher's answer does, so it starts there too: either way
			// nothing after it is skipped.
			let expected: Vec<u128> = (84..95).map(|sequence| sequence * 24_000).collect();
			assert_eq!(timestamps, expected, "relay: {relay}");
			assert_eq!(export.skips(), 0, "relay: {relay}");
		}
	}

	/// A source continuing a rendition moved off a track that delivered up to `read` starts at
	/// the first keyframe past it. Only the first group read may overlap: a later group still
	/// behind it is a track that goes back in time.
	#[tokio::test(start_paused = true)]
	async fn a_continued_source_starts_past_what_its_previous_track_delivered() {
		use crate::container::test_util::{Moving, SPS, marked_frame};

		for (read, first) in [(900, Some(1_000_000)), (1_500, None)] {
			let mut moving = Moving::new();
			let source = moving.source().await;
			let delay = crate::container::Delay::default().with_max(Duration::from_secs(10));
			let mut previous =
				ExportSource::for_video(&source, Moving::RENDITION, &Moving::config("a", None, SPS), delay)
					.unwrap()
					.unwrap();
			previous.skips = 2;
			previous.latest = Some(Duration::from_millis(read));
			let mut next = ExportSource::for_video(&source, Moving::RENDITION, &Moving::config("b", None, SPS), delay)
				.unwrap()
				.unwrap()
				.continuing(&previous);
			let mut poll = async || {
				kio::clock::timeout(Duration::from_millis(100), kio::wait(|waiter| next.poll_read(waiter))).await
			};

			// A keyframe at zero then deltas up to 967 ms, past 900 ms but no place to start.
			for i in 0..30 {
				moving.b.write(marked_frame(i, 0xb1)).unwrap();
			}
			assert!(poll().await.is_err(), "the first group overlaps: read {read}");
			for i in 30..60 {
				moving.b.write(marked_frame(i, 0xb1)).unwrap();
			}
			match (poll().await.unwrap(), first) {
				(Ok(Some(frame)), Some(first)) => assert_eq!(frame.timestamp.as_micros().unwrap(), first),
				(
					Err(crate::Error::RenditionRewound {
						rendition,
						start,
						read: behind,
					}),
					None,
				) => {
					assert_eq!(rendition, Moving::RENDITION);
					assert_eq!((start, behind), (Duration::from_secs(1), Duration::from_millis(read)));
				}
				(result, _) => panic!("read {read}: {result:?}"),
			}
			assert_eq!(next.skips(), 3, "the move counts as a skip");
		}
	}

	/// A source read from its oldest group before it keeps up with a max delay goes on joining live, so
	/// that max still reaches its subscription.
	#[tokio::test(start_paused = true)]
	async fn an_oldest_source_still_joins_live() {
		use crate::container::test_util::{Moving, SPS, marked_frame};
		use moq_net::track::Start;

		let mut moving = Moving::new();
		let source = moving.source().await;
		let delay = crate::container::Delay::default().with_max(Duration::from_millis(500));
		let open = |track| {
			ExportSource::for_video(&source, Moving::RENDITION, &Moving::config(track, None, SPS), delay)
				.unwrap()
				.unwrap()
		};
		let mut previous = open("a");
		previous.latest = Some(Duration::from_millis(900));
		let mut next = open("b").continuing(&previous).oldest();
		for i in 0..60 {
			moving.b.write(marked_frame(i, 0xb1)).unwrap();
		}
		// Its first group overlaps what the track before it delivered.
		let read = kio::wait(|waiter| next.poll_read(waiter)).await.unwrap().unwrap();
		assert_eq!(read.timestamp.as_micros().unwrap(), 1_000_000);
		next.set_delay(delay);
		let SourceState::Active(active) = &mut next.state else {
			panic!("the subscription resolved");
		};
		let ranges = active.consumer.subscriber().subscription().ranges;
		assert!(
			(ranges.iter()).all(
				|range| matches!(range.start, Start::Live { max: Some(max), .. } if max == Duration::from_millis(500))
			),
			"{ranges:?}"
		);
	}

	/// A source resuming one on the same track hands its cursor on until it delivers a frame, so
	/// a resumption that fails before reading anything does not lose where the first stopped.
	#[tokio::test(start_paused = true)]
	async fn a_resumed_source_keeps_the_cursor_until_it_reads() {
		use crate::container::test_util::{Moving, SPS};

		let moving = Moving::new();
		let source = moving.source().await;
		let delay = crate::container::Delay::default().with_max(Duration::from_secs(10));
		let config = Moving::config("a", None, SPS);
		let mut first = ExportSource::for_video(&source, Moving::RENDITION, &config, delay)
			.unwrap()
			.unwrap();
		first.delivered = Some(7);
		let second = ExportSource::for_video(&source, Moving::RENDITION, &config, delay)
			.unwrap()
			.unwrap()
			.resuming(&first.resume());
		assert_eq!(second.resume().cursor, Some(Cursor::After(7)));
		first.reading = Some(Reading {
			group: 7,
			taken: 3,
			replay: 0,
		});
		let third = ExportSource::for_video(&source, Moving::RENDITION, &config, delay)
			.unwrap()
			.unwrap()
			.resuming(&first.resume());
		assert_eq!(third.resume().cursor, Some(Cursor::Within { group: 7, taken: 3 }));
	}

	async fn audio_export() -> (moq_net::track::Producer, ExportSource) {
		let live = Live::audio(audio(None));
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let export = audio_reader(&live, &track, None).await;
		(track, export)
	}

	/// A source of `live`'s audio rendition reading `track`, resuming where `resume` says.
	async fn audio_reader(live: &Live, track: &moq_net::track::Producer, resume: Option<&Resume>) -> ExportSource {
		use std::time::Duration;
		let mut export = ExportSource::for_audio(
			&live.source().await,
			live.track.name(),
			&audio(None),
			crate::container::Delay::default().with_max(Duration::from_secs(10)),
		)
		.unwrap()
		.unwrap();
		if let Some(resume) = resume {
			export = export.resuming(resume);
		}
		let subscribed =
			track.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: None,
						max: Some(Duration::from_secs(10)),
					},
				)]),
			);
		export.state = SourceState::Active(Box::new(Active {
			_priority: export.source.control(subscribed.control()).unwrap(),
			consumer: Consumer::new(subscribed, HangWire::legacy(crate::container::Kind::Audio)),
		}));
		export
	}

	/// A track may run past the window its publisher cut it to, which the output can't express.
	#[tokio::test(start_paused = true)]
	async fn media_outside_the_window_never_goes_out() {
		use crate::container::Container as _;
		use crate::container::test_util::raw_frame;

		let (track, mut export) = audio_export().await;
		let mut config = audio(None);
		(config.start, config.end) = (Some(20), Some(60));
		export.clip = crate::catalog::Clip::of(&config);
		let wire = HangWire::legacy(crate::container::Kind::Audio);
		for at in (0..100_000).step_by(20_000) {
			let mut group = Lazy::creating(&track, &track.requests());
			wire.write(&mut group.writer(), &[raw_frame(at, b"audio", true)])
				.unwrap();
			group.finish_at(at + 20_000).unwrap();
		}
		let _track = track.finish().unwrap();
		let waiter = kio::Waiter::noop();
		let mut read = Vec::new();
		while let Poll::Ready(Ok(Some(frame))) = export.poll_read(&waiter) {
			read.push(frame.timestamp.as_micros().unwrap());
		}
		assert_eq!(read, [20_000, 40_000]);
	}

	/// B-frames inside the window need the later picture they reference, so the group it cuts plays out.
	#[tokio::test(start_paused = true)]
	async fn video_stops_at_the_keyframe_past_its_window() {
		use crate::container::Container as _;
		use crate::container::test_util::raw_frame;

		let (track, mut export) = audio_export().await;
		export.video_codec = Some(VideoCodec::Unknown("test".into()));
		export.clip.end = Some(moq_net::Timestamp::from_millis(100).unwrap());
		let wire = HangWire::legacy(crate::container::Kind::Video);
		let SourceState::Active(active) = &mut export.state else {
			unreachable!("the reader is active")
		};
		active.consumer = Consumer::new(
			track.subscribe(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL])),
			HangWire::legacy(crate::container::Kind::Video),
		);
		let groups = [&[0, 120_000, 40_000, 80_000][..], &[160_000, 200_000]];
		for (group, end) in groups.into_iter().zip([160_000, 240_000]) {
			let mut writer = Lazy::creating(&track, &track.requests());
			for (index, at) in group.iter().enumerate() {
				wire.write(&mut writer.writer(), &[raw_frame(*at, b"video", index == 0)])
					.unwrap();
			}
			writer.finish_at(end).unwrap();
		}
		let _track = track.finish().unwrap();
		let waiter = kio::Waiter::noop();
		let mut read = Vec::new();
		while let Poll::Ready(frame) = export.poll_read(&waiter) {
			let Some(frame) = frame.unwrap() else { break };
			read.push(frame.timestamp.as_micros().unwrap());
		}
		assert_eq!(read, [0, 120_000, 40_000, 80_000]);
	}

	/// A gap that loses the rest of a group already begun is a cut; whole groups missing after
	/// one that ended are not.
	#[tokio::test(start_paused = true)]
	async fn only_a_gap_inside_a_group_cuts_it() {
		use crate::container::Container as _;
		use crate::container::test_util::raw_frame;

		let (track, mut export) = audio_export().await;
		let wire = HangWire::legacy(crate::container::Kind::Audio);
		// Held, so a missing run can be lost rather than skipped.
		let requests = track.requests();
		let group = |timestamp: u64| {
			let mut group = Lazy::creating(&track, &requests);
			wire.write(&mut group.writer(), &[raw_frame(timestamp, b"audio", true)])
				.unwrap();
			group
		};
		// A group ending where the next starts leaves nothing between them. The group after the
		// first is missing whole; the one at 60 ms is cut short after its first frame.
		group(0).finish_at(20_000).unwrap();
		requests.drop_groups(20_000..40_000).unwrap();
		group(40_000).finish_at(60_000).unwrap();
		let cut = group(60_000);
		requests.drop_groups(60_001..80_000).unwrap();
		group(80_000).finish().unwrap();
		let _track = track.finish().unwrap();

		let waiter = kio::Waiter::noop();
		let read = |export: &mut ExportSource| {
			let Poll::Ready(Ok(Some(frame))) = export.poll_read(&waiter) else {
				panic!("frame ready")
			};
			(frame.timestamp.as_micros().unwrap(), export.skips(), export.cuts())
		};
		assert_eq!(read(&mut export), (0, 0, 0));
		assert_eq!(read(&mut export), (40_000, 1, 0), "group 1 is missing whole");
		assert_eq!(read(&mut export), (60_000, 1, 0));
		cut.abort();
		assert_eq!(read(&mut export), (80_000, 2, 1), "group 3 was cut short");
	}

	/// A group cut short keeps the cursor within it, so a resumption reads on with the rest of it
	/// where the publisher still serves it rather than past it.
	#[tokio::test(start_paused = true)]
	async fn a_cut_keeps_the_cursor_within_the_group() {
		use crate::container::Container as _;
		use crate::container::test_util::raw_frame;

		let (track, mut export) = audio_export().await;
		let wire = HangWire::legacy(crate::container::Kind::Audio);
		let mut group = Lazy::new(&track);
		let frames = [0, 20_000].map(|at| raw_frame(at, b"audio", at == 0));
		wire.write(&mut group.writer(), &frames).unwrap();
		let waiter = kio::Waiter::noop();
		for _ in 0..2 {
			assert!(matches!(
				export.poll_event(&waiter),
				Poll::Ready(Ok(Some(Event::Frame { .. })))
			));
		}
		group.abort();
		while !matches!(export.poll_event(&waiter), Poll::Ready(Ok(Some(Event::Cut { .. })))) {}
		assert_eq!(export.resume().cursor, Some(Cursor::Within { group: 0, taken: 2 }));
		drop(track);
	}

	/// A source resuming another within a group drops what that one delivered of it, and the
	/// first frame it hands out continues the group rather than open one; the next group's first
	/// opens one.
	#[tokio::test(start_paused = true)]
	async fn a_resumed_group_opens_nothing() {
		use crate::container::Container as _;
		use crate::container::test_util::raw_frame;

		let live = Live::audio(audio(None));
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let wire = HangWire::legacy(crate::container::Kind::Audio);
		let mut group = Lazy::new(&track);
		let frames = [0, 20_000].map(|at| raw_frame(at, b"audio", at == 0));
		wire.write(&mut group.writer(), &frames).unwrap();
		let waiter = kio::Waiter::noop();
		let read = |export: &mut ExportSource| {
			let Poll::Ready(Ok(Some(frame))) = export.poll_read(&waiter) else {
				panic!("frame ready")
			};
			(frame.timestamp.as_micros().unwrap(), export.take_heard().opens)
		};

		let mut first = audio_reader(&live, &track, None).await;
		assert_eq!(read(&mut first), (0, true));
		assert_eq!(first.resume().cursor, Some(Cursor::Within { group: 0, taken: 1 }));
		let mut second = audio_reader(&live, &track, Some(&first.resume())).await;
		assert_eq!(read(&mut second), (20_000, false), "the resumed group opened one");
		group.finish().unwrap();
		let mut next = Lazy::new(&track);
		wire.write(&mut next.writer(), &[raw_frame(40_000, b"audio", true)])
			.unwrap();
		assert_eq!(read(&mut second), (40_000, true));
	}

	#[tokio::test(start_paused = true)]
	async fn a_gap_then_end_reaches_the_exporter_in_order() {
		use crate::container::Container as _;
		use crate::container::test_util::raw_frame;

		let (track, mut export) = audio_export().await;
		let wire = HangWire::legacy(crate::container::Kind::Audio);
		// Held, so the run before the marker can be lost rather than skipped.
		let requests = track.requests();
		requests.drop_groups(1..1_000_000).unwrap();
		for (timestamp, payload) in [(0, b"audio".as_slice()), (1_000_000, b"".as_slice())] {
			let mut group = Lazy::creating(&track, &requests);
			wire.write(&mut group.writer(), &[raw_frame(timestamp, payload, true)])
				.unwrap();
			group.finish().unwrap();
		}
		let _track = track.finish().unwrap();
		let waiter = kio::Waiter::noop();
		assert!(matches!(
			export.poll_event(&waiter),
			Poll::Ready(Ok(Some(Event::Frame { .. })))
		));
		assert_eq!((export.skips(), export.markers()), (0, 0));
		assert!(matches!(
			export.poll_event(&waiter),
			Poll::Ready(Ok(Some(Event::GroupEnd)))
		));
		assert_eq!((export.skips(), export.markers()), (0, 0));
		assert!(matches!(
			export.poll_event(&waiter),
			Poll::Ready(Ok(Some(Event::GroupEnd)))
		));
		assert_eq!((export.skips(), export.markers()), (1, 0), "the gap precedes the end");
		assert!(matches!(
			export.poll_event(&waiter),
			Poll::Ready(Ok(Some(Event::FrameEnd { opens: true, .. })))
		));
		assert_eq!((export.skips(), export.markers()), (1, 0));
		assert!(matches!(
			export.poll_event(&waiter),
			Poll::Ready(Ok(Some(Event::GroupEnd)))
		));
		assert_eq!(
			(export.skips(), export.markers()),
			(2, 1),
			"the end is crossed without a successor frame"
		);
	}
	#[tokio::test(start_paused = true)]
	async fn final_audio_packets_keep_the_stopped_encoders_timeline() {
		use crate::container::Container as _;
		use crate::container::test_util::raw_frame;

		let (track, mut export) = audio_export().await;
		let wire = HangWire::legacy(crate::container::Kind::Audio);
		// Each group ends where the next starts, so nothing falls between them.
		for (frames, end) in [
			(vec![raw_frame(0, b"audio", true)], Some(50_000)),
			(
				vec![raw_frame(50_000, b"", true), raw_frame(40_000, b"drain", false)],
				Some(100_000),
			),
			(vec![raw_frame(100_000, b"resumed", true)], None),
		] {
			let mut group = Lazy::new(&track);
			wire.write(&mut group.writer(), &frames).unwrap();
			match end {
				Some(end) => group.finish_at(end).unwrap(),
				None => group.finish().unwrap(),
			};
		}
		let _track = track.finish().unwrap();
		let waiter = kio::Waiter::noop();
		for (timestamp, generation) in [(0, 0), (40_000, 0), (100_000, 1)] {
			let Poll::Ready(Ok(Some(frame))) = export.poll_read(&waiter) else {
				panic!("frame ready")
			};
			assert_eq!(frame.timestamp.as_micros().unwrap(), timestamp);
			assert_eq!(
				(export.skips(), export.markers()),
				(generation, generation),
				"only the next group starts a new timeline"
			);
		}
	}
}
