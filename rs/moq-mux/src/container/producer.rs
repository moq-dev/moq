mod buffering;

use bytes::Bytes;

use self::buffering::Buffering;

use super::{Container, Frame, Kind, Writer, timestamp_before};

fn add_micros(timestamp: moq_net::Timestamp, extra: moq_net::Timestamp) -> Option<moq_net::Timestamp> {
	let micros = timestamp.as_micros().ok()?.saturating_add(extra.as_micros().ok()?);
	let micros = u64::try_from(micros).ok()?;
	moq_net::Timestamp::from_micros(micros).ok()
}

/// Whether `left` is before `right` to the microsecond; false when either is unscaled.
fn timestamp_lt(left: moq_net::Timestamp, right: moq_net::Timestamp) -> bool {
	matches!((left.as_micros(), right.as_micros()), (Ok(left), Ok(right)) if left < right)
}

/// Refuse a frame without a time with [`moq_net::Error::Timestamp`]:
/// media is timed, and a scale-less track's [unscaled](moq_net::Timestamp::unscaled) key is not.
fn timed(timestamp: moq_net::Timestamp, duration: Option<moq_net::Timestamp>) -> Result<(), moq_net::Error> {
	match timestamp.scale().is_some() && duration.is_none_or(|duration| duration.scale().is_some()) {
		true => Ok(()),
		false => Err(moq_net::TimestampError::Unscaled.into()),
	}
}

/// Move `frame` to decode at `at` rather than `source`, as a group start moves a keyframe, keeping
/// its presentation time the same distance after.
fn moved(frame: &mut Frame, source: moq_net::Timestamp, at: moq_net::Timestamp) -> Result<(), moq_net::Error> {
	let Some(decode) = frame.decode else {
		frame.timestamp = at;
		return Ok(());
	};
	frame.decode = Some(at);
	if at == source && at.scale() == source.scale() {
		return Ok(());
	}
	let scale = at.scale().ok_or(moq_net::TimestampError::Unscaled)?;
	let moved = |t: moq_net::Timestamp| t.convert(scale).map_err(|_| moq_net::TimestampError::Overflow);
	let offset = moved(frame.timestamp)?
		.checked_sub(moved(decode)?)
		.map_err(|_| moq_net::TimestampError::Overflow)?;
	frame.timestamp = at.checked_add(offset).map_err(|_| moq_net::TimestampError::Overflow)?;
	Ok(())
}

/// A buffered group a keyframe closed, finished once the group after it is created: at `end`, or
/// at that group's start when its first batch starts below `end`, as a CMAF fragment carrying an
/// open GOP's leading pictures does. Until then [`Producer::ended`] doesn't count it.
struct Closing {
	group: moq_net::group::Producer,
	/// Where the group ends, in the track's timescale.
	end: moq_net::Timestamp,
}

/// Finish at the known content end or the successor's start, whichever is earlier.
/// A bound below a published frame cannot describe this group.
pub(super) fn finish_group(
	group: moq_net::group::Producer,
	end: Option<moq_net::Timestamp>,
	next: Option<u64>,
) -> crate::Result<Option<moq_net::Timestamp>> {
	let end = end
		.map(|end| (end, next.map_or(end.value(), |next| next.min(end.value()))))
		.filter(|(_, bound)| *bound >= group.start && group.latest().is_none_or(|latest| latest.value() <= *bound))
		.and_then(|(end, bound)| moq_net::Timestamp::new(bound, end.scale()?).ok());
	match end {
		Some(end) => drop(group.finish_at(end.value())?),
		None => {
			#[expect(deprecated, reason = "a group with no usable bound must not fabricate a GROUP_END")]
			group.finish()?;
		}
	}
	Ok(end)
}

/// Where a [`Producer`] is in its track.
#[expect(
	clippy::large_enum_variant,
	reason = "boxing the group would allocate per group, potentially once per audio frame"
)]
enum Phase {
	/// No group is open, so the next frame has to be a keyframe.
	Idle,
	/// A keyframe was dropped with no group open, or the open group was lost, so the frames decoding
	/// from it are dropped too, until a keyframe opens a group.
	Skipping,
	/// A keyframe opened a group.
	Open(Open),
	/// [`Producer::fail`] gave up the track. It can no longer be finished.
	Failed,
}

/// A group a keyframe opened, which the track creates with the container's first frame.
struct Open {
	/// The group on the track, `None` until its first frame is written.
	created: Option<moq_net::group::Producer>,
	/// The group's key, which a later keyframe has to pass to open another, even while the group
	/// is still buffered and the track doesn't hold it yet.
	key: u64,
	/// The group the keyframe opening this one closed, while buffering keeps this one from the
	/// track and so its start unknown.
	previous: Option<Closing>,
	/// Frames waiting for the next flush.
	buffer: Vec<Frame>,
	/// The latest keyframe written, whose leading pictures are the frames after it presenting
	/// before it.
	keyframe: moq_net::Timestamp,
	/// A leading picture of [`keyframe`](Self::keyframe) was dropped, so its later leading pictures
	/// are dropped too: they may reference it, and pictures presenting after the keyframe never
	/// reference a leading picture.
	tainted: bool,
	/// The source and published timestamps of the keyframe that opened this group, when its start
	/// moved it past a span. A frame at that source timestamp, such as the picture parameter sets
	/// precede, is published with it.
	moved: Option<(moq_net::Timestamp, moq_net::Timestamp)>,
	/// The newest frame of every group before this one: every frame of this one presents after it.
	ceiling: Option<moq_net::Timestamp>,
	/// The newest source timestamp, which a source end must reach.
	source_end: Option<moq_net::Timestamp>,
	/// The furthest presentation point written, i.e. `max(timestamp + duration)`: the basis for
	/// estimating the group end when the caller does not pass a bound.
	end: Option<moq_net::Timestamp>,
	/// Duration of the frame that last raised [`end`](Self::end), if it had one. Distinguishes
	/// an exclusive presentation point from a max timestamp that still needs an estimate.
	last_duration: Option<moq_net::Timestamp>,
	/// Previous source and published decode timestamps.
	previous_timestamp: Option<(moq_net::Timestamp, moq_net::Timestamp)>,
	/// The previous frame's presentation timestamp, which a reordered frame presents below.
	presented: Option<moq_net::Timestamp>,
	/// A presentation endpoint cannot bound the decode-order tail after reordering.
	reordered: bool,
}

impl Open {
	/// Note a keyframe that continues this group, whose leading pictures are judged afresh.
	fn continues(&mut self, keyframe: moq_net::Timestamp) {
		self.keyframe = keyframe;
		self.tainted = false;
	}

	/// The presentation span of the buffered frames, zero for fewer than two.
	///
	/// Taken across the buffer rather than first to last: frames within a track are in *decode*
	/// order, and B-frames have non-monotonic PTS, so `last - first` can shrink as a B-frame lands
	/// between two earlier-PTS frames.
	fn buffered_span(&self) -> std::time::Duration {
		let mut timestamps = self
			.buffer
			.iter()
			.filter_map(|frame| std::time::Duration::try_from(frame.timestamp).ok());
		let Some(first) = timestamps.next() else {
			return std::time::Duration::ZERO;
		};
		let (min, max) = timestamps.fold((first, first), |(min, max), ts| (min.min(ts), max.max(ts)));
		max - min
	}
}

/// A producer for media tracks that manages group boundaries.
///
/// Generic over `C: Container` to support different container encodings
/// (Legacy, CMAF, LOC). Use [`catalog::hang::Wire`](crate::catalog::hang::Wire)
/// to dispatch on the catalog at runtime.
///
/// ## Group Management
///
/// `keyframe = true` means "start a new group": it closes the previous group (if any) and opens a
/// new one, so every group begins with a keyframe. A non-keyframe extends the current group, and
/// writing one when no group is open is a protocol violation.
///
/// A stream where every frame is independently decodable (e.g. audio) still drives grouping through
/// this bit: mark only the *first* frame of each group a keyframe and the rest non-keyframes, so the
/// caller's [`cut`](Self::cut) boundaries define the groups instead of every
/// frame opening its own (one QUIC stream per frame). [`needs_keyframe`](Self::needs_keyframe)
/// reports whether the next frame has to be one.
///
/// [`cut`](Self::cut) closes the current group early, ideally saying where its content
/// ends; the next write must be a keyframe. Reach for it when the following keyframe won't
/// supply that boundary in time, or to bound each group of an accumulating audio track.
/// [`discontinuity`](Self::discontinuity) publishes a marker group with no media, for
/// when the timeline is about to jump rather than merely continue. Timestamps never fall
/// below the live edge earlier groups reached.
///
/// ## Buffering
///
/// When the buffer duration is zero (default), each frame is written immediately as its
/// own container frame. When non-zero, frames are buffered and flushed together when:
/// - A keyframe arrives (flushes the previous group's buffer, starts new group),
/// - The buffered duration exceeds the configured duration,
/// - `finish()` is called.
///
/// This is useful for CMAF where multiple samples should be packed into one moof+mdat.
enum Track {
	Owned(moq_net::track::Producer),
	Released {
		info: moq_net::track::Info,
		demand: moq_net::track::Demand,
		consumer: moq_net::track::Consumer,
	},
}

impl Track {
	#[expect(
		clippy::panic,
		reason = "the private Track dereference is only used while the producer is open"
	)]
	fn owned(&self) -> &moq_net::track::Producer {
		match self {
			Self::Owned(track) => track,
			Self::Released { .. } => panic!("finished producer has released its track"),
		}
	}

	fn name(&self) -> &str {
		match self {
			Self::Owned(track) => track.name(),
			Self::Released { consumer, .. } => consumer.name(),
		}
	}

	fn info(&self) -> &moq_net::track::Info {
		match self {
			Self::Owned(track) => track.info(),
			Self::Released { info, .. } => info,
		}
	}

	fn demand(&self) -> moq_net::track::Demand {
		match self {
			Self::Owned(track) => track.demand(),
			Self::Released { demand, .. } => demand.clone(),
		}
	}

	fn release(&mut self) {
		let Self::Owned(track) = self else { return };
		let info = track.info().clone();
		let demand = track.demand();
		let consumer = track.consume();
		let old = std::mem::replace(self, Self::Released { info, demand, consumer });
		drop(old);
	}
}

impl std::ops::Deref for Track {
	type Target = moq_net::track::Producer;

	fn deref(&self) -> &Self::Target {
		self.owned()
	}
}

/// A media track producer that frames writes through a [`Container`].
pub struct Producer<C: Container, R = ()> {
	/// The catalog rendition this media producer owns, when it was created through a catalog.
	/// Dropped before the track, so a handler asked for the track again finds the name free.
	rendition: Option<Box<dyn Rendition<R>>>,
	inner: Track,
	container: C,
	phase: Phase,
	buffering: Buffering,

	/// This track's place in the broadcast's join interval, for a video or audio track a catalog
	/// minted: it reports the longest group measured.
	member: Option<crate::catalog::interval::Member>,

	/// Exclusive presentation end of finished groups, where a payload with no timestamp of its
	/// own lands. Not a floor: a group may start below it.
	live_edge: Option<moq_net::Timestamp>,
	/// The latest frame timestamp written, which a discontinuity marker must pass: a frame
	/// without a duration reaches only its own timestamp, so the live edge can sit right on it.
	newest: Option<moq_net::Timestamp>,
	/// The End of the latest group that ended whole, in the track's timescale. Its span runs to
	/// there, so no later group starts below it, a discontinuity marker included.
	ended: Option<moq_net::Timestamp>,

	/// The source timestamp of the keyframe that opened the latest group. The next group may not
	/// start below it.
	start: Option<moq_net::Timestamp>,
	/// The start of the group before the latest one. A frame below it is a restart, not a splice.
	floor: Option<moq_net::Timestamp>,
	/// The frame cadence observed since the last discontinuity.
	cadence: Option<moq_net::Timestamp>,
	/// The start of the latest discontinuity marker, until a frame is written after it. Another
	/// writer on the track may still publish past it, so it only stands while it is the newest group.
	marker: Option<u64>,

	/// Measures bitrate, reorder, batch, and explicit encoder flush observations for the catalog.
	/// A caller without a published rendition simply never reads the estimate.
	estimator: crate::catalog::Estimator,
	/// Frames at or before this are history caught up behind the live edge; see [`Self::history`].
	history: Option<moq_net::Timestamp>,

	/// What the track presented so far, which its catalog entry declares once it finishes.
	reach: crate::catalog::Reach,

	/// Peak-hold claim on the connection allocator, when one was supplied.
	/// Named `bandwidth` so it is not confused with the catalog-gate [`Reserved`].
	bandwidth: Option<crate::catalog::Claim>,

	/// The counters the catalog reports for this track, when it was created through a catalog.
	sent: Option<std::sync::Arc<crate::stats::Sent>>,
	/// Unretained ownership produced by an in-place finish. It is moved out by `finish`.
	held: Option<crate::Hold>,
}

/// A frame whose payload streams into its track as it arrives, opened by [`Producer::open`].
///
/// It holds the track's open group until [`Producer::commit`] returns it, so nothing else writes to
/// the track meanwhile. Dropping it unfinished aborts that group. A cache past its budget may take
/// the group back first: the rest of the frame is then discarded, and the track resumes at its next
/// group.
pub(crate) struct Streamed {
	payload: Payload,
	/// The decode timestamp the source gave, which the producer measures; a group start may have
	/// moved the one written.
	source: moq_net::Timestamp,
	/// The presentation timestamp the source gave.
	presentation: moq_net::Timestamp,
	/// The decode timestamp written.
	timestamp: moq_net::Timestamp,
	/// The presentation timestamp written.
	presented: moq_net::Timestamp,
	duration: Option<moq_net::Timestamp>,
	/// How long the frame lasts, when only the catalog should learn it: a `duration` would also bound
	/// the group's measured end.
	pub lasts: Option<moq_net::Timestamp>,
	keyframe: bool,
	size: usize,
}

/// Where a [`Streamed`] frame's payload goes.
#[expect(
	clippy::large_enum_variant,
	reason = "nearly every frame is written; boxing the writer would allocate for each"
)]
enum Payload {
	/// With the group it is written into, which [`Producer::commit`] hands back.
	Written(moq_net::frame::Producer, Open),
	/// The producer dropped the frame (see [`Producer::write`]); this many bytes are still to come.
	Dropped(usize),
	/// The cache took the frame's group back mid-frame; this many bytes are still to come.
	Lost(usize),
}

/// Whether the cache gave up the group `frame` is streaming into. Nothing else ends a group while
/// its only writer holds a frame open.
pub(super) fn lost(frame: &moq_net::frame::Producer) -> bool {
	frame.group().poll_closed(&kio::Waiter::noop()).is_ready()
}

impl Streamed {
	/// Append payload bytes, readable by subscribers at once.
	pub fn write(&mut self, chunk: &[u8]) -> crate::Result<()> {
		// Before the write, so a lost frame stops buffering bytes nobody can read.
		if let Payload::Written(writer, _) = &self.payload
			&& lost(writer)
		{
			self.payload = Payload::Lost(writer.remaining());
		}
		match &mut self.payload {
			Payload::Written(writer, _) => writer.write(chunk)?,
			Payload::Dropped(remaining) | Payload::Lost(remaining) => {
				*remaining = remaining.checked_sub(chunk.len()).ok_or(moq_net::Error::WrongSize)?;
			}
		}
		Ok(())
	}

	/// Payload bytes still to write.
	pub fn remaining(&self) -> usize {
		match &self.payload {
			Payload::Written(writer, _) => writer.remaining(),
			Payload::Dropped(remaining) | Payload::Lost(remaining) => *remaining,
		}
	}

	/// Give up the frame and its group; see [`moq_net::group::Producer::abort`].
	pub fn abort(self) {
		if let Payload::Written(writer, _) = self.payload {
			writer.abort();
		}
	}
}

impl<R: Clone + Send + 'static> Producer<crate::catalog::hang::Wire, R> {
	/// Open a `frame` of `size` payload bytes, written through the returned [`Streamed`] as they
	/// arrive, for a source that learns a frame's size before its bytes. The frame's own payload
	/// is ignored.
	///
	/// Groups and refuses frames the way [`write`](Self::write) does; the frame is measured once
	/// [`commit`](Self::commit)ted. The group's storage takes the bytes as they are written, so a
	/// declared size commits no memory, and one past the group's limit is refused up front. A
	/// buffering producer, or CMAF, whose `moof` describes the payload, cannot stream.
	pub(crate) fn open(&mut self, mut frame: Frame, size: usize) -> crate::Result<Streamed> {
		self.check_failed()?;
		if !self.buffering.duration.is_zero() || self.container.prefix(frame.timestamp)?.is_none() {
			return Err(crate::Error::UnsupportedContainer("a streamed frame".into()));
		}
		let (keyframe, duration) = (frame.keyframe, frame.duration);
		timed(frame.timestamp, duration)?;
		if !self.container.decode_order() {
			frame.decode = None;
		}
		if let Some(decode) = frame.decode {
			timed(decode, None)?;
		}
		// Only an empty frame is whole before its bytes arrive, so only it can be checked up front.
		frame.payload = Bytes::new();
		if size == 0 {
			self.container.check(&frame)?;
		}
		let presentation = frame.timestamp;
		let source = frame.decode.unwrap_or(presentation);
		let Some(timestamp) = self.prepare(source, keyframe, frame.decode.is_some())? else {
			return Ok(Streamed {
				payload: Payload::Dropped(size),
				source,
				presentation,
				timestamp: source,
				presented: presentation,
				duration,
				lasts: None,
				keyframe,
				size,
			});
		};
		// At the times the frame is written at, which a group start may have moved.
		self.place(&mut frame, source, timestamp)?;
		// A prefix carrying the presentation time leaves the transport the newest so far, as
		// [`hang::container::Frame::write_to`] stamps it. A decode-order container's transport
		// is its timing, so a frame below the group's latest is refused, before the group is
		// taken so the frames already written still finish.
		let latest = match &self.phase {
			Phase::Open(open) => open.created.as_ref().and_then(|group| group.latest()),
			_ => None,
		};
		let transport = match latest {
			Some(latest) if timestamp < latest => match self.container.decode_order() {
				true => return Err(moq_net::Error::from(moq_net::TimestampError::Frame { timestamp, latest }).into()),
				false => latest,
			},
			_ => timestamp,
		};
		let prefix = (self.container.prefix(frame.timestamp)?)
			.ok_or_else(|| crate::Error::UnsupportedContainer("a streamed frame".into()))?;
		let mut open = self.take_open().expect("prepare opens a group");
		let total = prefix
			.len()
			.checked_add(size)
			.ok_or(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge))?;
		let info = moq_net::frame::Info {
			timestamp: transport,
			size: total as u64,
		};
		// The group's first frame creates it on the track.
		let mut writer = match open.created.take() {
			Some(group) => group.create_frame(info)?,
			None => self.inner.append_frame(info)?,
		};
		writer.write(prefix)?;
		Ok(Streamed {
			payload: Payload::Written(writer, open),
			source,
			presentation,
			timestamp,
			presented: frame.timestamp,
			duration,
			lasts: None,
			keyframe,
			size,
		})
	}

	/// Finish a frame [`open`](Self::open) returned once its payload is written, handing its group
	/// back to the track. A frame whose group the cache took back is counted as skipped, with those
	/// after it until a keyframe opens the next group.
	pub(crate) fn commit(&mut self, frame: Streamed) -> crate::Result<()> {
		self.check_failed()?;
		let (writer, mut open) = match frame.payload {
			Payload::Written(writer, open) => (writer, open),
			Payload::Dropped(0) => return Ok(()),
			Payload::Lost(0) => return self.lose(frame.source),
			Payload::Dropped(_) | Payload::Lost(_) => return Err(moq_net::Error::WrongSize.into()),
		};
		if writer.remaining() > 0 {
			return Err(moq_net::Error::WrongSize.into());
		}
		// A whole frame is refused only once its group ended under it.
		let Ok(group) = writer.finish() else {
			return self.lose(frame.source);
		};
		open.key = group.start;
		open.created = Some(group);
		self.phase = Phase::Open(open);
		// Only once the frame is in, so a refused one leaves the group's order as it was.
		self.present(frame.presentation, frame.source);
		self.reach.frame(frame.presented, frame.duration.or(frame.lasts));
		self.written(
			frame.source,
			frame.presentation,
			frame.timestamp,
			frame.duration,
			frame.size,
			frame.keyframe,
		);
		Ok(())
	}

	/// Carry on without the open group, which the cache took back while the frame at `timestamp`
	/// was streaming into it: the frames that decode from it are dropped until a keyframe.
	fn lose(&mut self, timestamp: moq_net::Timestamp) -> crate::Result<()> {
		tracing::debug!(?timestamp, "the cache dropped the group being written");
		// The frame took the group with it, so this only ends the group's measurements.
		self.cut_unended()?;
		self.phase = Phase::Skipping;
		self.report_skipped(1);
		Ok(())
	}
}

trait Rendition<R>: Send + Sync {
	fn name(&self) -> &str;
	fn mark(&mut self, change: crate::catalog::Change);
	fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp>;
	fn set(&mut self, config: R) -> crate::Result<()>;
	fn current(&self) -> crate::Result<Option<R>>;
	fn replace(&mut self, config: R) -> crate::Result<()>;
	fn replace_on_drop(&mut self, config: R) -> crate::Result<()>;
	fn raise_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()>;
	fn finish(
		self: Box<Self>,
		span: crate::catalog::Span,
		track: &moq_net::track::Producer,
	) -> crate::Result<Option<crate::catalog::Kept>>;
	fn expire(&self, edge: Option<moq_net::Timestamp>);
	fn measuring(&self) -> bool;
	fn measure(&mut self, measurement: crate::catalog::tracks::Measurement);
	fn fresh_track(&self, info: moq_net::track::Info) -> moq_net::track::Producer;
	fn move_track(&mut self, config: R) -> crate::Result<()>;
	fn join(&self, interval: Option<std::time::Duration>) -> crate::catalog::interval::Member;
	fn estimator(&self) -> crate::catalog::Estimator;
}

impl<E, R> Rendition<R> for crate::catalog::tracks::Rendition<E, R>
where
	E: crate::catalog::hang::CatalogExt,
	R: crate::catalog::RenditionConfig<E>,
{
	fn name(&self) -> &str {
		self.name()
	}

	fn mark(&mut self, change: crate::catalog::Change) {
		self.mark(change)
	}

	fn fresh_track(&self, info: moq_net::track::Info) -> moq_net::track::Producer {
		self.fresh_track(info)
	}

	fn move_track(&mut self, config: R) -> crate::Result<()> {
		self.move_track(config)
	}

	fn join(&self, interval: Option<std::time::Duration>) -> crate::catalog::interval::Member {
		self.join(interval)
	}

	fn estimator(&self) -> crate::catalog::Estimator {
		self.estimator()
	}

	fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		self.timestamp(hint)
	}

	fn set(&mut self, config: R) -> crate::Result<()> {
		self.set(config)
	}

	fn current(&self) -> crate::Result<Option<R>> {
		self.current()
	}

	fn replace(&mut self, config: R) -> crate::Result<()> {
		self.replace(config)
	}

	fn replace_on_drop(&mut self, config: R) -> crate::Result<()> {
		self.replace_on_drop(config)
	}

	fn raise_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()> {
		self.raise_jitter(jitter)
	}

	fn finish(
		self: Box<Self>,
		span: crate::catalog::Span,
		track: &moq_net::track::Producer,
	) -> crate::Result<Option<crate::catalog::Kept>> {
		let rendition = *self;
		Ok(
			crate::catalog::tracks::Rendition::finish(rendition, span, track)?.map(|rendition| crate::catalog::Kept {
				_rendition: Some(Box::new(rendition)),
				_track: track.clone(),
			}),
		)
	}

	fn expire(&self, edge: Option<moq_net::Timestamp>) {
		self.expire(edge)
	}

	fn measuring(&self) -> bool {
		self.measuring()
	}

	fn measure(&mut self, measurement: crate::catalog::tracks::Measurement) {
		self.measure(measurement)
	}
}

impl<C: Container> Producer<C> {
	/// Create a Producer wrapping the given moq-lite producer, muxing into `container`.
	///
	/// A plain media track by default: no buffering, no timeline. Add buffering with
	/// [`with_buffer`](Self::with_buffer); the join interval is wired by the catalog (see
	/// [`catalog::Producer::video`](crate::catalog::Producer::video) and its sibling APIs).
	pub fn new(track: moq_net::track::Producer, container: C) -> Self {
		Self::from_track(track, container, None)
	}
}

impl<C: Container, R> Producer<C, R> {
	fn from_track(track: moq_net::track::Producer, container: C, rendition: Option<Box<dyn Rendition<R>>>) -> Self {
		Self {
			inner: Track::Owned(track),
			container,
			phase: Phase::Idle,
			buffering: Buffering::default(),
			member: None,
			live_edge: None,
			newest: None,
			ended: None,
			start: None,
			floor: None,
			cadence: None,
			marker: None,
			estimator: rendition
				.as_deref()
				.map_or_else(crate::catalog::Estimator::new, Rendition::estimator),
			history: None,
			reach: Default::default(),
			bandwidth: None,
			rendition,
			sent: None,
			held: None,
		}
	}

	/// Only an open group transitions to idle. A cut must preserve skipping and failure.
	fn take_open(&mut self) -> Option<Open> {
		match std::mem::replace(&mut self.phase, Phase::Idle) {
			Phase::Open(open) => Some(open),
			phase => {
				self.phase = phase;
				None
			}
		}
	}
}

impl<C: Container, R: Clone + Send + 'static> Producer<C, R>
where
	crate::Error: From<C::Error>,
{
	pub(crate) fn with_rendition<E>(
		track: moq_net::track::Producer,
		container: C,
		rendition: crate::catalog::tracks::Rendition<E, R>,
	) -> Self
	where
		E: crate::catalog::hang::CatalogExt,
		R: crate::catalog::RenditionConfig<E>,
	{
		Self::from_track(track, container, Some(Box::new(rendition)))
	}

	/// Report the longest group measured so far into the broadcast's join interval, and every
	/// estimate into an initial catalog waiting for them, or not again once the track `ended`.
	fn report(&mut self, ended: bool) {
		if let Some(member) = self.member.as_mut() {
			member.report(self.estimator.interval());
			// A track that ended before measuring declares what it saw, and no longer holds the join
			// interval back.
			if ended {
				member.finish(self.estimator.partial_interval());
				self.member = None;
			}
		}
		self.measure(ended);
		if let Some(rendition) = &self.rendition {
			rendition.expire(self.newest);
		}
	}

	/// Report every estimate, and how much media they cover, into an initial catalog waiting for them.
	fn measure(&mut self, ended: bool) {
		if let Some(rendition) = self.rendition.as_mut().filter(|rendition| rendition.measuring()) {
			rendition.measure(self.estimator.measurement(ended));
		}
	}

	/// Note the frame at `at` as the next one, so a config set before writing it takes effect there.
	pub(crate) fn starting(&mut self, at: moq_net::Timestamp) {
		if let Some(rendition) = &mut self.rendition {
			rendition.mark(crate::catalog::Change::From(at));
		}
	}

	/// Advertise at least `jitter`, which the container says its frames arrive late by.
	pub(crate) fn raise_jitter(&mut self, jitter: std::time::Duration) -> crate::Result<()> {
		let rendition = self.rendition.as_mut().ok_or(crate::Error::NotPublished)?;
		rendition.raise_jitter(jitter)
	}

	/// The config the catalog holds for this track, once one is published.
	pub(crate) fn config(&self) -> crate::Result<R> {
		let rendition = self.rendition.as_ref().ok_or(crate::Error::NotPublished)?;
		rendition.current()?.ok_or(crate::Error::NotPublished)
	}

	/// The catalog key owned by this producer.
	pub fn name(&self) -> &str {
		self.rendition
			.as_ref()
			.map_or(self.inner.name(), |rendition| rendition.name())
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.inner.demand()
	}
}

impl<C: Container, R: crate::catalog::Published> Producer<C, R>
where
	crate::Error: From<C::Error>,
{
	/// Publish or replace this track's catalog config.
	///
	/// Unset jitter and delay keep their published floor; explicitly lowering either is refused.
	/// If an identity field changes, this returns [`crate::Error::IdentityChanged`]. Use
	/// [`Self::reconfigure`] to rotate to a fresh track in that case.
	pub fn set(&mut self, config: R) -> crate::Result<()> {
		self.rendition.as_mut().ok_or(crate::Error::NotPublished)?.set(config)
	}

	/// Modify the published catalog config.
	///
	/// Jitter and delay may not drop below the published value: subscribers sized their buffers for
	/// it.
	pub fn modify(&mut self) -> crate::Result<Guard<'_, R>> {
		let rendition = self.rendition.as_mut().ok_or(crate::Error::NotPublished)?;
		let config = rendition.current()?.ok_or(crate::Error::NotPublished)?;
		Ok(Guard {
			rendition: rendition.as_mut(),
			config: Some(config),
			unwinding: std::thread::panicking(),
		})
	}

	/// Resolve a timestamp on the broadcast's shared clock: `hint`, or the clock's reading now.
	///
	/// A reading comes from the clock rather than media, so one landing inside the newest group
	/// (or on its start) is moved past its latest frame and declared end so a keyframe still opens
	/// a fresh group.
	pub fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		let rendition = self.rendition.as_ref().ok_or(crate::Error::NotPublished)?;
		match hint {
			Some(pts) => rendition.timestamp(Some(pts)),
			None => Ok(crate::start::next_after(&self.inner, rendition.timestamp(None)?, self.newest, self.ended)?.1),
		}
	}
}

impl<R: crate::catalog::Published> Producer<crate::catalog::hang::Wire, R> {
	/// Publish in place unless a decoder change needs a fresh track.
	fn reconfigure_media(&mut self, mut config: R, same_identity: fn(&R, &R) -> bool) -> crate::Result<()>
	where
		R: crate::catalog::RenditionConfig<()>,
		crate::catalog::hang::Wire: for<'a> TryFrom<&'a R, Error = crate::Error>,
	{
		let rendition = self.rendition.as_mut().ok_or(crate::Error::NotPublished)?;
		if rendition
			.current()?
			.is_none_or(|previous| same_identity(&previous, &config))
		{
			return rendition.set(config);
		}
		let container = crate::catalog::hang::Wire::try_from(&config)?;
		container.writable()?;
		let track = rendition.fresh_track(self.inner.info().clone());
		config.set_track(track.name().to_string());
		rendition.move_track(config)?;
		let member = rendition.join(self.member.as_ref().and_then(|member| member.interval()));
		// The entry describes the successor now, so finishing must not report into it.
		let rendition = self.rendition.take().ok_or(crate::Error::NotPublished)?;
		self.finish_in_place()?;
		let mut next = Self::from_track(track, container, Some(rendition));
		next.buffering = std::mem::take(&mut self.buffering);
		next.member = Some(member);
		next.bandwidth = self.bandwidth.take();
		if let Some(claim) = next.bandwidth.as_mut() {
			claim.rebind(&next.inner.demand());
		}
		next.sent = self.sent.take();
		*self = next;
		Ok(())
	}
}

impl Producer<crate::catalog::hang::Wire, hang::catalog::VideoConfig> {
	/// Publish a decoder change under a fresh raw track name.
	///
	/// Identity-preserving changes are published in place, like [`Self::set`]. When an identity
	/// field changes, the current track is finished and a numbered successor is created with the
	/// same measured group interval and buffering configuration.
	pub fn reconfigure(&mut self, config: hang::catalog::VideoConfig) -> crate::Result<()> {
		self.reconfigure_media(config, hang::catalog::VideoConfig::same_identity)
	}
}

impl Producer<crate::catalog::hang::Wire, hang::catalog::AudioConfig> {
	/// Publish a decoder change under a fresh raw track name.
	///
	/// Identity-preserving changes are published in place, like [`Self::set`]. When an identity
	/// field changes, the current track is finished and a numbered successor is created with the
	/// same measured group interval and buffering configuration.
	pub fn reconfigure(&mut self, config: hang::catalog::AudioConfig) -> crate::Result<()> {
		self.reconfigure_media(config, hang::catalog::AudioConfig::same_identity)
	}
}

/// A published rendition config edited in place.
///
/// Dropping it publishes the edit as a dropped [`catalog::Guard`](crate::catalog::Guard) does: a
/// failed publish drops the catalog tracks, and a panic while it is held publishes nothing. Call
/// [`commit`](Self::commit) to get the error instead.
pub struct Guard<'a, R> {
	rendition: &'a mut dyn Rendition<R>,
	config: Option<R>,
	/// Whether the guard opened during an unwind, whose edit is whole and publishes as usual.
	unwinding: bool,
}

impl<R> Guard<'_, R> {
	/// Publish the edited config and return any error.
	pub fn commit(mut self) -> crate::Result<()> {
		let config = self.config.take().expect("config is present until commit");
		self.rendition.replace(config)
	}
}

impl<R> std::ops::Deref for Guard<'_, R> {
	type Target = R;

	fn deref(&self) -> &Self::Target {
		self.config.as_ref().expect("config is present until commit")
	}
}

impl<R> std::ops::DerefMut for Guard<'_, R> {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.config.as_mut().expect("config is present until commit")
	}
}

impl<C: Container, R> Drop for Producer<C, R> {
	/// A group a keyframe closed while buffering is whole, so it ends at its own End rather than
	/// dropping with the unfinished one after it.
	fn drop(&mut self) {
		if let Some(Open {
			previous: Some(Closing { group, end }),
			..
		}) = self.take_open()
		{
			let _ = group.finish_at(end.value());
		}
		if let Some(rendition) = self.rendition.take() {
			drop(rendition);
		}
	}
}

impl<R> Drop for Guard<'_, R> {
	fn drop(&mut self) {
		let Some(config) = self.config.take() else {
			return;
		};
		// A panic that began while the guard was held may have torn the edit: discard it, as the
		// catalog's own guard does.
		if std::thread::panicking() && !self.unwinding {
			return;
		}
		if let Err(err) = self.rendition.replace_on_drop(config) {
			tracing::error!(%err, "refused a modified rendition on guard drop");
		}
	}
}

impl<C: Container, R: Clone + Send + 'static> Producer<C, R>
where
	crate::Error: From<C::Error>,
{
	#[cfg(test)]
	fn bandwidth_ceiling(&self) -> Option<moq_net::bandwidth::Rate> {
		self.bandwidth.as_ref().and_then(|claim| claim.ceiling())
	}

	/// The jitter, bitrate, delay, and framerate measured from the frames written so far.
	///
	/// The catalog doesn't publish it unless its initial publish
	/// [waits](crate::catalog::Config::with_estimate_wait): declare a value on the config to
	/// advertise it.
	pub fn estimate(&self) -> crate::catalog::Estimate {
		self.estimator.estimate()
	}

	/// Record a frame's reorder delay (`PTS - DTS`), raising the measured jitter to the decode
	/// buffer a B-frame stream needs.
	///
	/// A [decode-order](super::Container::decode_order) container measures it from each frame's
	/// [`decode`](Frame::decode) time; for the others, a caller that demuxed one supplies it.
	pub fn reorder(&mut self, delay: std::time::Duration) {
		self.estimator.reorder(delay);
	}

	/// Mark frames at or before `until` as retained history being caught up, rather than live
	/// frames written late.
	///
	/// History never measures [`delay`](crate::catalog::Estimate::delay) against the other tracks:
	/// a publisher replaying a backlog behind the live edge would otherwise advertise the backlog's
	/// age as playout delay for the rest of the track.
	pub fn history(&mut self, until: moq_net::Timestamp) {
		self.history = Some(until);
	}

	/// Whether the next [`write`](Self::write) has to be a keyframe, i.e. no group is currently open
	/// (at the start, or after a [`cut`](Self::cut)).
	///
	/// A stream where every frame is independently decodable (audio) uses this to mark only the first
	/// frame of each group a keyframe: `write(Frame { keyframe: producer.needs_keyframe(), .. })`, so
	/// grouping follows the caller's `cut` boundaries rather than opening a group per frame.
	pub fn needs_keyframe(&self) -> bool {
		!matches!(self.phase, Phase::Open(_))
	}

	/// Whether the container reads [`Frame::decode`]; the others drop it.
	pub(crate) fn decode_order(&self) -> bool {
		self.container.decode_order()
	}

	/// Buffer up to `duration` of frames into each container frame.
	///
	/// When non-zero, frames are buffered and flushed together once the buffered duration exceeds
	/// it, or a keyframe arrives, packing multiple samples into one container frame (e.g. a CMAF
	/// moof+mdat). Zero (the default) flushes each frame immediately.
	///
	/// This is the publisher-side counterpart to the consumer's max delay, and the one
	/// knob here that genuinely *adds* delay. A batch's oldest frame reaches the transport
	/// as late as the batch's span, so the [`estimate`](Self::estimate) reports that span as
	/// `jitter`; declare it in the config for the catalog to carry it. A group a
	/// keyframe closes ends only once the next group's first batch flushes or the producer ends,
	/// since a CMAF fragment may start that group below the keyframe.
	pub fn with_buffer(mut self, duration: std::time::Duration) -> Self {
		self.buffering.duration = duration;
		self
	}

	/// Report the longest group measured through `member` into the broadcast's join interval.
	pub(crate) fn with_member(mut self, member: Option<crate::catalog::interval::Member>) -> Self {
		self.member = member;
		self
	}

	/// Claim this track's locally measured peak bitrate on `allocator`.
	///
	/// A passthrough track has no configured ceiling, so it reserves the measured
	/// maximum instead: nothing until the first 1 s window closes, then only
	/// upward. A co-resident encoder targets what is left. The claim is named
	/// `bandwidth` so it is not confused with the catalog-gate `Reserved`.
	pub fn with_bandwidth(mut self, allocator: moq_net::bandwidth::Allocator) -> Self {
		self.bandwidth = Some(crate::catalog::Claim::new(allocator));
		self
	}

	/// Count every frame this track writes into `sent`, which its catalog reports.
	pub(crate) fn with_sent(mut self, sent: std::sync::Arc<crate::stats::Sent>) -> Self {
		self.sent = Some(sent);
		self
	}

	/// Report `frames` frames the source produced but never handed to this track, such as ones an
	/// encoder fell behind on, in its catalog's [`stats`](crate::catalog::Producer::stats).
	pub fn report_skipped(&self, frames: u64) {
		if let Some(sent) = &self.sent {
			sent.skip(frames);
		}
	}

	/// Report the encoder's latest target bitrate in its catalog's
	/// [`stats`](crate::catalog::Producer::stats). The catalog's `bitrate` stays the maximum.
	pub fn report_bitrate(&self, bitrate: moq_net::bandwidth::Rate) {
		if let Some(sent) = &self.sent {
			sent.target(bitrate);
		}
	}

	/// Count a written frame. Only video keyframes count as keyframes: elsewhere the bit only
	/// marks where a group starts.
	fn count(&self, bytes: usize, keyframe: bool) {
		if let Some(sent) = &self.sent {
			let keyframe = keyframe && self.container.kind() == Kind::Video;
			sent.add(1, bytes, keyframe.into());
		}
	}

	/// Raise the standing claim when the catalog estimate has a new peak.
	fn claim(&mut self) {
		let Some(bandwidth) = self.bandwidth.as_mut() else {
			return;
		};
		bandwidth.update(&self.inner.demand(), self.estimator.estimate().bitrate);
	}

	/// The underlying moq-lite track producer. Read-only; mutating it directly
	/// would sidestep group/keyframe invariants.
	pub fn track(&self) -> &moq_net::track::Producer {
		&self.inner
	}

	/// The start of the newest group the track holds, in its timescale, a discontinuity's marker
	/// included: a group starting below it would be a rewind.
	pub(crate) fn newest_start(&self) -> Option<moq_net::Timestamp> {
		let scale = self.inner.info().timescale?;
		moq_net::Timestamp::new(self.inner.largest()?.group, scale).ok()
	}

	/// The exclusive presentation end earlier groups have reached, if any.
	///
	/// A source with no timestamp of its own (a section, a PES without PTS) lands on it. It is
	/// not a floor: a keyframe may start below it (see [`write`](Self::write)).
	pub fn live_edge(&self) -> Option<moq_net::Timestamp> {
		self.live_edge
	}

	/// Write a frame to the track.
	///
	/// A keyframe closes any open group and starts a new one. A non-keyframe extends the current
	/// group; if no group is open it returns [`MissingKeyframe`](super::MissingKeyframe), so a caller
	/// joining mid-stream can skip frames until the first keyframe. A source where every frame is
	/// independently decodable (audio) marks only the first frame of each group a keyframe (see
	/// [`needs_keyframe`](Self::needs_keyframe)) so the group spans more than one frame.
	///
	/// A group starts at its keyframe's timestamp, in the track's timescale, and every frame of a
	/// group presents after every frame of the groups before it. Frames within a group may still
	/// reorder (B-frames, open-GOP leading pictures). A keyframe that doesn't start after the newest
	/// frame written continues the open group, as at a splice whose keyframe dips below the old
	/// content's last frames. A later frame presenting at or before the previous groups' newest,
	/// such as a leading picture after a splice, is dropped and counted as
	/// [skipped](Self::report_skipped), and so is a keyframe at or before the newest frame with no
	/// group open, such as after a [`cut`](Self::cut), with the frames after it until a keyframe
	/// opens a group.
	///
	/// Group starts strictly increase, and no group starts inside the span of one that ended whole
	/// at a [`cut`](Self::cut)'s end. So with no group open, a keyframe past the newest frame but at
	/// the latest group's start, such as media resuming right at a
	/// [discontinuity](Self::discontinuity)'s marker, or below that end, such as one a cadence or a
	/// rounded duration estimated past it, is stamped at the first start past both. A frame at that
	/// keyframe's own timestamp, such as the picture its parameter sets precede, is stamped with
	/// it, and the group's End is still estimated from the source's timestamps, so a move never
	/// adds up across groups.
	///
	/// Group starts never go backwards: a keyframe below the start of the latest group, or any
	/// frame below the start of the group before its own, returns
	/// [`TimestampRewind`](super::TimestampRewind) with the refused timestamp and that start,
	/// without writing, the way an oversized frame is refused. That is a restart, which is a new
	/// broadcast.
	///
	/// In a [decode-order](super::Container::decode_order) container, a frame with a
	/// [`decode`](Frame::decode) time is judged by it instead, and groups by decode time: those
	/// never decrease within a group, so one decoding below the newest frame closes the open group
	/// and is dropped, with the frames after it until a keyframe past the newest. The transport
	/// carries each frame's decode time. Elsewhere decode times are ignored and the transport
	/// carries the latest presentation time so far in the group, which never decreases either,
	/// while the payload keeps the frame's own.
	pub fn write(&mut self, frame: Frame) -> crate::Result<()> {
		self.write_accepted(frame).map(|_| ())
	}

	/// Write a frame and report whether the producer accepted it. A frame can be skipped without an
	/// error when it cannot join the current group, which callers may need to distinguish from a
	/// published frame when maintaining derived metadata.
	pub(crate) fn write_accepted(&mut self, mut frame: Frame) -> crate::Result<bool> {
		self.check_failed()?;
		timed(frame.timestamp, frame.duration)?;
		if !self.container.decode_order() {
			frame.decode = None;
		}
		if let Some(decode) = frame.decode {
			timed(decode, None)?;
		}
		// Before a keyframe cuts the open group or the buffer takes the frame, so a refused frame
		// leaves both as they were.
		self.container.check(&frame)?;
		let presentation = frame.timestamp;
		let source = frame.decode.unwrap_or(presentation);
		let Some(timestamp) = self.prepare(source, frame.keyframe, frame.decode.is_some())? else {
			return Ok(false);
		};
		self.place(&mut frame, source, timestamp)?;

		let Phase::Open(open) = &mut self.phase else {
			unreachable!("prepare opens a group");
		};
		// Buffer or write the frame.
		if self.buffering.duration.is_zero() {
			let (duration, bytes) = (frame.duration, frame.payload.len());
			let (presented, keyframe) = (frame.timestamp, frame.keyframe);
			if let Err(err) = self
				.container
				.write(&mut Writer::new(&self.inner, &mut open.created), &[frame])
			{
				// A refused first frame leaves no group, so the next write has to open one.
				if open.created.is_none() {
					self.phase = Phase::Idle;
				}
				return Err(err.into());
			}
			// Only once the frame is in, so a refused one leaves the group's order as it was.
			self.present(presentation, source);
			// Only what the container accepted is measured. A rejected frame (too large for the
			// group, a timestamp that won't convert) leaves the producer usable, and the estimate's
			// extrema never fall, so counting one would inflate the catalog for good.
			self.written(source, presentation, timestamp, duration, bytes, keyframe);
			self.reach.frame(presented, duration);
			self.marker = None;
		} else {
			// Buffered frames count toward the rates on the way in instead. The flush that eventually
			// writes them takes the track down with it when it fails, so there is nothing to unwind.
			// Their place in the write order waits for that flush, which is when the transport has them.
			let (duration, bytes) = (frame.duration, frame.payload.len());
			self.reach.frame(frame.timestamp, duration);
			open.buffer.push(frame);
			self.marker = None;
			let full = open.buffered_span() >= self.buffering.duration;
			self.present(presentation, source);
			self.estimator.rate(presentation, bytes);
			self.observe_end(source, timestamp, duration);
			self.mark(presentation, timestamp);

			// Flush if the buffered span has reached the buffer duration.
			if full {
				let mut open = self.take_open().expect("just buffered into it");
				let flushed = self.flush(&mut open, None);
				self.phase = Phase::Open(open);
				flushed?;
			}
		}
		// The group may outlast the wait, which is bounded by the media written rather than cut.
		self.measure(false);

		Ok(true)
	}

	/// Check `timestamp` against the groups before it and open a group for a keyframe, returning
	/// the timestamp to write the frame at, or `None` to drop it.
	///
	/// `decoded` says `timestamp` is a decode time, which never decreases within a group; a
	/// presentation time may, with B-frames.
	fn prepare(
		&mut self,
		timestamp: moq_net::Timestamp,
		keyframe: bool,
		decoded: bool,
	) -> crate::Result<Option<moq_net::Timestamp>> {
		// A frame sharing the moved keyframe's source timestamp goes with it, as the picture after
		// its parameter sets does.
		let source = timestamp;
		let timestamp = match self.phase {
			Phase::Open(Open {
				moved: Some((moved, at)),
				..
			}) if timestamp == moved => at,
			_ => timestamp,
		};
		let floor = match keyframe {
			true => self.start,
			false => self.floor,
		};
		if let Some(floor) = floor
			&& timestamp_lt(timestamp, floor)
		{
			return Err(super::TimestampRewind { timestamp, floor }.into());
		}
		// Every frame of a group presents after every frame of the groups before it, so a keyframe
		// that doesn't start after the newest frame written continues the open group: a splice whose
		// keyframe dips below the old content's last frames, as a TS content join does, publishes
		// one longer group. With no group open, as after bytes were lost, it has nothing to continue
		// and is dropped like the frames that follow it, until a keyframe past the newest frame.
		if keyframe
			&& let Some(newest) = self.newest
			&& !timestamp_lt(newest, timestamp)
		{
			return match &mut self.phase {
				Phase::Open(open) if !decoded || !timestamp_before(timestamp, newest) => {
					open.continues(timestamp);
					Ok(Some(timestamp))
				}
				_ => self.skip(timestamp),
			};
		}
		// A group's decode times never decrease, so a frame decoding below the newest closes the
		// open group, and it and the frames after it are dropped until a keyframe past the newest.
		if decoded
			&& matches!(self.phase, Phase::Open(_))
			&& let Some(newest) = self.newest
			&& timestamp_before(timestamp, newest)
		{
			return self.skip(timestamp);
		}

		// A keyframe opens a group keyed by its timestamp, which has to start after every group the
		// track holds. With one open, a keyframe that doesn't, such as parameter sets and the picture
		// they precede written as two keyframes at one timestamp, continues it instead. With none
		// open, nor may it start inside the span of the group a cut ended whole, which runs to its
		// End: one at the latest group's start, such as media resuming right where a break's marker
		// sits, or below that End, as after an End estimated from a cadence or a rounded duration,
		// is stamped at the first start past both. One below the latest group's start is refused,
		// before anything changes.
		let mut timestamp = timestamp;
		if keyframe {
			match &mut self.phase {
				Phase::Open(open) => {
					// Distinct media times can round down to the same transport tick.
					let key = crate::start::opens(&self.inner, timestamp)?;
					let latest = self
						.newest
						.map(|last| crate::start::key(&self.inner, last))
						.transpose()?;
					if key.is_none_or(|key| key <= open.key || Some(key) <= latest) {
						open.continues(timestamp);
						return Ok(Some(timestamp));
					}
				}
				_ => {
					let (_, at) = crate::start::resume(&self.inner, timestamp, self.newest, self.ended)?;
					if at != timestamp {
						tracing::debug!(?timestamp, ?at, "a keyframe starts past the group before it");
					}
					timestamp = at;
				}
			}
			let key = crate::start::key(&self.inner, timestamp)?;
			// The keyframe cuts the previous group, its timestamp the boundary where that group's
			// content ends.
			let previous = self.close_at(Some(timestamp), true)?;
			// Measured from the source, so a moved start never adds up across groups.
			self.floor = self.start.replace(source);
			// Created on the track, keyed by its first frame, once the container writes that.
			self.phase = Phase::Open(Open {
				created: None,
				key,
				previous,
				buffer: self.buffering.take(),
				keyframe: timestamp,
				tainted: false,
				moved: (timestamp != source).then_some((source, timestamp)),
				ceiling: self.newest,
				source_end: None,
				end: None,
				last_duration: None,
				previous_timestamp: None,
				presented: None,
				reordered: false,
			});
			return Ok(Some(timestamp));
		}

		match &mut self.phase {
			// No group yet and this delta can't anchor one. The caller (e.g. a mid-stream join)
			// decides whether to skip until the first keyframe.
			Phase::Idle | Phase::Failed => return Err(super::MissingKeyframe.into()),
			Phase::Skipping => return Ok(self.drop_frame(timestamp)),
			// A frame presenting with the groups before its own, such as a leading picture after a
			// splice, is dropped: it references pictures from before the splice, or shows new
			// content while the old still plays.
			Phase::Open(open) if open.ceiling.is_some_and(|ceiling| !timestamp_lt(ceiling, timestamp)) => {
				open.tainted = true;
				return Ok(self.drop_frame(timestamp));
			}
			// A later leading picture of the same keyframe may reference the dropped one.
			Phase::Open(open) if open.tainted && timestamp_lt(timestamp, open.keyframe) => {
				return Ok(self.drop_frame(timestamp));
			}
			Phase::Open(_) => {}
		}

		Ok(Some(timestamp))
	}

	/// Move `frame`, which [`prepare`](Self::prepare) placed `at`.
	fn place(&mut self, frame: &mut Frame, source: moq_net::Timestamp, at: moq_net::Timestamp) -> crate::Result<()> {
		Ok(moved(frame, source, at)?)
	}

	/// Note a frame's presentation time, marking the group reordered when it presents below its
	/// predecessor, and the reorder delay it needs.
	fn present(&mut self, presentation: moq_net::Timestamp, decode: moq_net::Timestamp) {
		if let Phase::Open(open) = &mut self.phase {
			open.reordered |= open.presented.is_some_and(|previous| presentation < previous);
			open.presented = Some(presentation);
		}
		if let Ok(delay) = presentation.checked_sub(decode)
			&& let Ok(delay) = std::time::Duration::try_from(delay)
			&& !delay.is_zero()
		{
			self.estimator.reorder(delay);
		}
	}

	/// Close the open group without an end and drop `timestamp`'s frame and those decoding from it,
	/// until a keyframe opens a group.
	fn skip(&mut self, timestamp: moq_net::Timestamp) -> crate::Result<Option<moq_net::Timestamp>> {
		if matches!(self.phase, Phase::Open(_)) {
			self.cut_unended()?;
		}
		self.phase = Phase::Skipping;
		Ok(self.drop_frame(timestamp))
	}

	/// Count a frame that presents with the groups before it as skipped rather than writing it,
	/// returning `None` for [`prepare`](Self::prepare) to report.
	fn drop_frame(&self, timestamp: moq_net::Timestamp) -> Option<moq_net::Timestamp> {
		tracing::debug!(
			?timestamp,
			"dropping a frame that presents before an earlier group ends"
		);
		self.report_skipped(1);
		None
	}

	/// Measure and report a frame the group accepted unbuffered.
	fn written(
		&mut self,
		source: moq_net::Timestamp,
		presentation: moq_net::Timestamp,
		at: moq_net::Timestamp,
		duration: Option<moq_net::Timestamp>,
		bytes: usize,
		keyframe: bool,
	) {
		self.estimator.rate(presentation, bytes);
		self.order(presentation);
		self.count(bytes, keyframe);
		self.observe_end(source, at, duration);
		self.mark(presentation, at);
	}

	/// Tell the rendition of a frame taken, so a later catalog change lands past it however fast the
	/// media is written.
	fn mark(&mut self, presentation: moq_net::Timestamp, at: moq_net::Timestamp) {
		if let Some(rendition) = &mut self.rendition {
			rendition.mark(crate::catalog::Change::Past(super::later(presentation, at)));
		}
	}

	/// Place a written frame in the write order, unless it is history; see [`Self::history`].
	fn order(&mut self, timestamp: moq_net::Timestamp) {
		if self.history.is_none_or(|until| timestamp_lt(until, timestamp)) {
			self.estimator.order(timestamp);
		}
	}

	/// Cut the current group, flushing buffered frames and closing it.
	///
	/// `end` bounds the final buffered frame when the publisher knows where the
	/// group's content stops. Without it, the sample cadence estimates the end.
	/// An unreordered media group, or one given an
	/// explicit bound, ends whole there, so the next group starts at or after it (see
	/// [`write`](Self::write)). The next write must be a keyframe. An explicit bound
	/// below a frame the group holds, in the track's timescale, returns
	/// [`InvalidEnd`](super::InvalidEnd) without flushing or closing the group. A bound at or past
	/// the source timestamp of a keyframe [`write`](Self::write) moved past an earlier group's end
	/// is the source's: the group ends at the moved keyframe instead.
	pub fn cut(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.close_at(end, false)?;
		if let Some(end) = end {
			self.reach.end(end);
		}
		Ok(())
	}

	/// [`cut`](Self::cut) at `end`, where a keyframe opens the `next` group straight after, which
	/// takes the closed group while buffering keeps its own start unknown (see [`Open::previous`]).
	fn close_at(&mut self, end: Option<moq_net::Timestamp>, next: bool) -> crate::Result<Option<Closing>> {
		let bound = self.bound(end)?;
		let sample_end = bound.or_else(|| self.estimated_end());
		// Without a bound, the group's media still lasts past its last frame's timestamp. A data item
		// has no cadence to last for, so its estimate stays out of the bitrate.
		let measured = end.or(sample_end.filter(|_| self.container.kind() != Kind::Data));
		self.close(measured, bound, sample_end, None, next)
	}

	/// [`cut`](Self::cut) at `end`, which says nothing of where the track ends.
	pub(crate) fn cut_group(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.close_at(end, false).map(|_| ())
	}

	/// Close the current group without declaring where it ends, for a source that can't tell where
	/// its last frame stops. The next write must be a keyframe.
	pub(crate) fn cut_unended(&mut self) -> crate::Result<()> {
		self.close(None, None, None, None, false).map(|_| ())
	}

	/// [`cut`](Self::cut) the current group ahead of a keyframe at `next`, ending it at `known`, an
	/// end its source measured past its newest frame, else at its estimated end. An end past `next`
	/// would move the keyframe off its own time, so the group ends at `next` instead, or declares no
	/// end when `next` isn't past its newest frame. The next write must be a keyframe.
	pub(crate) fn cut_before(
		&mut self,
		next: moq_net::Timestamp,
		known: Option<moq_net::Timestamp>,
	) -> crate::Result<()> {
		let key = |timestamp| crate::start::key(&self.inner, timestamp).ok();
		let past_newest = |end| self.newest.is_some_and(|newest| key(end) > key(newest));
		let known = known.filter(|known| past_newest(*known));
		if known
			.or_else(|| self.estimated_end())
			.is_some_and(|end| key(end) > key(next))
		{
			return match past_newest(next) {
				true => self.cut(Some(next)),
				false => self.cut_unended(),
			};
		}
		self.cut(known)
	}

	/// Where a group cut at `end` ends: there, or at its moved keyframe when only that frame
	/// presents past it.
	fn bound(&self, end: Option<moq_net::Timestamp>) -> crate::Result<Option<moq_net::Timestamp>> {
		// A group never ends below a frame of its own, compared in the track's timescale as
		// `finish_at` checks it.
		let key = |timestamp| crate::start::key(&self.inner, timestamp).ok();
		let (Some(end), Some(newest)) = (end, self.newest) else {
			return Ok(end);
		};
		let Phase::Open(open) = &self.phase else {
			return Ok(Some(end));
		};
		if key(end) >= key(newest) {
			return Ok(Some(end));
		}
		match open.moved {
			Some((source, at)) if key(at) == key(newest) && key(end) >= key(open.source_end.unwrap_or(source)) => {
				Ok(Some(at))
			}
			_ => Err(super::InvalidEnd.into()),
		}
	}

	/// Close the current group, using `sample_end` to time its last buffered sample.
	///
	/// The group ends whole at `whole`, else at a bound the caller knows, such as the next
	/// keyframe, else at the estimated media end, so a reader can tell the group
	/// starting there continues it. The estimate measures to `measured`, the source's
	/// end, which a moved keyframe can put below `bound`. Returns the group for the `next` one to
	/// finish, as [`close_open`](Self::close_open) does.
	fn close(
		&mut self,
		measured: Option<moq_net::Timestamp>,
		bound: Option<moq_net::Timestamp>,
		sample_end: Option<moq_net::Timestamp>,
		whole: Option<moq_net::Timestamp>,
		next: bool,
	) -> crate::Result<Option<Closing>> {
		// Before the flush, which can fail: an unbounded cut leaves the measurement open to fold
		// into the next group anyway.
		self.estimator.cut(measured);
		self.claim();

		let closing = match self.take_open() {
			// The group is gone from here whether or not closing it succeeds, so one that fails to
			// close fails with the cause rather than staying open for the next write to continue.
			Some(open) => self.close_open(open, bound, sample_end, whole, next)?,
			None => None,
		};
		self.report(false);
		Ok(closing)
	}

	/// [`close`](Self::close) `open`: flush its buffer and finish it, raising the live edge to
	/// what it reached. With an end known, it ends whole there rather than only closing. While
	/// buffering, a group a keyframe closes for the `next` one is returned for that one to finish
	/// once its own start is known (see [`Open::previous`]).
	fn close_open(
		&mut self,
		mut open: Open,
		bound: Option<moq_net::Timestamp>,
		sample_end: Option<moq_net::Timestamp>,
		whole: Option<moq_net::Timestamp>,
		next: bool,
	) -> crate::Result<Option<Closing>> {
		// Where this group's content stops: the last sample's end, else the
		// caller's bound, else the furthest point we wrote.
		let reached = match (sample_end.or(bound), open.end) {
			(Some(bound), Some(written)) => Some(super::later(written, bound)),
			(bound, written) => bound.or(written),
		};
		let tail_end = sample_end.filter(|_| !open.reordered);
		// Media ends whole where its last frame does, when known. A data track's
		// items have no cadence to estimate that from.
		let estimated = tail_end.filter(|_| self.container.kind() != Kind::Data);
		let end = whole.or(bound).or(estimated);

		let mut written = self.flush(&mut open, tail_end);
		// A group whose first frame was never written holds nothing to end.
		if written.is_ok() && open.created.is_some() {
			let mut writer = Writer::new(&self.inner, &mut open.created);
			written = self.container.finish_group(&mut writer, tail_end).map_err(Into::into);
		}
		// The flush that created the group settled the one before, unless nothing created it. That one
		// was whole, whatever became of this one.
		let settled = match open.previous.take() {
			Some(previous) => self.finish_closing(previous, None),
			None => Ok(()),
		};
		written.and(settled)?;
		self.buffering.recycle(open.buffer);

		let Some(group) = open.created else {
			return Ok(None);
		};
		let mut closing = None;
		match end.and_then(|end| crate::start::end(&self.inner, group.start, end)) {
			Some(end) if next && !self.buffering.duration.is_zero() => closing = Some(Closing { group, end }),
			Some(end) => {
				group.finish_at(end.value())?;
				self.ended = Some(end);
			}
			None => {
				#[expect(
					deprecated,
					reason = "drops the writer instead in 0.23, as an unknown bound must not become an end"
				)]
				group.finish()?;
			}
		}
		// Only a closed group reaches anything; a cut with none open names a point nothing reached.
		if let Some(end) = reached {
			self.raise_live_edge(end);
		}
		Ok(closing)
	}

	/// Settle a buffered group's end and record it once the group's successor is known.
	fn finish_closing(&mut self, Closing { group, end }: Closing, start: Option<u64>) -> crate::Result<()> {
		if let Some(end) = finish_group(group, Some(end), start)? {
			self.ended = Some(end);
		}
		Ok(())
	}

	fn raise_live_edge(&mut self, timestamp: moq_net::Timestamp) {
		if self.live_edge.is_none_or(|edge| !timestamp_lt(timestamp, edge)) {
			self.live_edge = Some(timestamp);
		}
	}

	/// Raise the furthest presentation point written, for [`cut`](Self::cut) to report, from the
	/// `source` timestamp of a frame written `at`. Estimates follow the source, so a keyframe a group
	/// start moved never pushes the next estimated End, and the move after it, further.
	fn observe_end(
		&mut self,
		timestamp: moq_net::Timestamp,
		at: moq_net::Timestamp,
		duration: Option<moq_net::Timestamp>,
	) {
		// At full precision, so the group's floor is its highest frame as `finish_at` sees it.
		self.newest = Some(self.newest.map_or(at, |newest| super::later(newest, at)));
		let Phase::Open(open) = &mut self.phase else {
			return;
		};
		// Either order stepping back is a reorder: a frame after a keyframe a group start moved can
		// publish below it, so the source's order alone misses it.
		open.reordered |= open
			.previous_timestamp
			.is_some_and(|(previous, published)| timestamp < previous || timestamp_before(at, published));
		if let Some((previous, _)) = open.previous_timestamp
			&& let Ok(delta) = timestamp.checked_sub(previous)
			&& !delta.is_zero()
		{
			self.cadence = Some(delta);
		}
		open.previous_timestamp = Some((timestamp, at));
		open.source_end = Some(open.source_end.map_or(timestamp, |end| super::later(end, timestamp)));

		// Timestamp and duration can be at different scales, so add them in micros; the
		// sub-microsecond rounding that costs is far below a segment boundary.
		let Ok(micros) = timestamp.as_micros() else { return };
		let Ok(extra) = duration.map_or(Ok(0), |duration| duration.as_micros()) else {
			return;
		};
		let Ok(micros) = u64::try_from(micros + extra) else {
			return;
		};
		let Ok(end) = moq_net::Timestamp::from_micros(micros) else {
			return;
		};
		if duration.is_some() {
			self.estimator.reach(end);
		}
		if open.end.is_none_or(|prev| end >= prev) {
			open.end = Some(end);
			open.last_duration = duration.filter(|duration| !duration.is_zero());
		}
	}

	/// Exclusive group end from a known duration or the observed sample cadence, never below the
	/// newest frame, which a sum rounded to the microsecond can fall under on a finer track.
	fn estimated_end(&self) -> Option<moq_net::Timestamp> {
		let Phase::Open(open) = &self.phase else {
			return None;
		};
		let last = open.end?;
		let end = match open.last_duration {
			Some(_) => last,
			None => add_micros(last, self.cadence?)?,
		};
		Some(self.newest.map_or(end, |newest| super::later(end, newest)))
	}

	/// Publish a marker group standing for a break in the timeline: content stopped, and
	/// whatever comes next does not continue it.
	///
	/// Call this whenever the timeline is about to jump -- pausing an encoder, switching
	/// source, resuming on a re-anchored clock. Without it a break is invisible: the next
	/// group looks exactly like the one that would have followed, and a consumer bounding a
	/// sample by the next group's first frame hands it the entire gap as its duration. That
	/// produced a 2405 second video sample out of a publisher that had been paused 40 minutes.
	/// Group starts alone can't rule a pause out, so this
	/// marker is the only thing that can say one happened.
	///
	/// It also fixes what a subscriber joining mid-break sees. A subscription starts at the
	/// track's latest group, and creating this one advances that -- so a late joiner lands on
	/// the marker and waits for real media, instead of being served the group from *before*
	/// the break as though it were live.
	///
	/// Audio and video write one empty frame one unit of the track's timescale before the exclusive
	/// end of the previous epoch, so what resumes at that end starts after it, but always after the
	/// latest frame written, even when it has no duration. Nor below the end a [`cut`](Self::cut) gave the closing group,
	/// whose span runs to there: the marker starts at that end. That object exists on
	/// moq-transport, so the live edge moves immediately; a consumer MUST NOT submit it to a
	/// decoder. An empty payload is data on a data track, so its marker is one object with no
	/// bytes at all, not even the container's timestamp. The next [`write`](Self::write) opens the
	/// group after the marker, which it has to start after: group starts strictly increase, so a
	/// keyframe at the marker is stamped one unit past it.
	///
	/// Before anything is written there is no timeline to break, so it publishes nothing. Nor does
	/// it while the track's newest group is already a marker with nothing written since.
	///
	/// To bound the closing group's final frame, [`cut(end)`](Self::cut) before calling this.
	/// Otherwise the open group closes without an estimated end: what resumes may land sooner
	/// than one estimated frame later (a capture that reopens at once), and a guessed end past
	/// it would read as a rewind to every consumer.
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		self.check_failed()?;
		// The track already ends on a marker, so this break is declared.
		if self.marker.is_some() && self.marker == self.inner.largest().map(|largest| largest.group) {
			return Ok(());
		}
		// The live edge once the open group closes, which raises it to the furthest point written.
		let edge = match self.phase {
			Phase::Open(Open { end: Some(end), .. }) if self.live_edge.is_none_or(|edge| !timestamp_lt(end, edge)) => {
				Some(end)
			}
			_ => self.live_edge,
		};
		// The marker starts one unit of the track's timescale before the live edge, so media
		// resuming right at the edge still starts after it, but strictly after the latest frame.
		let marker = match edge {
			// Nothing was written, so there is no timeline to break.
			None => None,
			Some(edge) => {
				// Nor inside the span of a group a cut ended whole, which runs to its End.
				Some(crate::start::before(&self.inner, edge, self.newest, self.ended)?)
			}
		};
		self.close(None, None, None, marker, false)?;
		// Nothing is measured across the break: the frames still open on this side have no end, and
		// the gap to the far side is not a frame duration.
		self.estimator.discontinuity();
		self.cadence = None;
		let Some(timestamp) = marker else {
			return Ok(());
		};
		let mut group = None;
		let mut writer = Writer::new(&self.inner, &mut group);
		match self.container.kind() {
			Kind::Data => writer.write_frame(timestamp, Bytes::new())?,
			Kind::Audio | Kind::Video => self.container.write(
				&mut writer,
				&[Frame {
					timestamp,
					decode: None,
					payload: Bytes::new(),
					keyframe: false,
					duration: None,
				}],
			)?,
		}
		if let Some(group) = group {
			#[expect(
				deprecated,
				reason = "a marker spans to wherever the media resumes, which is unknown here"
			)]
			group.finish()?;
		}
		self.marker = self.inner.largest().map(|largest| largest.group);
		Ok(())
	}

	/// Flush any buffered frames into `open` without closing it.
	///
	/// Backfills the per-sample duration the source didn't provide. A CMAF fragment
	/// reconstructs each sample's DTS by accumulating durations, so every non-final
	/// sample packed into one fragment needs one or the decoder collapses their
	/// timestamps. Frames are in decode order, so a sample's duration is the gap to the
	/// next buffered sample; the final sample borrows `next` (the timestamp of the
	/// keyframe that rolled the group over), which is already in hand so this adds no
	/// latency. Frames that already carry a duration (e.g. fMP4 passthrough) keep it,
	/// and a backwards gap (a B-frame whose successor presents earlier) is left unset.
	/// Containers that don't use per-frame durations (Legacy, LOC) ignore the field.
	/// The boundary is converted into the frame's own scale first, so the duration
	/// stays exact in native ticks; a micros round-trip would quantize scales like
	/// 90 kHz (3003 ticks is not a whole number of micros) and fMP4 would refuse
	/// the inexact `trun` conversion.
	fn flush(&mut self, open: &mut Open, next: Option<moq_net::Timestamp>) -> crate::Result<()> {
		if open.buffer.is_empty() {
			return Ok(());
		}

		for i in 0..open.buffer.len() {
			if open.buffer[i].duration.is_some() {
				continue;
			}
			// A sample lasts until the next one decodes.
			let decode = open.buffer[i].decode.unwrap_or(open.buffer[i].timestamp);
			let boundary = (open.buffer.get(i + 1))
				.map(|f| f.decode.unwrap_or(f.timestamp))
				.or(next);
			if let Some(boundary) = boundary
				&& let Some(scale) = decode.scale()
				&& let Ok(boundary) = boundary.convert(scale)
				&& let Ok(duration) = boundary.checked_sub(decode)
			{
				open.buffer[i].duration = Some(duration);
			}
		}

		self.container
			.write(&mut Writer::new(&self.inner, &mut open.created), &open.buffer)?;
		// The track holds this group now, so the one before it knows where it starts.
		if let Some(start) = open.created.as_ref().map(|group| group.start)
			&& let Some(previous) = open.previous.take()
		{
			self.finish_closing(previous, Some(start))?;
		}
		// The batch reaches the transport at once, so its earliest frame is as late as the span to its
		// latest. That is jitter, not delay: the latest frame isn't late at all.
		self.estimator.burst(open.buffered_span());
		// Counted only once written: an abort discards the buffer, and those frames were never sent.
		for frame in open.buffer.drain(..) {
			self.order(frame.timestamp);
			self.count(frame.payload.len(), frame.keyframe);
		}
		Ok(())
	}

	/// Finish the track, flushing any buffered frames and closing any open group, and return
	/// the [`Finished`] track.
	///
	/// Its catalog entry stays listed with the span the frames cover, under the catalog's
	/// [history cutoff](crate::catalog::Config::with_max_age), when the end is known: declared on the
	/// config, by the last frame's duration, or by a last [`cut`](Self::cut). Otherwise it leaves with
	/// the returned track.
	///
	/// A finish that fails drops the track instead, so it can't be retried.
	pub fn finish(self) -> crate::Result<Finished<C, R>> {
		self.finish_at(None)
	}

	/// [`finish`](Self::finish), declaring the exclusive `end` of the media when the source knows it,
	/// so the catalog lists the whole span and its history keeps the track.
	///
	/// `end` has to be past everything published: after the timestamp of a frame without a
	/// duration, and at or after the end a duration or an earlier [`cut`](Self::cut) declared. Any
	/// other, an unscaled one included, is [`InvalidEnd`](super::InvalidEnd) and drops the track
	/// unfinished. A track with no frames leaves the catalog at once, as nothing reaches its end.
	pub fn finish_at(mut self, end: Option<moq_net::Timestamp>) -> crate::Result<Finished<C, R>> {
		let name = self.name().to_string();
		self.finish_in_place_at(end)?;
		let hold = self.held.take();
		Ok(Finished {
			producer: self,
			name,
			hold,
		})
	}

	/// Flush and finish the track, for an owner that keeps this producer. A track that cannot
	/// close its last group is [given up](Self::fail) instead.
	pub(crate) fn finish_in_place(&mut self) -> crate::Result<()> {
		self.finish_in_place_at(None)
	}

	/// Flush and finish the track at an explicit endpoint when one is known.
	pub(crate) fn finish_in_place_at(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		self.check_failed()?;
		if let Err(cause) = self.close_last(end) {
			// A track that cannot close its last group must not read as complete.
			self.fail();
			return Err(cause);
		}
		// The producer keeps its own clone, whose appends the end refuses.
		drop(self.inner.clone().finish()?);
		self.report(true);
		// A finished track may be kept around, but its media stops holding the other tracks back.
		self.estimator.discontinuity();
		let Some(rendition) = self.rendition.take() else {
			let track = self.inner.owned().clone();
			self.inner.release();
			self.held = Some(crate::Hold::one(crate::catalog::Kept {
				_rendition: None,
				_track: track,
			}));
			return Ok(());
		};
		// No frame gives the window a start, so there is no history to keep: the entry and the name go
		// now rather than with a hold.
		if end.is_some() && self.reach.span().start.is_none() {
			drop(rendition);
			self.inner.release();
			return Ok(());
		}
		let kept = rendition.finish(self.reach.span(), &self.inner)?;
		self.held = kept.map(crate::Hold::one);
		self.inner.release();
		Ok(())
	}

	/// Close the last group at `end`, checked against what was published even when no group is open.
	fn close_last(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		if let Some(end) = end {
			let info = self.inner.info();
			if info.timescale.is_some() && end.scale().is_none() {
				return Err(super::InvalidEnd.into());
			}
			// Only checked: the catalog declares the caller's exact end.
			info.rescale(end)?;
			// Buffered frames count, since they were noted as they were written.
			self.reach.finish(end)?;
		}
		self.cut(end)
	}

	/// Take ownership returned by an in-place finish.
	pub(crate) fn take_hold(&mut self) -> Option<crate::Hold> {
		self.held.take()
	}

	/// What the track presented so far, whose end is known only once its source declares one.
	pub(crate) fn reach(&self) -> crate::catalog::Reach {
		self.reach
	}

	/// Declare where the media written so far ends, for a source whose frames don't say.
	pub(crate) fn ends(&mut self, end: moq_net::Timestamp) {
		self.reach.end(end);
	}

	/// Finish until the end of all that `source` presented, unless the track knows its own.
	pub(crate) fn until(&mut self, source: &crate::catalog::Reach) {
		self.reach.until(source);
	}

	/// [`finish`](Self::finish) the track unless it already ended, for an owner about to drop it.
	pub(crate) fn end(&mut self) -> crate::Result<()> {
		if matches!(self.phase, Phase::Failed) || self.inner.finished().is_some() || self.inner.is_closed() {
			return Ok(());
		}
		self.finish_in_place()
	}

	/// Refuse a write once [`Self::fail`] gave the track up.
	fn check_failed(&self) -> crate::Result<()> {
		match self.phase {
			Phase::Failed => Err(moq_net::Error::Closed.into()),
			_ => Ok(()),
		}
	}

	/// Give up the track after a failure, for an owner that keeps this producer: buffered frames
	/// are discarded, the open group ends short, and the rendition leaves the catalog, since the
	/// track can no longer be finished. The track itself ends when this producer drops.
	pub(crate) fn fail(&mut self) {
		if let Phase::Open(Open {
			previous: Some(previous),
			..
		}) = std::mem::replace(&mut self.phase, Phase::Failed)
		{
			let _ = self.finish_closing(previous, None);
		}
		self.rendition = None;
	}

	/// Create a consumer for this track.
	pub fn consume(&self) -> moq_net::track::Subscriber {
		self.inner.owned().subscribe(None)
	}
}

/// A media track whose producer [finished](Producer::finish) it: every frame is written, and it
/// can still be read, but not written to.
///
/// Dropping it releases the track only through its [`hold`](Self::hold). A track
/// [listed](Producer::finish) with its end belongs to the catalog instead, which keeps both it and its
/// rendition until history eviction, whether or not this is held.
///
/// ```compile_fail,E0599
/// # fn cannot_write(track: moq_mux::container::Finished<moq_mux::catalog::hang::Wire>) {
/// track.discontinuity().unwrap();
/// # }
/// ```
#[must_use = "dropping it releases the track in `hold`, which the catalog does not retain"]
pub struct Finished<C: Container, R = ()> {
	producer: Producer<C, R>,
	/// The catalog key, kept since finishing gives up the rendition that names it.
	name: String,
	/// Ownership of an unretained track, when its catalog rendition had no usable end.
	pub hold: Option<crate::Hold>,
}

impl<C: Container, R: Clone + Send + 'static> Finished<C, R>
where
	crate::Error: From<C::Error>,
{
	/// The catalog key owned by this track; see [`Producer::name`].
	pub fn name(&self) -> &str {
		&self.name
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.producer.inner.demand()
	}

	/// The properties the track was created with.
	pub fn info(&self) -> &moq_net::track::Info {
		self.producer.inner.info()
	}

	/// The jitter, bitrate, delay, and framerate measured from every frame written; see
	/// [`Producer::estimate`].
	pub fn estimate(&self) -> crate::catalog::Estimate {
		self.producer.estimate()
	}
}

impl<C: Container, R> std::ops::Deref for Producer<C, R> {
	type Target = moq_net::track::Producer;

	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

#[cfg(test)]
mod tests {
	mod phase;

	use super::*;
	use crate::catalog::hang::Wire;
	use moq_net::Timestamp;

	/// Mint a standalone track for tests via a throwaway broadcast, since tracks are
	/// born from their broadcast (no public `track::Producer::new`).
	fn track_producer(
		name: impl Into<std::sync::Arc<str>>,
		info: impl Into<Option<moq_net::track::Info>>,
	) -> moq_net::track::Producer {
		moq_net::broadcast::Info::new()
			.produce()
			.create_track(name, info)
			.unwrap()
	}

	/// A replay window wide enough to read a whole batch back.
	///
	/// These tests write every group up front and only then read, which the default
	/// [`std::time::Duration::ZERO`](std::time::Duration::ZERO) budget collapses to the live
	/// edge: history has to be asked for.
	/// Oldest first, as they are read back.
	fn replay() -> moq_net::track::Subscription {
		moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(RECORDING_MAX_DELAY),
			},
		)
		.with_order(moq_net::track::Order::Ascending)])
	}

	/// The media track's full max age, so readers started after publishing
	/// can still consume every fresh group.
	const RECORDING_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

	fn frame(timestamp_us: u64, keyframe: bool) -> Frame {
		Frame {
			timestamp: Timestamp::from_micros(timestamp_us).unwrap(),
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe,
			duration: None,
		}
	}

	fn sized_frame(timestamp_us: u64, keyframe: bool, bytes: usize) -> Frame {
		Frame {
			payload: Bytes::from(vec![0u8; bytes]),
			..frame(timestamp_us, keyframe)
		}
	}

	/// Two keyframes landing on one key of a coarser track stay in one group, even while the first
	/// is still buffered and the track doesn't hold its group yet.
	#[tokio::test]
	async fn a_buffered_group_keeps_a_keyframe_on_its_key() {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(moq_net::Timescale::MILLI);
		let track = track_producer("test", info);
		let consumer = track.consume();
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data))
			.with_buffer(std::time::Duration::from_secs(10));
		producer.write(frame(1_500, true)).unwrap();
		producer.write(frame(1_600, true)).unwrap();
		producer.write(frame(3_000, true)).unwrap();
		let _producer = producer.finish().unwrap();

		let mut groups = Vec::new();
		let from_zero = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(0))]);
		let mut reader = consumer.subscribe(from_zero).await.unwrap();
		while let Some(mut group) = reader.recv_group().await.unwrap() {
			let mut frames = 0;
			while group.read_frame().await.unwrap().is_some() {
				frames += 1;
			}
			groups.push((group.start, frames));
		}
		groups.sort();
		assert_eq!(groups, [(1, 2), (3, 1)]);
	}

	/// A buffered CMAF group whose open-GOP leading pictures present below its keyframe starts
	/// at the fragment's earliest presentation time, so the group before it ends there rather
	/// than at the keyframe, and the two spans never overlap.
	#[tokio::test]
	async fn a_buffered_open_gop_group_starts_where_the_one_before_ended() {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		let muxer = crate::container::fmp4::Muxer::video(&config).unwrap();
		let init = muxer.init().unwrap().expect("VP8 init should be available");
		let cmaf = hang::catalog::Container::Cmaf { init };
		let format = crate::catalog::hang::Wire::new(&cmaf, crate::container::Kind::Video).unwrap();
		let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(muxer.timescale());
		let track = track_producer("video", info);
		let consumer = track.consume();
		let mut producer = Producer::new(track, format).with_buffer(std::time::Duration::from_secs(10));
		// The keyframe at 100ms is followed by leading pictures presenting at 93ms and 96ms, after
		// the group before it.
		for (ms, keyframe) in [
			(0, true),
			(40, false),
			(90, false),
			(100, true),
			(93, false),
			(96, false),
		] {
			producer.write(frame(ms * 1000, keyframe)).unwrap();
		}
		let _producer = producer.finish().unwrap();

		let from_zero = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(0))]);
		let mut reader = consumer.subscribe(from_zero).await.unwrap();
		let mut groups = Vec::new();
		while let Some(mut group) = reader.recv_group().await.unwrap() {
			while group.read_frame().await.unwrap().is_some() {}
			groups.push((group.start, group.end()));
		}
		groups.sort();
		let ms = |ms: u64| {
			moq_net::Timestamp::from_millis(ms)
				.unwrap()
				.convert(muxer.timescale())
				.unwrap()
				.value()
		};
		// The group before ends where the fragment's earliest picture starts the next.
		assert_eq!(groups.len(), 2, "{groups:?}");
		assert_eq!(groups[0], (0, Some(ms(93))), "{groups:?}");
		assert_eq!(groups[1].0, ms(93), "{groups:?}");
	}

	/// Dropping while the group a keyframe closed still waits for the next one's start finishes
	/// that group at its own End: it was whole, so its readers see it end rather than the drop.
	#[tokio::test]
	async fn a_drop_finishes_the_buffered_group_before() {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		let muxer = crate::container::fmp4::Muxer::video(&config).unwrap();
		let init = muxer.init().unwrap().expect("VP8 init should be available");
		let cmaf = hang::catalog::Container::Cmaf { init };
		let format = crate::catalog::hang::Wire::new(&cmaf, crate::container::Kind::Video).unwrap();
		let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(muxer.timescale());
		let track = track_producer("video", info);
		let consumer = track.consume();
		let from_zero = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(0))]);
		let mut reader = consumer.subscribe(from_zero).await.unwrap();
		let mut producer = Producer::new(track, format).with_buffer(std::time::Duration::from_secs(10));
		for (ms, keyframe) in [(0, true), (40, false), (100, true)] {
			producer.write(frame(ms * 1000, keyframe)).unwrap();
		}
		let mut group = reader.recv_group().await.unwrap().expect("the first group");
		drop(producer);

		while group.read_frame().await.unwrap().is_some() {}
		let end = moq_net::Timestamp::from_millis(100)
			.unwrap()
			.convert(muxer.timescale())
			.unwrap()
			.value();
		assert_eq!((group.start, group.end()), (0, Some(end)));
	}

	/// The catalog estimate falls out of the writes themselves: a publisher never records anything
	/// by hand, it just hands `estimate()` to its rendition.
	#[tokio::test]
	async fn writes_measure_bitrate_without_inventing_jitter() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		// 25ms frames of 5 kB, a keyframe every 10, over more than the bitrate window.
		for i in 0..80u64 {
			producer.write(sized_frame(i * 25_000, i % 10 == 0, 5_000)).unwrap();
		}
		let producer = producer.finish().unwrap();

		let estimate = producer.estimate();
		assert_eq!(estimate.jitter, None, "PTS spacing alone is not jitter");
		assert_eq!(estimate.bitrate, Some(1_600_000));
	}

	/// A streamed frame presenting below its group's latest rides the transport at the latest
	/// when its prefix carries the presentation time, and is refused where the transport is
	/// the frame's only timing, as the buffered path refuses it.
	#[test]
	fn a_streamed_reordered_frame_is_raised_or_refused() {
		use crate::container::Kind;
		for (container, raised) in [(Wire::legacy(Kind::Video), true), (Wire::raw(Kind::Video), false)] {
			let track = track_producer("video", hang::container::track_info(hang::catalog::PRIORITY.video));
			let mut producer = Producer::new(track, container);
			let stream = |producer: &mut Producer<Wire>, at: u64, keyframe: bool| {
				let mut streamed = producer.open(frame(at, keyframe), 2)?;
				streamed.write(&[0xDE, 0xAD])?;
				producer.commit(streamed)
			};
			stream(&mut producer, 0, true).unwrap();
			stream(&mut producer, 66_000, false).unwrap();
			let result = stream(&mut producer, 33_000, false);
			assert_eq!(result.is_ok(), raised, "{result:?}");
			// A refusal leaves the group open for the frames after it.
			stream(&mut producer, 100_000, false).unwrap();
		}
	}

	/// A frame whose group the cache takes back while it streams in is discarded, and the frames
	/// after it dropped, until a keyframe opens the next group: the producer never fails.
	#[tokio::test]
	async fn a_streamed_frame_survives_losing_its_group() {
		const SIZE: usize = 10_000;
		// Taken back between the frame's chunks, or once all of it is written.
		for written in [SIZE / 2, SIZE] {
			let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
			let route = (origin.with_live_edges(Some(SIZE as u64)))
				.route("live", moq_net::origin::RouteOptions::default())
				.unwrap();
			let broadcast = route.broadcast().clone();
			let create = |name: &str| {
				let info = hang::container::track_info(hang::catalog::PRIORITY.video);
				let track = broadcast.create_track(name, info).unwrap();
				(track.consume(), Producer::new(track, Wire::legacy(Kind::Video)))
			};
			let (consumer, mut producer) = create("lost");
			let (_other, mut other) = create("other");
			let mut reader = consumer.subscribe(replay()).await.unwrap();

			let mut streamed = producer.open(frame(0, true), SIZE).unwrap();
			streamed.write(&vec![0; written]).unwrap();
			// Past the budget, which only the frame still streaming in can pay.
			other.write(sized_frame(0, true, 2 * SIZE)).unwrap();
			streamed.write(&vec![0; SIZE - written]).unwrap();
			assert_eq!(streamed.remaining(), 0);
			producer.commit(streamed).unwrap();
			assert!(producer.needs_keyframe());

			// Decodes from the lost frame, so it goes too.
			producer.write(frame(40_000, false)).unwrap();
			producer.write(frame(80_000, true)).unwrap();
			producer.write(frame(120_000, false)).unwrap();
			let _finished = producer.finish().unwrap();

			let mut frames = Vec::new();
			while let Some(mut group) = reader.recv_group().await.unwrap() {
				while let Ok(Some(read)) = group.read_frame().await {
					frames.push((group.start, read.timestamp.as_micros().unwrap()));
				}
			}
			assert_eq!(frames.len(), 2, "{frames:?}");
			assert!(frames.iter().all(|(start, _)| *start == frames[0].0), "{frames:?}");
			assert_eq!((frames[0].1, frames[1].1), (80_000, 120_000));
		}
	}

	type Rendition = Producer<Wire, hang::catalog::VideoConfig>;

	/// Video renditions sharing one catalog, each opened with a keyframe at 0.
	fn renditions(names: &[&str]) -> (moq_net::broadcast::Producer, crate::catalog::Producer, Vec<Rendition>) {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let mut tracks = Vec::new();
		for name in names {
			let net = broadcast
				.create_track(*name, catalog.track_info(hang::catalog::PRIORITY.video))
				.unwrap();
			let config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
			let mut track = catalog
				.video(net, Wire::legacy(crate::container::Kind::Video), config)
				.unwrap();
			track.write(frame(0, true)).unwrap();
			tracks.push(track);
		}
		(broadcast, catalog, tracks)
	}

	/// A decoder change the catalog can't publish leaves the outgoing track listed and writable.
	#[test]
	fn a_refused_reconfigure_keeps_the_outgoing_track() {
		let (_broadcast, mut catalog, mut tracks) = renditions(&["video"]);
		let track = &mut tracks[0];
		// Nothing can be stamped past the last timestamp there is, so the entry is valid and only its
		// publish fails.
		let last = Timestamp::from_millis((1 << 61) - 1).unwrap();
		let mut guard = catalog.modify(last).unwrap();
		guard.video.rotation = Some(90.0);
		guard.commit().unwrap();

		let next = hang::catalog::VideoConfig::new("avc1.42c01e".parse::<hang::catalog::VideoCodec>().unwrap());
		track.reconfigure(next).unwrap_err();
		let kept = track.config().unwrap();
		assert_eq!((kept.codec, kept.track), (hang::catalog::VideoCodec::VP8, None));
		assert_eq!(track.demand().name(), "video");
		track.write(frame(40_000, true)).unwrap();
	}

	#[test]
	fn write_order_measures_delay_across_renditions() {
		let (_broadcast, catalog, mut tracks) = renditions(&["fast", "slow"]);
		let declared = catalog.snapshot().video;

		// The slow rendition writes each frame after the fast one has written 200ms past it, for longer
		// than the window delay is measured over.
		for i in 1..40u64 {
			tracks[0].write(frame(i * 40_000 + 200_000, true)).unwrap();
			tracks[1].write(frame(i * 40_000, true)).unwrap();
		}
		for track in &mut tracks {
			track.cut(None).unwrap();
		}

		let ms = std::time::Duration::from_millis;
		assert_eq!(tracks[1].estimate().delay, Some(ms(200)));
		assert_eq!(tracks[0].estimate().delay, None);
		assert_eq!(tracks[1].estimate().jitter, None, "a constant trail is not jitter");
		assert_eq!(catalog.snapshot().video, declared, "a measurement changed a rendition");
	}

	#[test]
	fn reconfigure_keeps_floors_until_the_track_identity_changes() {
		let ms = std::time::Duration::from_millis;
		for codec in ["avc3.42c01e", "hev1.1.6.L93.B0"] {
			let (_broadcast, catalog, mut tracks) = renditions(&["fast", "slow"]);
			let slow = &mut tracks[1];
			// Start a new identity, as an importer does when it resolves its codec.
			let mut config = hang::catalog::VideoConfig::new(codec.parse::<hang::catalog::VideoCodec>().unwrap());
			config.coded_width = Some(640);
			config.coded_height = Some(360);
			slow.reconfigure(config.clone()).unwrap();
			let name = slow.name().to_string();
			assert_eq!(name, "slow");
			assert_eq!(slow.demand().name(), "slow/1");
			tracks[1].reorder(std::time::Duration::from_millis(100));
			for i in 1..40u64 {
				tracks[0].write(frame(i * 40_000 + 200_000, true)).unwrap();
				tracks[1].write(frame(i * 40_000, true)).unwrap();
			}
			tracks[1].cut(None).unwrap();
			assert_eq!(
				(tracks[1].estimate().jitter, tracks[1].estimate().delay),
				(Some(ms(100)), Some(ms(200)))
			);
			let declared = catalog.snapshot().video.renditions[&name].clone();
			assert_eq!(
				(declared.jitter, declared.delay),
				(None, None),
				"measured, not declared"
			);

			// Match an external catalog edit, such as the HLS conformance fixture's raise.
			let mut edit = tracks[1].modify().unwrap();
			edit.jitter = Some(ms(300));
			edit.delay = Some(ms(400));
			edit.commit().unwrap();
			config.coded_width = Some(1280);
			config.coded_height = Some(720);
			tracks[1].reconfigure(config.clone()).unwrap();
			assert_eq!(tracks[1].name(), name);
			assert_eq!(tracks[1].demand().name(), "slow/1");
			let current = catalog.snapshot().video.renditions[&name].clone();
			assert_eq!((current.coded_width, current.coded_height), (Some(1280), Some(720)));
			assert_eq!((current.jitter, current.delay), (Some(ms(300)), Some(ms(400))));

			for (jitter, delay) in [(Some(ms(250)), None), (None, Some(ms(350)))] {
				let mut lower = config.clone();
				lower.jitter = jitter;
				lower.delay = delay;
				let err = tracks[1].reconfigure(lower).unwrap_err();
				assert!(matches!(
					(jitter, err),
					(Some(_), crate::Error::JitterDecreased) | (None, crate::Error::DelayDecreased)
				));
				assert_eq!(catalog.snapshot().video.renditions[&name], current);
			}

			// A new identity owns a new floor, even when it supplies lower values.
			config.codec = hang::catalog::VideoCodec::VP8;
			config.jitter = Some(ms(20));
			config.delay = Some(ms(30));
			tracks[1].reconfigure(config).unwrap();
			assert_eq!(tracks[1].name(), name);
			assert_eq!(tracks[1].demand().name(), "slow/2");
			let current = catalog.snapshot().video.renditions[&name].clone();
			assert_eq!((current.jitter, current.delay), (Some(ms(20)), Some(ms(30))));

			// Finishing gives up the rendition, but not the key it was published under.
			let finished = tracks.pop().unwrap().finish().unwrap();
			assert_eq!(finished.name(), name);
			assert_eq!(finished.demand().name(), "slow/2");
		}
	}

	/// History caught up behind the live edge is not a late write: only what follows it measures delay.
	#[test]
	fn history_measures_no_delay() {
		let (_broadcast, _catalog, mut tracks) = renditions(&["live", "replay"]);
		tracks[0].write(frame(2_000_000, true)).unwrap();

		tracks[1].history(moq_net::Timestamp::from_micros(1_960_000).unwrap());
		for i in 1..=49u64 {
			tracks[1].write(frame(i * 40_000, true)).unwrap();
		}
		tracks[1].cut(None).unwrap();
		assert_eq!(tracks[1].estimate().delay, None);

		// Live frames past the history that still trail the other rendition are late writes.
		for i in 0..40u64 {
			tracks[0].write(frame(2_040_000 + i * 40_000, true)).unwrap();
			tracks[1].write(frame(2_020_000 + i * 40_000, true)).unwrap();
		}
		tracks[1].cut(None).unwrap();
		assert_eq!(tracks[1].estimate().delay, Some(std::time::Duration::from_millis(20)));
	}

	/// Buffered frames reach the transport when the buffer flushes, so a second-long buffer's oldest
	/// frame trails the other rendition by the batch's span, and its newest by nothing: the span is
	/// jitter, not delay.
	#[test]
	fn a_buffered_rendition_flushes_its_span_as_jitter() {
		let (_broadcast, _catalog, tracks) = renditions(&["live", "buffered"]);
		let [mut live, buffered] = <[Rendition; 2]>::try_from(tracks).ok().unwrap();
		let mut buffered = buffered.with_buffer(std::time::Duration::from_secs(1));

		for i in 1..=25u64 {
			live.write(frame(i * 40_000, false)).unwrap();
			buffered.write(frame(i * 40_000, false)).unwrap();
		}
		buffered.cut(None).unwrap();

		let measured = buffered.estimate();
		assert_eq!(
			(measured.jitter, measured.delay),
			(Some(std::time::Duration::from_millis(960)), None)
		);
	}

	/// A rendition given up leaves the catalog at once, even while its owner keeps the producer:
	/// its track can no longer be finished.
	#[test]
	fn a_failed_rendition_leaves_the_catalog() {
		let (_broadcast, catalog, tracks) = renditions(&["failed", "live"]);
		let Ok([mut failed, _live]) = <[_; 2]>::try_from(tracks) else {
			unreachable!("two renditions")
		};
		failed.write(frame(1_000_000, true)).unwrap();
		failed.fail();
		let renditions = catalog.snapshot().video.renditions;
		assert!(!renditions.contains_key("failed"));
		assert!(renditions.contains_key("live"));
	}

	/// A finished rendition may be kept around, but its media stops holding the others back.
	#[test]
	fn a_finished_rendition_stops_holding_others_back() {
		let (_broadcast, catalog, tracks) = renditions(&["ended", "live"]);
		let Ok([mut ended, mut live]) = <[_; 2]>::try_from(tracks) else {
			unreachable!("two renditions")
		};
		ended.write(frame(10_000_000, true)).unwrap();
		let _ended = ended.finish().unwrap();

		live.write(frame(1_000_000, true)).unwrap();
		assert_eq!(catalog.snapshot().video.renditions["live"].delay, None);
	}

	/// A passthrough producer claims nothing until the first window closes, then
	/// reserves that peak, raises the ceiling on a louder later window, and holds
	/// it when a quieter one follows.
	#[tokio::test]
	async fn a_passthrough_producer_ratchets_its_bandwidth_claim() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let _sub = track.subscribe(None);
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data))
			.with_bandwidth(moq_net::bandwidth::Allocator::unlimited());

		producer.write(sized_frame(0, true, 100_000)).unwrap();
		producer.write(sized_frame(500_000, false, 100_000)).unwrap();
		assert_eq!(producer.bandwidth_ceiling(), None, "the first window has not closed");

		producer.cut(Some(Timestamp::from_micros(1_000_000).unwrap())).unwrap();
		assert_eq!(
			producer.bandwidth_ceiling(),
			Some(moq_net::bandwidth::Rate::from_bps(1_600_000))
		);

		producer.write(sized_frame(1_000_000, true, 25_000)).unwrap();
		producer.cut(Some(Timestamp::from_micros(2_000_000).unwrap())).unwrap();
		assert_eq!(
			producer.bandwidth_ceiling(),
			Some(moq_net::bandwidth::Rate::from_bps(1_600_000)),
			"a quieter window never hands the room away"
		);

		producer.write(sized_frame(2_000_000, true, 250_000)).unwrap();
		producer.cut(Some(Timestamp::from_micros(3_000_000).unwrap())).unwrap();
		assert_eq!(
			producer.bandwidth_ceiling(),
			Some(moq_net::bandwidth::Rate::from_bps(2_000_000))
		);
	}

	/// A passthrough want at its peak lowers a co-resident encoder's grant by
	/// exactly that amount, which is the whole reason the import claims at all.
	#[tokio::test]
	async fn a_passthrough_peak_lowers_a_coresident_encoder_grant() {
		let estimate = moq_net::bandwidth::Producer::new();
		let allocator = moq_net::bandwidth::Allocator::new(estimate.consume());
		estimate
			.set(Some(moq_net::bandwidth::Rate::from_bps(6_000_000)))
			.unwrap();

		fn video_track() -> (moq_net::broadcast::Producer, moq_net::track::Producer) {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast
				.create_track("t", hang::container::track_info(hang::catalog::PRIORITY.video))
				.unwrap();
			(broadcast, track)
		}

		let (_encoder_broadcast, encoder_track) = video_track();
		let _encoder_sub = encoder_track.subscribe(None);
		let encoder = allocator.reserve(&encoder_track.demand(), moq_net::bandwidth::Rate::from_bps(8_000_000));
		assert_eq!(
			encoder.rate(),
			Some(moq_net::bandwidth::Rate::from_bps(6_000_000)),
			"alone, the encoder takes the whole estimate"
		);

		let (_passthrough_broadcast, passthrough) = video_track();
		let _passthrough_sub = passthrough.subscribe(None);
		let mut producer =
			Producer::new(passthrough, Wire::legacy(crate::container::Kind::Data)).with_bandwidth(allocator);

		producer.write(sized_frame(0, true, 100_000)).unwrap();
		producer.write(sized_frame(500_000, false, 100_000)).unwrap();
		assert_eq!(
			encoder.rate(),
			Some(moq_net::bandwidth::Rate::from_bps(6_000_000)),
			"nothing claimed before the first window"
		);

		producer.cut(Some(Timestamp::from_micros(1_000_000).unwrap())).unwrap();
		assert_eq!(
			encoder.rate(),
			Some(moq_net::bandwidth::Rate::from_bps(4_400_000)),
			"the encoder's grant drops by the passthrough peak (1.6 Mbps)"
		);
	}

	/// A decoder change holds the outgoing peak until the successor's first window, which replaces it
	/// even when lower, so a downgraded source hands its room back.
	#[test]
	fn a_decoder_change_remeasures_the_bandwidth_claim() {
		let (_broadcast, _catalog, mut tracks) = renditions(&["video"]);
		let mut track = tracks
			.remove(0)
			.with_bandwidth(moq_net::bandwidth::Allocator::unlimited());
		let granted = |track: &Rendition| track.bandwidth_ceiling().map(|rate| rate.as_bps());
		track.write(sized_frame(0, true, 100_000)).unwrap();
		track.write(sized_frame(500_000, false, 100_000)).unwrap();
		track.cut(Some(Timestamp::from_micros(1_000_000).unwrap())).unwrap();
		let peak = granted(&track).expect("a measured peak");

		let next = hang::catalog::VideoConfig::new("avc1.42c01e".parse::<hang::catalog::VideoCodec>().unwrap());
		track.reconfigure(next.clone()).unwrap();
		let mut again = next;
		again.coded_width = Some(640);
		again.coded_height = Some(360);
		again.codec = "avc1.42c01f".parse().unwrap();
		track.reconfigure(again).unwrap();
		assert_eq!(granted(&track), Some(peak), "held through changes before any window");
		track.write(sized_frame(1_000_000, true, 25_000)).unwrap();
		track.write(sized_frame(1_500_000, false, 25_000)).unwrap();
		track.cut(Some(Timestamp::from_micros(2_000_000).unwrap())).unwrap();
		let lower = granted(&track).expect("the successor's peak");
		assert_eq!(lower, 400_000);
		assert!(peak > lower, "{peak}");
	}

	/// One group per frame (how the importer facade drives audio) closes each group with an
	/// unbounded `cut`, which leaves the measurement open for the next frame's timestamp to close.
	/// Dropping it there instead would leave an audio track's bitrate permanently undetectable.
	#[tokio::test]
	async fn per_frame_groups_still_measure_bitrate() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		// 40ms packets of 5 kB: 1 Mbps.
		for i in 0..40u64 {
			let keyframe = producer.needs_keyframe();
			producer.write(sized_frame(i * 40_000, keyframe, 5_000)).unwrap();
			producer.cut(None).unwrap();
		}

		assert_eq!(producer.estimate().bitrate, Some(1_000_000));
	}

	/// A data item has no cadence to last for, so an unbounded cut measures to the next item rather
	/// than to an end estimated from items spaced closer earlier.
	#[tokio::test]
	async fn unbounded_data_cuts_measure_to_the_next_item() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		// 250 bytes every 40 ms, 50 kbps: first as two items 10 ms apart, then one item at a time.
		producer.write(sized_frame(0, true, 125)).unwrap();
		producer.write(sized_frame(10_000, false, 125)).unwrap();
		producer.cut(None).unwrap();
		for i in 1..40u64 {
			producer.write(sized_frame(i * 40_000, true, 250)).unwrap();
			producer.cut(None).unwrap();
		}

		// A maximum, which the first group's close pair lifts a little, never to the 10 ms spacing.
		let bitrate = producer.estimate().bitrate;
		assert!(
			bitrate.is_some_and(|bitrate| (50_000..55_000).contains(&bitrate)),
			"{bitrate:?}"
		);
	}

	#[tokio::test]
	async fn grouped_unbounded_cuts_measure_the_last_frame() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));
		for i in 0..200u64 {
			// 20 ms packets of 250 bytes: 100 kbps.
			producer.write(sized_frame(i * 20_000, i % 5 == 0, 250)).unwrap();
			if i % 5 == 4 {
				producer.cut(None).unwrap();
			}
		}
		assert_eq!(producer.estimate().bitrate, Some(100_000));
	}

	/// A break in the timeline is not a frame duration, so the estimate never spans one. Without the
	/// reset a paused publisher would advertise the whole gap as the buffer a player must hold.
	#[tokio::test]
	async fn discontinuity_is_not_measured_across() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		producer.write(sized_frame(0, true, 5_000)).unwrap();
		producer.discontinuity().unwrap();
		// Resumed 40 minutes later, on a re-anchored clock.
		producer.write(sized_frame(2_405_070_000, true, 5_000)).unwrap();
		let producer = producer.finish().unwrap();

		assert_eq!(producer.estimate().jitter, None);
		assert_eq!(producer.estimate().bitrate, None);
	}

	/// Write-only container that rejects the frame at a given timestamp, standing in for one the
	/// container can't encode (over the group size limit, a timestamp that won't convert).
	#[derive(Clone)]
	struct RejectAt(u64);

	impl super::Container for RejectAt {
		type Error = crate::Error;

		fn write(&self, _group: &mut crate::container::Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error> {
			match frames
				.iter()
				.any(|f| f.timestamp.as_micros().unwrap() == self.0 as u128)
			{
				true => Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into()),
				false => Ok(()),
			}
		}

		fn decode(&self, _frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error> {
			unreachable!("RejectAt is write-only")
		}
	}

	/// A rejected frame leaves the producer usable, so the caller can carry on. Its bytes never
	/// reached the wire, and the estimate's maximum never falls, so counting them would pin an
	/// inflated bitrate on the catalog permanently.
	#[tokio::test]
	async fn a_rejected_frame_is_not_measured() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, RejectAt(40_000));

		// 40ms frames of 5 kB (1 Mbps), except one 500 kB frame the container turns away.
		for i in 0..40u64 {
			let bytes = if i == 1 { 500_000 } else { 5_000 };
			let result = producer.write(sized_frame(i * 40_000, true, bytes));
			assert_eq!(result.is_err(), i == 1, "only the rejected frame fails");
		}

		assert_eq!(producer.estimate().bitrate, Some(1_000_000));
	}

	/// Legacy video, except a frame at the given microsecond timestamp, which it turns away.
	#[derive(Clone)]
	struct LegacyRejectingAt(u64);

	impl super::Container for LegacyRejectingAt {
		type Error = crate::Error;

		fn write(&self, group: &mut crate::container::Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error> {
			match frames
				.iter()
				.any(|f| f.timestamp.as_micros().unwrap() == self.0 as u128)
			{
				true => Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into()),
				false => Wire::legacy(crate::container::Kind::Video).write(group, frames),
			}
		}

		fn decode(&self, frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error> {
			Wire::legacy(crate::container::Kind::Video).decode(frame)
		}

		fn end(&self, frame: &Frame) -> Option<Timestamp> {
			Wire::legacy(crate::container::Kind::Video).end(frame)
		}

		fn kind(&self) -> Kind {
			Kind::Video
		}

		fn finish_group(
			&self,
			group: &mut crate::container::Writer<'_>,
			end: Option<Timestamp>,
		) -> Result<(), Self::Error> {
			Wire::legacy(crate::container::Kind::Video).finish_group(group, end)
		}
	}

	/// A B-frame the container turns away never marks its group reordered, so the frames it
	/// did take still determine the group end.
	#[tokio::test]
	async fn a_rejected_reordered_frame_keeps_the_group_in_order() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, LegacyRejectingAt(33_000));
		producer.write(frame(0, true)).unwrap();
		producer.write(frame(66_000, false)).unwrap();
		assert!(producer.write(frame(33_000, false)).is_err());
		let _finished = producer.finish().unwrap();
		assert_eq!(collect_published(consumer).await[0].2, Some(132_000));
	}

	/// Reorder delay is the one input the writes can't reveal, since frames carry no decode time.
	#[tokio::test]
	async fn reorder_raises_the_measured_jitter() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		producer.write(frame(0, true)).unwrap();
		producer.write(frame(16_000, false)).unwrap();
		assert_eq!(producer.estimate().jitter, None, "PTS spacing alone is not flush delay");

		producer.reorder(std::time::Duration::from_millis(48));
		assert_eq!(
			producer.estimate().jitter,
			Some(std::time::Duration::from_millis(48)),
			"a B-frame stream needs the deeper decode buffer"
		);
	}

	/// Drain all groups from a finished track, returning their frame counts.
	async fn collect_groups(consumer: moq_net::track::Subscriber) -> Vec<usize> {
		// Key order, oldest first, whatever the subscription's Group Order.
		let mut consumer = consumer.ordered();
		let mut groups = Vec::new();
		while let Some(mut group) = consumer.next_group().await.unwrap() {
			let mut count = 0;
			while group.next_frame().await.unwrap().is_some() {
				count += 1;
			}
			groups.push(count);
		}
		groups
	}

	/// A discontinuity lands as its own marker group (one empty frame) between the
	/// content either side, so a consumer can see the break instead of inferring
	/// continuity from adjacent sequences.
	#[tokio::test]
	async fn discontinuity_publishes_an_empty_group() {
		// The resumed clock jumps forty minutes, so both the max age and the
		// drift budget have to cover it or the pre-discontinuity group reads as ancient.
		let discontinuity_max_age = std::time::Duration::from_secs(41 * 60);
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio).with_max_age(discontinuity_max_age);
		let track = track_producer("test", info);
		let consumer =
			track.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: None,
						max: Some(discontinuity_max_age),
					},
				)]),
			);
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));

		producer.write(frame(0, true)).unwrap();
		producer.write(frame(10_000, false)).unwrap();
		producer.discontinuity().unwrap();
		// Resumed on a re-anchored clock, 40 minutes later.
		producer.write(frame(2_405_070_000, true)).unwrap();
		let _finished = producer.finish().unwrap();

		let groups = collect_payloads(consumer, Wire::legacy(Kind::Video)).await;
		assert_eq!(groups.len(), 3);
		assert_eq!(groups[0], vec![(0, 2), (10_000, 2)]);
		assert_eq!(
			groups[1],
			vec![(10_001, 0)],
			"the marker starts one tick after the last frame"
		);
		assert_eq!(groups[2][0], (2_405_070_000, 2));
	}

	/// A subscription starts at the track's LATEST group, and the marker advances it even
	/// though it carries nothing. So a subscriber arriving mid-break waits for real media
	/// rather than being handed the pre-break group as if it were live -- which is how a
	/// 40-minute-stale frame once reached a VOD recording.
	#[test]
	fn discontinuity_moves_the_live_edge_off_stale_content() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));

		producer.write(frame(0, true)).unwrap();
		let stale = producer.track().largest().map(|largest| largest.group);

		producer.discontinuity().unwrap();
		let fresh = producer.track().largest().map(|largest| largest.group);

		assert!(fresh > stale, "the marker group is the live edge now");
	}

	#[test]
	fn repeated_discontinuity_does_not_publish_a_second_marker() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));

		producer.write(frame(0, true)).unwrap();
		producer.discontinuity().unwrap();
		let marker = producer.track().largest();
		producer.discontinuity().unwrap();

		assert_eq!(producer.track().largest(), marker);
	}

	/// Media another writer put on the track after a marker is a timeline of its own, so the next
	/// break needs its own marker, even though this producer wrote nothing in between.
	#[test]
	fn a_discontinuity_after_another_writers_group_publishes_a_marker() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
		let mut producer = Producer::new(track.clone(), Wire::legacy(crate::container::Kind::Audio));
		let mut other = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));

		producer.write(frame(0, true)).unwrap();
		producer.discontinuity().unwrap();
		other.write(frame(20_000, true)).unwrap();
		other.cut(None).unwrap();
		let media = producer.track().largest().unwrap().group;

		producer.discontinuity().unwrap();
		let marker = producer.track().largest().unwrap().group;
		assert!(marker > media, "the second break has a marker of its own");
		producer.discontinuity().unwrap();
		assert_eq!(producer.track().largest().unwrap().group, marker);
	}

	/// A cut places the discontinuity at the group end, outside its span.
	#[tokio::test]
	async fn discontinuity_after_a_cut_starts_at_the_group_end() {
		for (end, marker) in [(Some(25_000), 25_000), (None, 20_000)] {
			let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
			let consumer = track.subscribe(replay());
			let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));

			producer.write(frame(0, true)).unwrap();
			assert_eq!(producer.live_edge(), None, "no group has ended yet");
			producer.write(frame(10_000, false)).unwrap();
			producer.cut(end.map(|us| Timestamp::from_micros(us).unwrap())).unwrap();
			// With no group open, a cut's bound is a point nothing reached.
			producer.cut(Some(Timestamp::from_micros(90_000).unwrap())).unwrap();
			producer.discontinuity().unwrap();
			let _finished = producer.finish().unwrap();

			let groups = collect_published(consumer).await;
			assert_eq!(groups[0].2, Some(marker));
			assert_eq!(groups[1].0, marker);
			assert_eq!(groups[1].1.len(), 1);
			assert!(
				hang::container::Frame::decode(groups[1].1[0].payload.clone())
					.unwrap()
					.payload
					.is_empty()
			);
		}
	}

	/// Explicit keyframe closes the current group and starts a new one.
	#[tokio::test]
	async fn keyframe_closes_group_immediately() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		producer.write(frame(0, true)).unwrap(); // first frame must be a keyframe
		producer.write(frame(10_000, false)).unwrap();
		producer.write(frame(20_000, true)).unwrap(); // keyframe → new group
		producer.write(frame(30_000, false)).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(collect_groups(consumer).await, vec![2, 2]);
	}

	/// `needs_keyframe` tracks whether a group is open, so an audio importer can mark only the first
	/// frame of each group a keyframe (`keyframe: producer.needs_keyframe()`) and accumulate the rest
	/// into that group until it cuts. Regression guard for the "one group (one QUIC stream)
	/// per audio packet" storm.
	#[tokio::test]
	async fn needs_keyframe_drives_audio_grouping() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		// Drive grouping off `needs_keyframe`, as the audio importers do: the first frame of each
		// group is a keyframe, the rest are not, so they accumulate into ONE group...
		for ts in [0, 10_000, 20_000] {
			let keyframe = producer.needs_keyframe();
			producer.write(frame(ts, keyframe)).unwrap();
		}
		producer.cut(None).unwrap();
		// ...until the caller draws a boundary, which opens the next group.
		for ts in [30_000, 40_000] {
			let keyframe = producer.needs_keyframe();
			producer.write(frame(ts, keyframe)).unwrap();
		}
		let _finished = producer.finish().unwrap();

		assert_eq!(collect_groups(consumer).await, vec![3, 2]);
	}

	/// Drain all groups, returning each group's (timestamp_micros, payload_len) pairs as `wire` decodes them.
	async fn collect_payloads(consumer: moq_net::track::Subscriber, wire: Wire) -> Vec<Vec<(u128, usize)>> {
		// Key order, oldest first, whatever the subscription's Group Order.
		let mut consumer = consumer.ordered();
		let mut groups = Vec::new();
		while let Some(mut group) = consumer.next_group().await.unwrap() {
			let mut frames = Vec::new();
			while let Some(frame) = group.read_frame().await.unwrap() {
				let decoded = wire.decode(frame).unwrap();
				// Only a data track's empty object decodes to nothing: its discontinuity marker.
				assert!(!decoded.is_empty(), "a data track wrote a marker");
				for decoded in decoded {
					frames.push((decoded.timestamp.as_micros().unwrap(), decoded.payload.len()));
				}
			}
			groups.push(frames);
		}
		groups
	}

	/// A cut and a final estimate bound the media without adding any wire frames.
	#[tokio::test]
	async fn group_ends_need_no_trailing_frames() {
		for loc in [false, true] {
			let wire = |kind| if loc { Wire::loc(kind) } else { Wire::legacy(kind) };
			for kind in [Kind::Video, Kind::Audio, Kind::Data] {
				let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
				let consumer = track.subscribe(replay());
				let mut producer = Producer::new(track, wire(kind));

				producer.write(frame(0, true)).unwrap();
				producer.write(frame(10_000, false)).unwrap();
				producer
					.cut(Some(moq_net::Timestamp::from_micros(15_000).unwrap()))
					.unwrap();
				producer.write(frame(20_000, true)).unwrap();
				let _finished = producer.finish().unwrap();

				let groups = collect_published(consumer).await;
				assert_eq!(groups.len(), 2);
				assert_eq!(groups[0].2, Some(15_000));
				assert_eq!(groups[1].2, (kind != Kind::Data).then_some(30_000));
				for ((_, frames, _), expected) in groups.into_iter().zip([vec![0, 10_000], vec![20_000]]) {
					let media = frames
						.into_iter()
						.flat_map(|frame| wire(kind).decode(frame).unwrap())
						.map(|frame| {
							assert_eq!(frame.payload.len(), 2);
							frame.timestamp.as_micros().unwrap()
						})
						.collect::<Vec<_>>();
					assert_eq!(media, expected, "loc {loc} {kind:?}");
				}
			}
		}
	}

	/// `cut()` flushes the current group immediately; the next write must be a keyframe.
	#[tokio::test]
	async fn cut_closes_immediately() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		producer.write(frame(0, true)).unwrap();
		producer.write(frame(10_000, false)).unwrap();
		producer
			.cut(Some(moq_net::Timestamp::from_micros(15_000).unwrap()))
			.unwrap();
		producer.write(frame(20_000, true)).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(collect_groups(consumer).await, vec![2, 1]);
	}

	/// Writing a non-keyframe with no open group returns MissingKeyframe.
	#[test]
	fn first_frame_must_be_keyframe() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Data));

		let err = producer.write(frame(0, false)).unwrap_err();
		assert!(matches!(err, crate::Error::MissingKeyframe(_)));
	}

	/// Drain all groups from a finished track, returning their starts.
	async fn collect_starts(consumer: moq_net::track::Subscriber) -> Vec<u64> {
		// Key order, oldest first, whatever the subscription's Group Order.
		let mut consumer = consumer.ordered();
		let mut starts = Vec::new();
		while let Some(group) = consumer.next_group().await.unwrap() {
			starts.push(group.start);
		}
		starts
	}

	/// An overlapping splice moves a keyframe past the group a cut ended whole, so a later cut at
	/// the source's end, below that moved frame, ends the group at the frame instead of refusing.
	#[tokio::test]
	async fn cut_at_the_source_end_below_a_moved_keyframe() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));

		for timestamp in [0, 20_000, 40_000, 60_000, 80_000] {
			producer.write(frame(timestamp, true)).unwrap();
		}
		producer.cut(Some(Timestamp::from_micros(100_000).unwrap())).unwrap();
		// Past the newest frame but inside the ended span, so it publishes at 100 ms.
		producer.write(frame(90_000, true)).unwrap();
		// A bound below the keyframe's source timestamp is still below a frame of the group.
		let below = producer.cut(Some(Timestamp::from_micros(85_000).unwrap()));
		assert!(matches!(below, Err(crate::Error::InvalidEnd(_))), "{below:?}");
		producer.cut(Some(Timestamp::from_micros(95_000).unwrap())).unwrap();
		producer.write(frame(120_000, true)).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(
			collect_starts(consumer).await,
			vec![0, 20_000, 40_000, 60_000, 80_000, 100_000, 120_000]
		);
	}

	/// A later frame below a moved keyframe still bounds its group's source end.
	#[tokio::test]
	async fn cut_below_a_later_frame_of_a_moved_group() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));

		producer.write(frame(0, true)).unwrap();
		producer.cut(Some(Timestamp::from_micros(40_000).unwrap())).unwrap();
		// Moved to 40 ms; the frame after it presents at its own 37 ms.
		producer.write(frame(30_000, true)).unwrap();
		producer.write(frame(37_000, false)).unwrap();
		let below = producer.cut(Some(Timestamp::from_micros(35_000).unwrap()));
		assert!(matches!(below, Err(crate::Error::InvalidEnd(_))), "{below:?}");
		producer.cut(Some(Timestamp::from_micros(42_000).unwrap())).unwrap();
		let _finished = producer.finish().unwrap();
	}

	/// Records the frames handed to each `write`, so tests can inspect the
	/// durations the producer backfilled. Write-only.
	#[derive(Clone, Default)]
	struct Recording(std::rc::Rc<std::cell::RefCell<Vec<Vec<Frame>>>>);

	impl super::Container for Recording {
		type Error = crate::Error;

		fn write(&self, _group: &mut crate::container::Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error> {
			self.0.borrow_mut().push(frames.to_vec());
			Ok(())
		}

		fn decode(&self, _frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error> {
			unreachable!("Recording is write-only")
		}
	}

	/// The keyframe that rolls a group over backfills the duration of the previous
	/// group's last frame, without buffering an extra frame.
	#[tokio::test]
	async fn keyframe_backfills_batched_durations() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let recording = Recording::default();
		let mut producer = Producer::new(track, recording.clone()).with_buffer(std::time::Duration::from_secs(10));

		producer.write(frame(0, true)).unwrap(); // group 0 opens
		producer.write(frame(33_000, false)).unwrap(); // buffered
		producer.write(frame(66_000, true)).unwrap(); // rolls group 0 over -> flush with next = 66ms
		let _finished = producer.finish().unwrap();

		let writes = recording.0.borrow();
		let group0 = &writes[0];
		assert_eq!(group0.len(), 2);
		// The first sample's duration is the gap to the next buffered sample: 33ms - 0.
		assert_eq!(group0[0].duration, Some(Timestamp::from_micros(33_000).unwrap()));
		// The last sample's duration is backfilled from the next keyframe: 66ms - 33ms.
		assert_eq!(group0[1].duration, Some(Timestamp::from_micros(33_000).unwrap()));
	}

	/// A `cut(None)` boundary is micro-scale (the estimated end), so without converting
	/// it into the frame's own scale the `checked_sub` refuses and the last frame
	/// silently keeps `duration: None`. 90 kHz frames, as the TS importer feeds them.
	#[tokio::test]
	async fn cut_none_backfills_the_last_frame_duration_at_native_scale() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let recording = Recording::default();
		let mut producer = Producer::new(track, recording.clone()).with_buffer(std::time::Duration::from_secs(10));

		let scale = moq_net::Timescale::new(90_000).unwrap();
		let frame_at = |ticks: u64, keyframe: bool| Frame {
			timestamp: Timestamp::new(ticks, scale).unwrap(),
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe,
			duration: None,
		};

		// 3003 ticks is not a whole number of micros, so the micro-scale estimate
		// truncates on the way through.
		producer.write(frame_at(0, true)).unwrap();
		producer.write(frame_at(3003, false)).unwrap();
		producer.write(frame_at(6006, false)).unwrap();
		producer.cut(None).unwrap();
		let _finished = producer.finish().unwrap();

		let writes = recording.0.borrow();
		let group = &writes[0];
		assert_eq!(group.len(), 3);
		let duration = |ticks: u64| Timestamp::new(ticks, scale).unwrap();
		assert_eq!(group[0].duration, Some(duration(3003)));
		assert_eq!(group[1].duration, Some(duration(3003)));
		assert_eq!(
			group[2].duration,
			Some(duration(3002)),
			"the truncated estimate still lands on exact native ticks instead of going missing"
		);

		// Every duration converts into the fMP4 track timescale without remainder;
		// a micros round-trip would refuse here with SampleDurationInexact.
		let info = crate::container::fmp4::FragmentInfo {
			track_id: 1,
			timescale: scale,
			sequence_number: 0,
			kind: crate::container::fmp4::Kind::Video,
		};
		crate::container::fmp4::encode_fragment(info, group).unwrap();
	}

	/// Writes each frame onto the group at its own timescale, so the group's frames keep
	/// precision a microsecond container would drop.
	struct Stamped;

	impl super::Container for Stamped {
		type Error = crate::Error;

		fn write(&self, group: &mut crate::container::Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error> {
			for frame in frames {
				// A group's timestamps never decrease, as every real container stamps them.
				let transport = match group.latest() {
					Some(latest) if frame.timestamp < latest => latest,
					_ => frame.timestamp,
				};
				group.write_frame(transport, frame.payload.clone())?;
			}
			Ok(())
		}

		fn decode(&self, _frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error> {
			unreachable!("Stamped is write-only")
		}

		fn kind(&self) -> Kind {
			Kind::Video
		}
	}

	/// A cut bound below the newest frame by less than a microsecond is still below it in the
	/// track's timescale, where `finish_at` checks it, so the cut is refused and the group stays
	/// open. An estimate summed in microseconds would fall below it too, so it ends at the frame.
	#[tokio::test]
	async fn a_bound_below_a_frame_by_under_a_microsecond_is_refused() {
		let nanos = moq_net::Timescale::new(1_000_000_000).unwrap();
		let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(nanos);
		let track = track_producer("test", info);
		let mut consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Stamped);
		let at = |nanoseconds: u64, keyframe: bool| Frame {
			timestamp: Timestamp::new(nanoseconds, nanos).unwrap(),
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe,
			duration: None,
		};
		producer.write(at(1_000_000, true)).unwrap();
		// Within one microsecond of the newest frame, which still counts as the newer.
		producer.write(at(2_000_001, false)).unwrap();
		producer.write(at(2_000_002, false)).unwrap();
		let below = producer.cut(Some(Timestamp::new(2_000_001, nanos).unwrap()));
		assert!(matches!(below, Err(crate::Error::InvalidEnd(_))), "{below:?}");
		assert!(!producer.needs_keyframe(), "the refused cut leaves the group open");
		producer.cut(None).unwrap();

		let mut group = consumer.recv_group().await.unwrap().unwrap();
		let mut frames = 0;
		while group.read_frame().await.unwrap().is_some() {
			frames += 1;
		}
		assert_eq!(frames, 3);
		assert_eq!(group.end(), Some(2_000_002), "the estimate ends at the newest frame");
	}

	#[tokio::test]
	async fn keyframes_sharing_a_delta_tick_continue_the_group_or_move_past_a_cut() {
		let track = track_producer(
			"test",
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		);
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(Kind::Video));
		producer.write(frame(0, true)).unwrap();
		producer.write(frame(2_100, false)).unwrap();
		producer.write(frame(2_200, true)).unwrap();
		producer.cut(Some(Timestamp::from_micros(2_300).unwrap())).unwrap();
		producer.write(frame(2_400, true)).unwrap();
		let _finished = producer.finish().unwrap();
		assert_eq!(
			collect_payloads(consumer, Wire::legacy(Kind::Video)).await,
			[vec![(0, 2), (2_100, 2), (2_200, 2)], vec![(3_000, 2)]]
		);
	}

	#[tokio::test]
	async fn group_end_uses_cadence_not_batching_delay() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.reorder(std::time::Duration::from_secs(1));
		producer.write(frame(0, true)).unwrap();
		producer.write(frame(20_000, false)).unwrap();
		producer.write(frame(40_000, false)).unwrap();
		let _finished = producer.finish().unwrap();
		assert_eq!(collect_published(consumer).await[0].2, Some(60_000));
	}

	#[tokio::test]
	async fn reordered_group_does_not_mark_the_decode_tail_with_the_presentation_end() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		for (index, timestamp) in [0, 120_000, 40_000, 80_000].into_iter().enumerate() {
			producer.write(frame(timestamp, index == 0)).unwrap();
		}
		producer.write(frame(160_000, true)).unwrap();
		producer.write(frame(200_000, false)).unwrap();
		producer.cut(Some(Timestamp::from_micros(240_000).unwrap())).unwrap();
		let _finished = producer.finish().unwrap();
		let mut groups = consumer.ordered();
		for (end, expected) in [
			(
				160_000,
				vec![(0, None), (120_000, None), (40_000, None), (80_000, None)],
			),
			(240_000, vec![(160_000, None), (200_000, Some(40_000))]),
		] {
			let group = groups.next_group().await.unwrap().unwrap();
			assert_eq!(group.end(), Some(end));
			let mut reader = crate::container::GroupConsumer::new(group, Wire::legacy(Kind::Video));
			let mut actual = Vec::new();
			while let Some(frame) = reader.read().await.unwrap() {
				actual.push((frame.timestamp.value(), frame.duration.map(|duration| duration.value())));
			}
			assert_eq!(actual, expected);
		}
	}

	#[tokio::test]
	async fn group_end_follows_a_slower_cadence() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		for (index, timestamp) in [0, 16_000, 32_000, 65_000, 98_000].into_iter().enumerate() {
			producer.write(frame(timestamp, index == 0)).unwrap();
		}
		let _finished = producer.finish().unwrap();
		assert_eq!(collect_published(consumer).await[0].2, Some(131_000));
	}

	#[tokio::test]
	async fn an_unknown_tail_at_the_previous_endpoint_uses_current_cadence() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		let mut first = frame(0, true);
		first.duration = Some(Timestamp::from_micros(40_000).unwrap());
		producer.write(first).unwrap();
		producer.write(frame(40_000, false)).unwrap();
		let _finished = producer.finish().unwrap();
		assert_eq!(collect_published(consumer).await[0].2, Some(80_000));
	}

	#[tokio::test(start_paused = true)]
	async fn backwards_cut_is_rejected_before_flushing_or_closing() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video))
			.with_buffer(std::time::Duration::from_secs(1));
		producer.write(frame(20_000, true)).unwrap();
		assert!(producer.cut(Some(Timestamp::from_micros(10_000).unwrap())).is_err());
		assert!(!producer.needs_keyframe());
		// Still buffered, so the group its first frame creates doesn't exist yet.
		assert!(
			kio::clock::timeout(std::time::Duration::from_millis(1), consumer.recv_group())
				.await
				.is_err()
		);
		producer.write(frame(30_000, false)).unwrap();
		producer.cut(Some(Timestamp::from_micros(35_000).unwrap())).unwrap();
		let mut group = consumer.recv_group().await.unwrap().unwrap();
		let mut timestamps = Vec::new();
		while let Some(frame) = group.read_frame().await.unwrap() {
			timestamps.push(
				hang::container::Frame::decode(frame.payload)
					.unwrap()
					.timestamp
					.as_micros()
					.unwrap(),
			);
		}
		assert_eq!(timestamps, vec![20_000, 30_000]);
		assert_eq!(group.end(), Some(35_000));
	}

	#[tokio::test]
	async fn a_rewound_keyframe_is_refused() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(20_000, true)).unwrap();
		producer.write(frame(30_000, false)).unwrap();
		let err = producer.write(frame(0, true)).unwrap_err();
		assert!(matches!(err, crate::Error::TimestampRewind(_)));
	}

	/// The media frames of each group, without duration markers.
	fn media(groups: Vec<Vec<(u128, usize)>>) -> Vec<Vec<u128>> {
		groups
			.into_iter()
			.map(|group| {
				group
					.into_iter()
					.filter(|(_, len)| *len > 0)
					.map(|(ts, _)| ts)
					.collect()
			})
			.collect()
	}

	/// #3798's join: an IDR one frame below the open group's newest frame, but above its start,
	/// continues that group, so every frame of the next group presents after it.
	#[tokio::test]
	async fn a_keyframe_overlapping_the_open_group_continues_it() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(133_000, false)).unwrap();
		producer.write(frame(166_000, false)).unwrap();
		producer.write(frame(150_000, true)).unwrap();
		producer.write(frame(183_000, false)).unwrap();
		producer.write(frame(216_000, true)).unwrap();
		let _finished = producer.finish().unwrap();
		assert_eq!(
			media(collect_payloads(consumer, Wire::legacy(Kind::Video)).await),
			[vec![100_000, 133_000, 166_000, 150_000, 183_000], vec![216_000]]
		);
	}

	/// A splice whose keyframe lands just past the old content: a leading picture that would
	/// present at or before the old content's newest frame is dropped, with the keyframe's later
	/// leading pictures, which may reference it. The pictures presenting after the keyframe publish.
	#[tokio::test]
	async fn a_leading_picture_at_or_before_the_previous_group_is_dropped() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(166_000, false)).unwrap();
		producer.write(frame(133_000, false)).unwrap();
		producer.write(frame(200_000, true)).unwrap();
		producer.write(frame(150_000, false)).unwrap();
		producer.write(frame(166_000, false)).unwrap();
		producer.write(frame(183_000, false)).unwrap();
		producer.write(frame(233_000, false)).unwrap();
		let _finished = producer.finish().unwrap();
		assert_eq!(
			media(collect_payloads(consumer, Wire::legacy(Kind::Video)).await),
			[vec![100_000, 166_000, 133_000], vec![200_000, 233_000]]
		);
	}

	/// After a cut there is no open group for a keyframe at or before the newest frame to continue,
	/// so it is dropped with the frames decoding from it, until a keyframe past the newest frame.
	#[tokio::test]
	async fn a_keyframe_overlapping_a_closed_group_is_dropped() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(133_000, false)).unwrap();
		producer.write(frame(166_000, false)).unwrap();
		producer.cut(None).unwrap();
		producer.write(frame(150_000, true)).unwrap();
		assert!(producer.needs_keyframe());
		producer.write(frame(183_000, false)).unwrap();
		producer.write(frame(200_000, true)).unwrap();
		let _finished = producer.finish().unwrap();
		assert_eq!(
			media(collect_payloads(consumer, Wire::legacy(Kind::Video)).await),
			[vec![100_000, 133_000, 166_000], vec![200_000]]
		);
	}

	/// Group starts strictly increase, so a keyframe at the open group's start continues that group
	/// rather than opening one.
	#[tokio::test]
	async fn a_keyframe_at_the_previous_group_start_continues_it() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(120_000, true)).unwrap();
		let _finished = producer.finish().unwrap();
		assert_eq!(collect_starts(consumer).await, vec![100_000, 120_000]);
	}

	/// A frame below the start of the group before its own reaches back past a whole group.
	#[tokio::test]
	async fn a_frame_below_the_previous_group_start_is_refused() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(133_000, false)).unwrap();
		producer.write(frame(200_000, true)).unwrap();
		let err = producer.write(frame(90_000, false)).unwrap_err();
		assert!(matches!(err, crate::Error::TimestampRewind(_)));
	}

	#[tokio::test]
	async fn b_frames_within_a_group_are_accepted() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		for (index, timestamp) in [0, 66_000, 33_000].into_iter().enumerate() {
			producer.write(frame(timestamp, index == 0)).unwrap();
		}
		let _finished = producer.finish().unwrap();
		let groups = collect_payloads(consumer, Wire::legacy(Kind::Video)).await;
		assert_eq!(groups[0][..3], [(0, 2), (66_000, 2), (33_000, 2)]);
	}

	#[tokio::test]
	async fn open_gop_leading_pictures_above_the_previous_group_are_accepted() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(0, true)).unwrap();
		producer.write(frame(33_000, false)).unwrap();
		producer.write(frame(66_000, true)).unwrap();
		producer.write(frame(50_000, false)).unwrap();
		let _finished = producer.finish().unwrap();
		let groups = collect_payloads(consumer, Wire::legacy(Kind::Video)).await;
		assert_eq!(groups[1][0], (66_000, 2));
		assert_eq!(groups[1][1], (50_000, 2));
	}

	/// Random reordering, splices, and cuts: every frame of a group presents after every frame of
	/// the groups before it, and a frame is dropped only when it presents at or before a frame
	/// published ahead of it.
	///
	/// Each frame is its offset from a 33ms cadence, whether it is a keyframe, and whether a cut
	/// precedes it.
	fn check_groups_never_overlap(frames: Vec<(i64, bool, bool)>) -> proptest::test_runner::TestCaseResult {
		use proptest::prelude::*;

		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let mut consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		let mut accepted = Vec::new();
		for (index, (offset, keyframe, cut)) in frames.into_iter().enumerate() {
			if cut {
				producer.cut(None).unwrap();
			}
			let timestamp = (1_000_000 + 33_000 * index as i64 + offset) as u64;
			let written = producer.write(Frame {
				timestamp: Timestamp::from_micros(timestamp).unwrap(),
				decode: None,
				payload: Bytes::copy_from_slice(&(index as u32).to_be_bytes()),
				keyframe,
				duration: None,
			});
			if written.is_ok() {
				accepted.push((index as u32, timestamp as u128, keyframe));
			}
		}
		let _finished = producer.finish().unwrap();

		let mut groups: Vec<Vec<(u32, u128)>> = Vec::new();
		let mut spans = Vec::new();
		pollster::block_on(async {
			while let Some(mut group) = consumer.recv_group().await.unwrap() {
				let mut frames = Vec::new();
				while let Some(frame) = group.read_frame().await.unwrap() {
					let decoded = hang::container::Frame::decode(frame.payload).unwrap();
					if let Ok(index) = <[u8; 4]>::try_from(decoded.payload.as_ref()) {
						frames.push((u32::from_be_bytes(index), decoded.timestamp.as_micros().unwrap()));
					}
				}
				groups.push(frames);
				spans.push((group.start, group.end()));
			}
		});

		// No group starts inside the span of a group that ended whole.
		for pair in spans.windows(2) {
			let ((_, end), (next, _)) = (pair[0], pair[1]);
			prop_assert!(end.is_none_or(|end| next >= end), "{spans:?}");
		}

		let mut ceiling = None;
		for group in &groups {
			for &(_, timestamp) in group {
				prop_assert!(ceiling.is_none_or(|ceiling| timestamp > ceiling), "{groups:?}");
			}
			ceiling = group.iter().map(|&(_, timestamp)| timestamp).max().max(ceiling);
		}

		// Published frames are the accepted ones in order, less those at or before a frame
		// published ahead of them, those after a dropped keyframe until one is published, and
		// the leading pictures of a keyframe after one of them was dropped.
		let published: Vec<(bool, u32, u128)> = groups
			.iter()
			.flat_map(|group| group.iter().enumerate())
			.map(|(position, &(index, stamped))| (position == 0, index, stamped))
			.collect();
		let mut next = published.iter().peekable();
		let (mut newest, mut skipping) = (None, false);
		let (mut latest, mut tainted) = (None, false);
		// The source and stamped timestamps of the keyframe that opened the latest group.
		let mut opened = None;
		for &(index, source, keyframe) in &accepted {
			let published = next.next_if(|&&(_, published, _)| published == index);
			if let Some(&(true, _, stamped)) = published {
				// A keyframe opening a group inside a whole group's span is stamped past it.
				prop_assert!(keyframe && stamped >= source);
				opened = Some((source, stamped));
			}
			// A frame sharing the opening keyframe's source timestamp moves with it. Any other keeps
			// its own, even after a keyframe that continues the group.
			let timestamp = match opened {
				Some((opening, stamped)) if opening == source => stamped,
				_ => source,
			};
			if let Some(&(_, _, stamped)) = published {
				prop_assert_eq!(stamped, timestamp, "frame {} from {}", index, source);
				newest = newest.max(Some(stamped));
				skipping &= !keyframe;
				if keyframe {
					(latest, tainted) = (Some(stamped), false);
				}
				prop_assert!(
					keyframe || !tainted || latest.is_none_or(|latest| timestamp >= latest),
					"frame {index} at {timestamp} kept after a leading picture of {latest:?} was dropped"
				);
			} else {
				let leading = tainted && !keyframe && latest.is_some_and(|latest| timestamp < latest);
				prop_assert!(
					newest.is_some_and(|newest| timestamp <= newest) || (skipping && !keyframe) || leading,
					"frame {index} at {timestamp} was dropped above {newest:?}"
				);
				skipping |= keyframe;
				tainted |= !keyframe && latest.is_some_and(|latest| timestamp < latest);
			}
		}
		prop_assert!(next.peek().is_none(), "published a frame never accepted");
		Ok(())
	}

	#[test]
	fn groups_never_overlap_on_random_streams() {
		use proptest::test_runner::{Config, TestRunner};

		let mut runner = TestRunner::new(Config {
			cases: 256,
			failure_persistence: None,
			..Default::default()
		});
		let stream = proptest::collection::vec(
			(
				-150_000i64..150_000,
				proptest::bool::weighted(0.2),
				proptest::bool::weighted(0.03),
			),
			1..120,
		);
		runner.run(&stream, check_groups_never_overlap).unwrap();
	}

	/// A delta sharing the source timestamp of the keyframe that opened its group moves with it, even
	/// after another keyframe continued the group.
	#[test]
	fn groups_never_overlap_when_a_delta_shares_a_moved_start() {
		check_groups_never_overlap(vec![
			(-5492, true, false),
			(133_673, false, false),
			(141_878, true, false),
			(0, false, false),
			(0, false, false),
			(0, false, false),
			(0, false, false),
			(0, true, false),
			(0, false, true),
			(83_042, true, false),
			(0, false, false),
			(0, false, false),
			(0, false, false),
			(-48_958, false, false),
		])
		.unwrap();
	}

	#[tokio::test]
	async fn group_end_resets_after_discontinuity() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(1_000_000, true)).unwrap();
		producer.write(frame(1_010_000, false)).unwrap();
		producer.discontinuity().unwrap();
		producer.write(frame(1_020_000, true)).unwrap();
		producer.write(frame(1_040_000, false)).unwrap();
		let _finished = producer.finish().unwrap();
		let groups = collect_published(consumer).await;
		assert_eq!(groups.last().unwrap().2, Some(1_060_000));
	}

	/// A capture that reopens at once resumes sooner than one frame after the break. Guessing
	/// the closing group's end from its cadence would put that end past the resumed
	/// keyframe, which a consumer reads as a rewind and refuses.
	#[tokio::test]
	async fn a_prompt_resume_after_a_discontinuity_is_not_a_rewind() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let subscriber = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(1_000_000, true)).unwrap();
		producer.write(frame(1_040_000, false)).unwrap();
		producer.discontinuity().unwrap();
		// Resumed 10ms later, inside the 40ms cadence measured before the break.
		producer.write(frame(1_050_000, true)).unwrap();
		let _finished = producer.finish().unwrap();

		let mut consumer = crate::container::Consumer::new(subscriber, Wire::legacy(crate::container::Kind::Video));
		let mut timestamps = Vec::new();
		while let Some(frame) = consumer.read_frame().await.unwrap() {
			timestamps.push(frame.timestamp.as_micros().unwrap());
		}
		assert_eq!(timestamps, [1_000_000, 1_040_000, 1_050_000]);
	}

	/// A published group as a copy receives it: its start, its frames, and its End.
	type Published = (u64, Vec<moq_net::frame::Frame>, Option<u64>);

	/// Every group `consumer` reads, with its frames and End.
	async fn collect_published(consumer: moq_net::track::Subscriber) -> Vec<Published> {
		// Key order, oldest first, whatever the subscription's Group Order.
		let mut consumer = consumer.ordered();
		let mut groups = Vec::new();
		while let Some(mut group) = consumer.next_group().await.unwrap() {
			let mut frames = Vec::new();
			while let Some(frame) = group.read_frame().await.unwrap() {
				frames.push(frame);
			}
			groups.push((group.start, frames, group.end()));
		}
		groups
	}

	/// Replay `groups` into a fresh copy in `order`, as a lite-07 relay creates what arrives,
	/// returning what the copy refused. A GROUP_END accounts for the starts inside its span, which
	/// the copy then refuses, as the relay's subscription does.
	fn copy(groups: &[Published], order: impl IntoIterator<Item = usize>) -> moq_net::Result<()> {
		let copy = track_producer("copy", hang::container::track_info(hang::catalog::PRIORITY.video));
		// Out of order, so through a fill handler, as a relay's copy takes what arrives.
		let requests = copy.requests();
		for index in order {
			let (start, frames, end) = &groups[index];
			let (first, rest) = frames.split_first().expect("a group holds its first frame");
			let mut group =
				requests.create_group(moq_net::frame::Frame::new(first.timestamp, first.payload.clone()))?;
			assert_eq!(group.start, *start, "a group is keyed by its first frame");
			for frame in rest {
				group.write_frame(moq_net::frame::Frame::new(frame.timestamp, frame.payload.clone()))?;
			}
			match end {
				Some(end) => {
					group.finish_at(*end)?;
					requests.skip_groups(start + 1..*end);
				}
				None => drop(group.finish()?),
			}
		}
		Ok(())
	}

	/// The marker a discontinuity publishes after a cut starts at the End the cut gave its group,
	/// outside that group's span, so a lite-07 copy takes it whichever arrives first. One a unit
	/// inside the span is refused when it arrives second. Media resuming right at the marker is
	/// stamped one unit past it.
	#[tokio::test]
	async fn a_marker_after_a_cut_lands_outside_the_span_it_ended() {
		for (end, at) in [(Some(25_000), 25_000), (None, 20_000)] {
			let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
			let consumer = track.subscribe(replay());
			let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
			producer.write(frame(0, true)).unwrap();
			producer.write(frame(10_000, false)).unwrap();
			producer.cut(end.map(|us| Timestamp::from_micros(us).unwrap())).unwrap();
			producer.discontinuity().unwrap();
			producer.write(frame(at, true)).unwrap();
			producer.write(frame(at + 10_000, false)).unwrap();
			let _finished = producer.finish().unwrap();

			let groups = collect_published(consumer).await;
			let starts: Vec<_> = groups.iter().map(|(start, _, _)| *start).collect();
			assert_eq!(starts, [0, at, at + 1], "cut({end:?})");
			assert_eq!(groups[0].2, Some(at), "the cut ends its group whole");
			let resumed = groups[2].1[0].timestamp.as_micros().unwrap();
			assert_eq!(
				resumed,
				u128::from(at + 1),
				"the resumed keyframe is stamped past the marker"
			);

			for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0]] {
				copy(&groups, order).unwrap_or_else(|err| panic!("cut({end:?}) in {order:?}: {err}"));
			}
			let mut marker = groups[1].1[0].clone();
			marker.timestamp = Timestamp::from_micros(at - 1).unwrap();
			let inside = [groups[0].clone(), (at - 1, vec![marker], None)];
			assert!(
				copy(&inside, [0, 1]).is_err(),
				"a marker inside the span arriving second"
			);
		}
	}

	/// An explicit end below a frame the group holds is refused for every kind, without closing
	/// the group, rather than closing it without the End it meant.
	#[tokio::test]
	async fn a_cut_below_a_written_frame_is_refused_for_every_kind() {
		use crate::container::Kind;
		let cases: [(Kind, &[u64], u64, u64); 4] = [
			(Kind::Audio, &[0, 20_000], 10_000, 40_000),
			(Kind::Data, &[0, 20_000], 10_000, 20_000),
			(Kind::Video, &[0, 40_000], 20_000, 80_000),
			// Reordered: the newest frame presents before the last one decoded.
			(Kind::Video, &[0, 120_000, 40_000, 80_000], 100_000, 120_000),
		];
		for (kind, timestamps, below, end) in cases {
			let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
			let consumer = track.subscribe(replay());
			let mut producer = Producer::new(track, Wire::legacy(kind));
			for (index, timestamp) in timestamps.iter().enumerate() {
				producer.write(frame(*timestamp, index == 0)).unwrap();
			}
			let refused = producer.cut(Some(Timestamp::from_micros(below).unwrap()));
			assert!(
				matches!(refused, Err(crate::Error::InvalidEnd(_))),
				"{kind:?}: {refused:?}"
			);
			assert!(!producer.needs_keyframe(), "{kind:?}: the group stays open");
			producer.cut(Some(Timestamp::from_micros(end).unwrap())).unwrap();
			let _finished = producer.finish().unwrap();

			let groups = collect_published(consumer).await;
			assert_eq!(groups.len(), 1, "{kind:?}");
			assert_eq!(
				groups[0].2,
				Some(end),
				"{kind:?}: the group ends whole where it was cut"
			);
		}
	}

	/// A keyframe past the newest frame but below the End a cut estimated from the cadence, as a
	/// faster cadence or a duration rounded up overshoots, starts at that End rather than inside
	/// the span it closed, and the rest of its group follows.
	#[tokio::test]
	async fn a_keyframe_below_an_estimated_end_starts_at_it() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(166_000, false)).unwrap();
		producer.cut(None).unwrap();
		producer.write(frame(200_000, true)).unwrap();
		producer.write(frame(233_000, false)).unwrap();
		producer.write(frame(266_000, false)).unwrap();
		let _finished = producer.finish().unwrap();

		let groups = collect_published(consumer).await;
		assert_eq!(
			groups[0].2,
			Some(232_000),
			"the cut estimates one 66ms frame past the last"
		);
		assert_eq!(groups[1].0, 232_000, "the keyframe starts at the End");
		let decoded: Vec<_> = (groups[1].1.iter())
			.map(|frame| hang::container::Frame::decode(frame.payload.clone()).unwrap())
			.filter(|frame| !frame.payload.is_empty())
			.map(|frame| frame.timestamp.as_micros().unwrap())
			.collect();
		assert_eq!(decoded, [232_000, 233_000, 266_000]);
		copy(&groups, [1, 0]).unwrap();
	}

	/// A source whose stated durations overshoot its spacing moves each keyframe at most by that
	/// overshoot: the next End is estimated from where the source put the frame, not where its
	/// group start moved it, so the moves never add up into a rewind. Past twice the spacing, a
	/// keyframe at or below the newest frame is dropped rather than refused.
	#[tokio::test]
	async fn moved_keyframes_never_add_up_across_groups() {
		for (duration, starts) in [
			(144_000, vec![0, 144_000, 244_000, 344_000, 444_000, 544_000]),
			(250_000, vec![0, 250_000, 350_000, 550_000]),
		] {
			let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.audio));
			let consumer = track.subscribe(replay());
			let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Audio));
			for i in 0..6 {
				let frame = Frame {
					duration: Some(Timestamp::from_micros(duration).unwrap()),
					..frame(i * 100_000, true)
				};
				producer.write(frame).unwrap();
				producer.cut(None).unwrap();
			}
			let _finished = producer.finish().unwrap();

			let groups = collect_published(consumer).await;
			let published: Vec<_> = groups.iter().map(|(start, _, _)| *start).collect();
			assert_eq!(published, starts, "{duration}us frames every 100ms");
			copy(&groups, (0..groups.len()).rev()).unwrap();
		}
	}

	/// Parameter sets written as a keyframe ahead of their picture at one timestamp move with it:
	/// the picture continues the group the parameter sets opened, at the same moved start.
	#[tokio::test]
	async fn a_frame_at_a_moved_keyframes_timestamp_moves_with_it() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(100_000, true)).unwrap();
		producer.write(frame(166_000, false)).unwrap();
		producer.cut(None).unwrap();
		// The parameter sets, then their picture.
		producer.write(frame(200_000, true)).unwrap();
		producer.write(frame(200_000, true)).unwrap();
		producer.write(frame(233_000, false)).unwrap();
		let _finished = producer.finish().unwrap();

		assert_eq!(
			media(collect_payloads(consumer, Wire::legacy(Kind::Video)).await),
			[vec![100_000, 166_000], vec![232_000, 232_000, 233_000]]
		);
	}

	/// Published order is compared at the track's own precision: on a nanosecond track, a frame a
	/// nanosecond below its moved keyframe reorders the group though both share a microsecond.
	#[tokio::test]
	async fn a_frame_a_nanosecond_below_a_moved_keyframe_reorders_its_group() {
		let nanos = moq_net::Timescale::new(1_000_000_000).unwrap();
		let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_timescale(nanos);
		let track = track_producer("test", info);
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Stamped);
		let at = |nanoseconds: u64, keyframe: bool| Frame {
			timestamp: Timestamp::new(nanoseconds, nanos).unwrap(),
			decode: None,
			payload: Bytes::from_static(&[0xDE, 0xAD]),
			keyframe,
			duration: None,
		};
		producer.write(at(1_000_000, true)).unwrap();
		producer.write(at(1_500_000, false)).unwrap();
		producer.cut(Some(Timestamp::new(2_000_002, nanos).unwrap())).unwrap();
		// Below the End the cut set, so moved to it, while the frame after it presents a nanosecond
		// below and rides at the keyframe's time, since a group's timestamps never decrease.
		producer.write(at(1_900_000, true)).unwrap();
		producer.write(at(2_000_001, false)).unwrap();
		producer.cut(None).unwrap();
		let _finished = producer.finish().unwrap();

		let groups = collect_published(consumer).await;
		let timestamps: Vec<_> = groups[1].1.iter().map(|frame| frame.timestamp.value()).collect();
		assert_eq!(timestamps, [2_000_002, 2_000_002]);
		assert_eq!(groups[1].2, None, "a reordered group ends without an estimated End");
	}

	/// A frame after a moved keyframe that publishes below it reorders the group as published, so
	/// the group's presentation end no longer bounds its decode-order tail and no marker says so.
	#[tokio::test]
	async fn a_frame_published_below_a_moved_keyframe_reorders_its_group() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		producer.write(frame(0, true)).unwrap();
		producer.write(frame(100_000, false)).unwrap();
		producer.cut(Some(Timestamp::from_micros(232_000).unwrap())).unwrap();
		// Below the End the cut set, so moved to it, while the frame after it stays.
		producer.write(frame(200_000, true)).unwrap();
		producer.write(frame(220_000, false)).unwrap();
		producer.cut(None).unwrap();
		let _finished = producer.finish().unwrap();

		let groups = collect_payloads(consumer, Wire::legacy(Kind::Video)).await;
		assert_eq!(groups[1], vec![(232_000, 2), (220_000, 2)]);
	}

	/// An open GOP's leading pictures present after every frame of the group before theirs but
	/// before their keyframe, so inside the span of that group, which ends whole at the keyframe.
	/// That breaks nothing: each span holds no other group's start, and every frame of a group
	/// presents before every frame of a higher one.
	#[tokio::test]
	async fn open_gop_spans_hold_no_other_start() {
		let track = track_producer("test", hang::container::track_info(hang::catalog::PRIORITY.video));
		let consumer = track.subscribe(replay());
		let mut producer = Producer::new(track, Wire::legacy(crate::container::Kind::Video));
		// Decode order, in milliseconds: each keyframe's leading pictures reference the P-frame
		// before it.
		let decode_order = [
			(0, true),
			(90, false),
			(30, false),
			(60, false),
			(180, false),
			(120, false),
			(150, false),
			(270, true),
			(210, false),
			(240, false),
			(360, false),
			(300, false),
			(330, false),
			(450, true),
			(390, false),
		];
		for (millis, keyframe) in decode_order {
			producer.write(frame(millis * 1_000, keyframe)).unwrap();
		}
		let _finished = producer.finish().unwrap();

		let groups = collect_published(consumer).await;
		let starts: Vec<_> = groups.iter().map(|(start, _, _)| *start).collect();
		assert_eq!(starts, [0, 270_000, 450_000]);
		assert_eq!(groups[0].2, Some(270_000), "a group ends whole at the next keyframe");
		for (start, _, end) in &groups {
			let Some(end) = end else { continue };
			assert!(
				!starts.iter().any(|other| other > start && other < end),
				"[{start}, {end}) holds another start: {starts:?}"
			);
		}
		// The prefix keeps each presentation time; the transport keeps the newest so far.
		let presented: Vec<Vec<u128>> = (groups.iter())
			.map(|(_, frames, _)| {
				frames
					.iter()
					.map(|frame| {
						let decoded = hang::container::Frame::decode(frame.payload.clone()).unwrap();
						decoded.timestamp.as_micros().unwrap()
					})
					.collect()
			})
			.collect();
		assert_eq!(presented[1], [270_000, 210_000, 240_000, 360_000, 300_000, 330_000]);
		for pair in presented.windows(2) {
			let (lower, higher) = (pair[0].iter().max().unwrap(), pair[1].iter().min().unwrap());
			assert!(lower < higher, "{presented:?}");
		}
		copy(&groups, [2, 1, 0]).unwrap();
	}
}
