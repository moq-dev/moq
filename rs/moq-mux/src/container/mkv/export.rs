use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Cursor;
use std::task::Poll;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use hang::catalog::{AudioCodec, AudioConfig, Catalog, Container, TextConfig, TextFormat, VideoCodec, VideoConfig};
use webm_iterable::matroska_spec::{Master, MatroskaSpec};
use webm_iterable::{WebmWriter, WriteOptions};

use crate::Result;
use crate::catalog::Stream;
use crate::container::Frame;
use crate::container::consumer::Event;
use crate::container::decode::{Bound, DecodeClock, MAX_REORDER_SPAN, Settle};
use crate::container::merge;
use crate::container::mkv::Error;
use crate::container::name::{Name, Names};
use crate::container::rotation::Rotation;
use crate::container::text::{Cue, Decoder, Queue};
use crate::container::{ExportSource, NINETY_KHZ, ticks};

/// Matroska TimestampScale: 1 ms (in nanoseconds).
const TIMESTAMP_SCALE_NS: u64 = 1_000_000;

/// How far behind the source an [auto delay](Export::with_auto_delay) runs past what the catalog
/// declares, for network variation and uneven polling.
const MARGIN: Duration = Duration::from_millis(500);

/// Subscribe to a moq broadcast and produce a single Matroska / WebM byte stream.
///
/// Built from a [`Source`](crate::Source), `Export` subscribes to the hang catalog,
/// (un)subscribes per-rendition tracks, decodes them via a per-track source, and
/// re-encodes everything as EBML + Segment + Tracks + Cluster/SimpleBlock tags ready
/// for any Matroska-aware consumer (ffplay, libwebm, browser MSE for WebM).
///
/// Use [`poll_next`](Self::poll_next) to pull byte chunks. The first chunk is the file
/// header (EBML + unknown-size Segment + Info + Tracks); each subsequent chunk is
/// a media SimpleBlock or subtitle BlockGroup, preceded by
/// an unknown-size Cluster header when it opens a Cluster. By default a Cluster
/// contains one GOP (rolled over on each video keyframe, or on i16 timestamp overflow);
/// [`with_fragment_duration`](Self::with_fragment_duration) caps Cluster duration.
/// Returns `None` when the broadcast ends.
///
/// Text renditions use Matroska (not WebM): `utf8` becomes `S_TEXT/UTF8`, and WebVTT,
/// TTML and transcripts become `S_TEXT/WEBVTT`. A malformed subtitle ends only its track.
/// A caught-up subtitle never delays media. A cue finalized too late to fit the open cluster's
/// signed 16-bit millisecond offset is dropped.
///
/// ## Annex-B sources
///
/// `Export` accepts Annex-B sources (H.264 or H.265 with an empty catalog
/// `description`, whatever the codec string) by attaching a [`crate::codec::h264::Avc1`] /
/// [`crate::codec::h265::Hvc1`] to each affected track. The transform caches
/// parameter sets, builds the out-of-band `AVCDecoderConfigurationRecord` /
/// `HEVCDecoderConfigurationRecord`, and length-prefixes sample NALs. Header
/// emission is deferred until every such track has produced its codec config
/// (typically the first keyframe).
///
/// Only Legacy-container tracks (raw codec payloads) are supported. CMAF tracks
/// (moof+mdat passthrough) are rejected with a clear error.
///
/// A rendition the catalog moves to another track (a new `track` or `broadcast`) goes on
/// under its track number from the new track's first sync frame past what was read, when
/// the header's TrackEntry still describes it; otherwise, or when it goes back in time, the
/// export fails. A rendition whose track fails ends alone while another track still reads, and
/// a rendition of its kind that joins after the header continues it the same way: a publisher
/// that loses a source, such as a microphone, lists a replacement under a new name. One that
/// joins while a track of its kind still reads waits to continue that one should it fail.
pub struct Export<S: Stream> {
	source: crate::Source,
	catalog: Option<S>,
	delay: crate::container::Delay,
	/// The catalog sizes [`Self::delay`] until the header goes out.
	auto: bool,
	jitter: crate::jitter::Buffer<Name, Frame>,
	fragment_duration: Option<Duration>,

	names: Names,
	subtitles: std::collections::BTreeMap<String, Subtitle>,
	/// One frame the jitter buffer released, behind any settled cues through its timestamp.
	released: Option<(Name, Frame)>,
	tracks: HashMap<Name, MkvTrack>,
	/// Renditions that joined after the header while a declared track of their kind still
	/// reads: each waits to continue a declared track of its kind that fails, and fails the
	/// export once none is left that could.
	spares: HashSet<Name>,
	/// Renditions a spare replaced after their track failed, ignored while still listed.
	replaced: HashSet<Name>,
	disabled: crate::container::auto::Disabled<Name>,
	/// Catalog snapshot used to build the header. Retained until header emission;
	/// subsequent catalog updates only (un)subscribe tracks.
	catalog_snapshot: Option<Catalog>,

	/// Whether the file header has been emitted.
	header_emitted: bool,

	/// The cluster the last block went out in, which the next one joins unless it rolls over.
	cluster: Option<Cluster>,
}

/// Subtitles are sparse and have no decode clock.
struct Subtitle {
	number: u64,
	source: ExportSource,
	config: TextConfig,
	decoder: Decoder,
	queue: Queue,
	ended: bool,
}

impl Subtitle {
	fn first(&self) -> Option<&Cue> {
		self.queue
			.first()
			.filter(|cue| self.ended || self.decoder.ready(cue.start))
	}

	fn cut(&mut self) -> Result<()> {
		if let Some(cue) = self.decoder.cut() {
			self.queue.push(cue)?;
		}
		Ok(())
	}

	/// Recordings leave the backlog in the source. Live groups can expire there while
	/// media stalls, so drain them into the bounded cue queue on every wake.
	fn fill(&mut self, waiter: &kio::Waiter, live: bool) -> Result<()> {
		// Use the same batch as the HLS rendition reader. Even empty captions and
		// interim revisions spend a pass. Exhaustion schedules another poll while
		// letting the other tracks and any released frame make progress now.
		let mut budget = kio::coop::Budget::new(32);
		while !self.ended && (live || self.first().is_none()) && budget.poll_yield(waiter).is_ready() {
			let Poll::Ready(event) = self.source.poll_event(waiter) else {
				break;
			};
			if self.source.take_missed() {
				self.cut()?;
			}
			match event? {
				Some(Event::Frame { frame, .. }) => {
					for cue in self.decoder.decode(&frame)? {
						self.queue.push(cue)?;
					}
				}
				Some(Event::FrameEnd { end, .. }) => {
					if let Some(cue) = self.decoder.end(end)? {
						self.queue.push(cue)?;
					}
				}
				Some(Event::GroupEnd) => {
					let end = self.source.group_end().map(moq_net::Timestamp::try_from).transpose()?;
					self.decoder.group_end(end)?;
				}
				Some(Event::Cut { .. }) => self.cut()?,
				None => {
					self.ended = true;
					self.cut()?;
				}
			}
		}
		Ok(())
	}
}

struct MkvTrack {
	/// The inferred decode clock of a rendition that declares no `reorder`.
	clock: DecodeClock<crate::jitter::Arrival<Frame>>,
	/// The current group's clock, when its rendition declared `reorder` at the group's start.
	declared: Option<crate::container::declared::DeclaredClock<crate::jitter::Arrival<Frame>>>,
	config: Option<VideoConfig>,
	restart: u64,
	/// How the inferred clock bounds the reordering, read once the codec config is known.
	reorder: Option<Bound>,
	source: ExportSource,
	pending: Option<crate::jitter::Arrival<Frame>>,
	// When the source was subscribed: nothing it delivers reached the export before then.
	subscribed: kio::clock::Instant,
	// The latest arrival read from the source, or the time the decode clock's timer found the
	// frame held longest overdue, which settles the frames held for their DTS.
	latest: kio::clock::Instant,
	read: Read,
	/// The catalog rendition the track reads: the one the header declared it for, or a spare
	/// that continues it after that one failed.
	rendition: Name,
	track_number: u64,
	kind: TrackKind,
	/// The TrackEntry the header declared.
	entry: Option<MatroskaSpec>,
	/// How long the frames its clock holds keep back a merge.
	grace: merge::Grace,
	/// The source replaced the one the header was built from, so its frames wait until it
	/// can be checked against `entry`.
	moved: bool,
}

/// Whether a track still reads its source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
	Live,
	/// The track ended cleanly.
	Finished,
	/// The track itself failed. A spare of its kind may continue it.
	Lost,
	/// The track ended before its codec config, so the header left it out: nothing may continue
	/// it, or the file would carry a track number its header never declared.
	Omitted,
}

impl MkvTrack {
	/// A track numbered `track_number` reading rendition `name` from `source`, with the video
	/// `config` it was added under.
	fn new(name: &Name, source: ExportSource, kind: TrackKind, config: Option<VideoConfig>, track_number: u64) -> Self {
		Self {
			clock: Default::default(),
			declared: None,
			config,
			restart: 0,
			reorder: None,
			source,
			pending: None,
			subscribed: kio::clock::now(),
			latest: kio::clock::Instant::ZERO,
			read: Read::Live,
			rendition: name.clone(),
			track_number,
			kind,
			entry: None,
			grace: Default::default(),
			moved: false,
		}
	}

	/// Read `source`, the track the catalog moved this rendition to, after releasing the
	/// frames the old one left held for their DTS.
	fn rebind(
		&mut self,
		name: &Name,
		source: ExportSource,
		jitter: &mut crate::jitter::Buffer<Name, Frame>,
	) -> Result<()> {
		self.release(name, jitter, true)?;
		self.clock = Default::default();
		self.declared = None;
		self.reorder = None;
		self.source = source.continuing(&self.source);
		self.read = Read::Live;
		self.subscribed = kio::clock::now();
		self.moved = true;
		Ok(())
	}

	/// Whether the track, with no frame queued, may still queue one a merge should wait for: its
	/// source has media on the way, or its clock holds a frame. Once the [`merge::Grace`] ends, the
	/// frames an inferred clock holds are queued instead, so the other tracks never pass them.
	fn owes(
		&mut self,
		name: &Name,
		jitter: &mut crate::jitter::Buffer<Name, Frame>,
		waiter: &kio::Waiter,
	) -> Result<bool> {
		if self.finished() {
			return Ok(false);
		}
		if !self.source.caught_up(waiter) {
			return Ok(true);
		}
		let declared = self.declared.as_ref().and_then(|clock| clock.front());
		let held = declared.or(self.clock.front()).map(|arrival| arrival.read);
		if held.is_some_and(|read| self.grace.runs(read, waiter)) {
			return Ok(true);
		}
		if self.declared.is_none() {
			self.release(name, jitter, true)?;
		}
		Ok(false)
	}

	/// Nothing more is read: the track ended or failed.
	fn finished(&self) -> bool {
		self.read != Read::Live
	}

	/// Whether the track ended cleanly, or `None` where it owes the output nothing. A failed track
	/// keeps waiting for a spare to continue it.
	fn ended(&self, disabled: &crate::container::auto::Disabled<Name>) -> Option<bool> {
		match self.read {
			_ if disabled.contains(&self.rendition) => None,
			Read::Omitted => None,
			Read::Live | Read::Lost => Some(false),
			Read::Finished => Some(true),
		}
	}

	/// The TrackEntry declaring this track under its catalog entry in `catalog`.
	fn track_entry(&self, catalog: &Catalog, name: &str) -> Result<MatroskaSpec> {
		match self.kind {
			TrackKind::Video => {
				let config = catalog
					.video
					.renditions
					.get(name)
					.ok_or_else(|| Error::MissingVideoTrack(name.to_string()))?;
				let config = self.source.video_config(config).unwrap_or_else(|| config.clone());
				let rotation = Rotation::from_catalog(&catalog.video);
				build_video_track_entry(self.track_number, &config, self.source.description(), rotation)
			}
			TrackKind::Audio => {
				let config = catalog
					.audio
					.renditions
					.get(name)
					.ok_or_else(|| Error::MissingAudioTrack(name.to_string()))?;
				build_audio_track_entry(self.track_number, config)
			}
		}
	}

	/// Start a group: release the last one's frames, then clock this one at the depth its
	/// rendition declares now, or on the inferred clock when it declares none.
	fn start_group(&mut self, name: &Name, jitter: &mut crate::jitter::Buffer<Name, Frame>) -> Result<()> {
		let depth = match &self.config {
			Some(config) => crate::container::declared::depth(config)?,
			None => None,
		};
		// The inferred clock spans groups, so it is only flushed when a declaration replaces it.
		if self.declared.is_some() || depth.is_some() {
			self.release(name, jitter, true)?;
		}
		let prior = self.declared.take();
		self.declared = depth.map(|depth| crate::container::declared::DeclaredClock::after(prior, depth));
		Ok(())
	}

	/// Hold a video frame on its clock, then release what it settles.
	fn push(
		&mut self,
		name: &Name,
		arrival: crate::jitter::Arrival<Frame>,
		jitter: &mut crate::jitter::Buffer<Name, Frame>,
	) -> Result<()> {
		let pts = ticks(arrival.item.timestamp, NINETY_KHZ)?;
		match &mut self.declared {
			Some(clock) => {
				let source = arrival.item.timestamp;
				clock.push(arrival, pts, source)?
			}
			None => {
				let (arrived, bytes) = (arrival.arrived, arrival.bytes);
				self.clock.push(arrival, pts, arrived, bytes)
			}
		}
		self.release(name, jitter, false)
	}

	fn release(&mut self, name: &Name, jitter: &mut crate::jitter::Buffer<Name, Frame>, flush: bool) -> Result<()> {
		if let Some(clock) = &mut self.declared {
			while let Some((mut arrival, dts, pts)) = clock.pop(flush)? {
				// A tie the clock moved presents on the tick it moved to.
				if ticks(arrival.item.timestamp, NINETY_KHZ)? != pts {
					arrival.item.timestamp = moq_net::Timestamp::from_scale(pts, 90_000)?;
				}
				if self.read == Read::Live && !flush {
					arrival.arrived = arrival.arrived.max(self.latest);
				}
				arrival.decode = crate::jitter::Decode::from_ticks(dts);
				jitter.push(name.clone(), arrival)?;
			}
		}
		let Some(config) = &self.config else { return Ok(()) };
		let bound = *self.reorder.get_or_insert_with(|| {
			let config = self.source.video_config(config).unwrap_or_else(|| config.clone());
			crate::codec::video::Reorder::inferred(&config, self.source.description().map(|record| record.as_ref()))
		});
		loop {
			let settle = match flush {
				true => Settle::All,
				false => self
					.clock
					.settle(bound, self.latest, merge::patience(jitter), crate::jitter::MAX_BYTES),
			};
			let Some((mut arrival, dts)) = self.clock.pop(bound, settle) else {
				break;
			};
			if !self.finished() && !flush {
				bound.release(&mut arrival.arrived, &mut arrival.read, self.latest);
			}
			arrival.decode = crate::jitter::Decode::from_ticks(dts);
			jitter.push(name.clone(), arrival)?;
		}
		Ok(())
	}
}

/// Whether the header can declare `track`, read for rendition `name`: its codec config, and a
/// video track's geometry, are known.
fn declarable(catalog: &Catalog, name: &str, track: &MkvTrack) -> bool {
	track.source.header_ready()
		&& catalog
			.video
			.renditions
			.get(name)
			.is_none_or(|config| track.source.video_geometry_ready(config))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackKind {
	Video,
	Audio,
}

/// A Cluster whose unknown-size header went out, still open to blocks.
struct Cluster {
	/// Cluster.Timestamp in ticks (ms).
	start_ticks: u64,
	/// Whether the cluster has at least one video frame. Audio-only content
	/// shouldn't trigger a GOP-boundary rollover on the first video keyframe
	/// (audio that arrived ahead of the keyframe shares its cluster).
	has_video: bool,
}

impl<S: Stream> Export<S> {
	/// Subscribe to `source` and produce MKV byte chunks, driving track
	/// (un)subscription from `catalog`.
	///
	/// `catalog` is any [`Stream`] of catalog snapshots, typically a
	/// [`catalog::Consumer`](crate::catalog::Consumer) directly, or narrowed to
	/// one rendition set via [`Stream::select`](crate::catalog::Stream::select).
	pub fn new(source: crate::Source, catalog: S) -> Self {
		Self {
			source,
			catalog: Some(catalog),
			delay: crate::container::Delay::default(),
			auto: false,
			jitter: crate::jitter::Buffer::new(Duration::ZERO),
			fragment_duration: None,
			names: Names::default(),
			subtitles: Default::default(),
			released: None,
			tracks: HashMap::new(),
			spares: HashSet::new(),
			replaced: HashSet::new(),
			disabled: Default::default(),
			catalog_snapshot: None,
			header_emitted: false,
			cluster: None,
		}
	}

	/// Set how far behind the live edge the export plays.
	///
	/// [`Delay::min`](crate::container::Delay::min) releases each frame that long after its decode
	/// time, dropping frames that arrive later. A source
	/// whose clock runs further off ours than the output's may follow fails the export once it has
	/// used half of it. A feed more than 0.1 % off real time, as an importer starved of CPU or a
	/// path narrower than the media drained oldest first, is no clock: the export re-anchors a
	/// delay behind it once per timeline, and fails if it falls that far behind again once a new
	/// upstream group arrived, or once a track's frames have missed every deadline for ten
	/// minutes. [`Delay::max`](crate::container::Delay::max) is how far back each per-track source
	/// starts, and how late its group may fall before it is skipped. Zero for both (the default) releases each frame as soon as it is
	/// read and drops none as late, but a stalled group is still skipped once a newer one is ready.
	///
	/// With neither, as `Delay::default().with_max(None)`, the export starts at the oldest group
	/// held, skips nothing for staleness, and writes the media as fast as it arrives, merging the
	/// tracks by decode time: a frame waits while another track still has earlier media on its way,
	/// including subtitles already on their way, unless a track fills the buffer first.
	/// An idle subtitle at the live edge never waits for a future cue to release media.
	pub fn with_delay(mut self, delay: crate::container::Delay) -> Self {
		self.auto = false;
		self.jitter = merge::buffer(&self.jitter, delay);
		self.delay = crate::container::Delay::default().with_max(delay.max);
		self
	}

	/// Size the delay from the source instead of fixing it: 500 ms past the largest `delay + jitter`
	/// the catalog declares among the renditions muxed, counting at most a minute of it.
	///
	/// A source that hands over its media in bursts, such as HLS segments, declares their span as
	/// `jitter`, which a shorter fixed delay would drop as late. The delay follows the catalog until
	/// the header goes out and stays fixed from there. The last of this and
	/// [`with_delay`](Self::with_delay) wins.
	pub fn with_auto_delay(mut self) -> Self {
		self.auto = true;
		self.resize(MARGIN);
		self
	}

	/// Run `delay` behind the source from here on, before any frame reached the jitter buffer.
	fn resize(&mut self, delay: Duration) {
		self.delay = crate::container::Delay::default().with_max(delay);
		self.jitter = self.jitter.resized(delay);
		for track in self.tracks.values_mut() {
			track.source.set_delay(self.delay);
		}
		for track in self.subtitles.values_mut() {
			track.source.set_delay(self.delay);
		}
	}

	/// Cap the fragment (Cluster) duration.
	///
	/// By default Clusters roll over only on video keyframes (one cluster per GOP)
	/// or i16 timestamp overflow. Setting this caps each Cluster to roughly
	/// `duration` of frames, in addition to GOP / overflow rollover, and
	/// [`Duration::ZERO`] opens one per frame. Frames are emitted as they are
	/// released either way, never held for their Cluster to end.
	///
	/// Accepts either `Duration` or `Option<Duration>` (where `None` restores
	/// the per-GOP default).
	pub fn with_fragment_duration(mut self, duration: impl Into<Option<Duration>>) -> Self {
		self.fragment_duration = duration.into();
		self
	}

	/// Get the next MKV byte chunk, or `None` once the export ends.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>>> {
		// 1. Drain catalog updates.
		while let Some(catalog) = self.catalog.as_mut() {
			match catalog.poll_next(waiter)? {
				Poll::Ready(Some(snapshot)) => self.update_catalog(snapshot.value.without_ext())?,
				Poll::Ready(None) => {
					self.catalog = None;
					break;
				}
				Poll::Pending => break,
			}
		}

		self.fill(waiter)?;
		self.fill_subtitles(waiter);

		// 3. Before the header is emitted: keep pulling until every video
		// transform has produced its codec config. Frames arriving in this
		// phase land in `pending` already transformed; once the header lands
		// we drain them like any other pending frame.
		if !self.header_emitted {
			if self.header_ready() {
				let header = self.build_header()?;
				self.header_emitted = true;
				return Poll::Ready(Ok(Some(header)));
			}

			// Still waiting on codec configs. If every track is finished and
			// the header still isn't ready, the source never produced enough
			// info to build it.
			if self.catalog.is_none() && self.tracks.values().all(MkvTrack::finished) {
				return Poll::Ready(Ok(None));
			}

			return Poll::Pending;
		}

		if self.released.is_none() {
			self.merge(waiter)?;
			if let Poll::Ready(frame) = self.jitter.poll_next(waiter) {
				let frame = frame?;
				self.released = Some((frame.track, frame.item));
			}
		}

		// A cue goes before the first released frame at or past its start. Once media
		// ends there is no frame to wait for, even if the subtitle track stays live.
		let before = match &self.released {
			_ if self.subtitles.is_empty() => None,
			Some((_, frame)) => Some(frame.timestamp.as_millis()?),
			None if self.jitter.is_empty() && self.tracks.values().all(MkvTrack::finished) => Some(u128::MAX),
			None => None,
		};
		if let Some(before) = before
			&& let Some((number, format, cue)) = self.next_cue(before)?
		{
			if let Some(chunk) = self.feed_cue(number, &format, cue)? {
				return Poll::Ready(Ok(Some(chunk)));
			}
			// A dropped cue consumed input. Yield before looking for another so
			// a run of late cues cannot keep this poll busy indefinitely.
			waiter.waker().wake_by_ref();
			return Poll::Pending;
		}
		if let Some((name, frame)) = self.released.take() {
			return Poll::Ready(self.feed_frame(&name, frame).map(Some));
		}

		if let Poll::Ready(name) = self.jitter.poll_starved(waiter, |name| {
			(self.tracks.get(name)).and_then(|track| track.ended(&self.disabled))
		}) {
			return Poll::Ready(Err(self.empty(&self.tracks[&name])));
		}

		// An open cluster has an unknown size, so the end of the stream closes it.
		if self.jitter.is_empty()
			&& self.subtitles.values().all(|track| track.ended)
			&& self.catalog.is_none()
			&& self.tracks.values().all(MkvTrack::finished)
		{
			return Poll::Ready(self.end());
		}

		// A finished track keeps its place: the header declared it, and the catalog may still
		// list it or move it to another track.
		Poll::Pending
	}

	/// Hold a merge back while a track with nothing queued owes a frame, reading the others on.
	fn merge(&mut self, waiter: &kio::Waiter) -> Result<()> {
		while self.jitter.merges() {
			let mut owed = false;
			for (name, track) in &mut self.tracks {
				if !self.jitter.holds(name) && !self.disabled.contains(&track.rendition) {
					owed |= track.owes(name, &mut self.jitter, waiter)?;
				}
			}
			for track in self.subtitles.values_mut() {
				owed |= !track.ended && track.first().is_none() && !track.source.caught_up(waiter);
			}
			if !self.jitter.hold_merge(owed) || !owed {
				break;
			}
			self.fill(waiter)?;
		}
		Ok(())
	}

	/// The end of the stream, or the failure of the first track that wrote nothing of what it read.
	fn end(&self) -> Result<Option<Bytes>> {
		let starved = (self.tracks.iter())
			.filter(|(key, track)| track.ended(&self.disabled).is_some() && self.jitter.starved(*key))
			.min_by_key(|(_, track)| track.track_number);
		match starved {
			Some((_, track)) => Err(self.empty(track)),
			None => Ok(None),
		}
	}

	fn empty(&self, track: &MkvTrack) -> crate::Error {
		crate::Error::EmptyTrack {
			track: track.rendition.to_string(),
			delay: self.jitter.delay(),
		}
	}

	#[cfg(test)]
	pub(super) fn next_deadline(&self) -> Option<kio::clock::Instant> {
		self.jitter.next_deadline()
	}

	/// How many frames the export holds between its sources and the output.
	#[cfg(test)]
	pub(super) fn buffered(&self) -> usize {
		self.jitter.len() + self.tracks.values().map(|track| track.clock.len()).sum::<usize>()
	}

	/// How many video frames wait on a declared clock for their DTS.
	#[cfg(test)]
	pub(super) fn held(&self) -> usize {
		self.tracks
			.values()
			.filter_map(|track| track.declared.as_ref())
			.map(|clock| clock.len())
			.sum()
	}

	#[cfg(test)]
	pub(super) fn with_replay(mut self) -> Self {
		self.jitter = self.jitter.replay();
		self
	}

	#[cfg(test)]
	pub(super) fn with_max_bytes(mut self, bytes: usize) -> Self {
		self.jitter = self.jitter.with_max_bytes(bytes);
		self
	}

	/// Read each track within its jitter window, preserving ingress timing before buffering.
	fn fill(&mut self, waiter: &kio::Waiter) -> Result<()> {
		let mut lost = Vec::new();
		for (name, track) in &mut self.tracks {
			// The source has nothing more to read right now, rather than more held back for room.
			let mut silent = false;
			loop {
				if self.header_emitted && self.jitter.full(name, waiter) {
					let _ = track.source.poll_received(waiter);
					break;
				}
				if !self.header_emitted && track.pending.is_some() {
					break;
				}
				let arrival = if let Some(pending) = track.pending.take() {
					pending
				} else {
					if track.finished() {
						break;
					}
					let event = match track.source.poll_event(waiter) {
						Poll::Ready(Err(err)) if track.source.lost() => {
							track.read = Read::Lost;
							lost.push((name.clone(), err));
							break;
						}
						event => event?,
					};
					let (frame, arrived) = match event {
						Poll::Ready(Some(Event::Frame { frame, arrived })) => (frame, arrived.max(track.subscribed)),
						// A group that ended or was cut short holds frames no later one can precede.
						Poll::Ready(Some(Event::GroupEnd | Event::Cut { .. })) => {
							if track.declared.is_some() {
								track.release(name, &mut self.jitter, true)?;
							}
							continue;
						}
						Poll::Ready(Some(Event::FrameEnd { .. })) => continue,
						Poll::Ready(None) => {
							track.read = Read::Finished;
							break;
						}
						Poll::Pending => {
							silent = true;
							break;
						}
					};
					track.latest = track.latest.max(arrived);
					let geometry_ready = |track: &MkvTrack| {
						track.kind == TrackKind::Audio
							|| self
								.catalog_snapshot
								.as_ref()
								.and_then(|catalog| catalog.video.renditions.get(&*track.rendition))
								.is_some_and(|config| track.source.video_geometry_ready(config))
					};
					let declaring = !self.header_emitted || track.moved;
					if declaring && (!track.source.header_ready() || !geometry_ready(track)) {
						continue;
					}
					// A moved rendition's track must be the one the header declared, before any of
					// its frames go out.
					if track.moved
						&& let Some(catalog) = self.catalog_snapshot.as_ref()
					{
						let entry = track.track_entry(catalog, &track.rendition)?;
						if !track
							.entry
							.as_ref()
							.is_some_and(|declared| same_decoder(declared, &entry))
						{
							return Err(Error::TrackChanged(name.to_string()).into());
						}
						track.moved = false;
					}
					crate::jitter::Arrival {
						arrived,
						read: kio::clock::now(),
						deadline_floor: None,
						decode: frame.timestamp.try_into()?,
						restart: track.source.markers(),
						sync: track.kind == TrackKind::Audio || frame.keyframe,
						leading: false,
						bytes: frame.payload.len(),
						delivered: track.source.take_heard(),
						item: frame,
					}
				};
				if !self.header_emitted {
					track.pending = Some(arrival);
					break;
				}
				let video = track.kind == TrackKind::Video;
				if video && arrival.restart != track.restart {
					track.release(name, &mut self.jitter, true)?;
					track.clock = Default::default();
					track.declared = None;
					track.restart = arrival.restart;
				}
				if video && arrival.item.keyframe {
					track.start_group(name, &mut self.jitter)?;
				}
				// A declared depth is checked even when nothing is scheduled by decode time.
				let scheduled = !self.jitter.delay().is_zero() || self.jitter.merges();
				if video && (track.declared.is_some() || scheduled) {
					track.push(name, arrival, &mut self.jitter)?;
				} else {
					self.jitter.push(name.clone(), arrival)?;
				}
			}
			if track.finished() {
				track.release(name, &mut self.jitter, true)?;
			}
			// A silent source reads no later arrival to settle what its clock holds, so its timer does.
			if let Some(bound) = track.reorder.filter(|_| silent) {
				while let Poll::Ready(now) = track.clock.poll_overdue(bound, merge::patience(&self.jitter), waiter) {
					track.latest = track.latest.max(now);
					track.release(name, &mut self.jitter, false)?;
				}
			}
		}
		let mut continued = false;
		for (name, err) in lost {
			continued |= self.survive(&name, err)?;
		}
		// A track that ended may have been the last a spare could continue. A continued track's
		// new source is read now, since nothing else would wake the export for it.
		if self.settle_spares()? || continued {
			return self.fill(waiter);
		}
		self.await_held();
		Ok(())
	}

	/// The clock is acquired only once video whose decode clock counts pictures has released the
	/// first frame it holds, waiting up to [`MAX_REORDER_SPAN`], as that hold can outlast two
	/// delays ([`crate::jitter::Engine::await_held`]). Set after what was read reached the clocks,
	/// before the jitter buffer is polled.
	fn await_held(&mut self) {
		let held = (self.tracks.iter())
			.filter(|(_, track)| {
				track.kind == TrackKind::Video
					&& track.read == Read::Live
					&& track.declared.is_none()
					&& track.reorder.is_some_and(|bound| track.clock.holds_first(bound))
			})
			.map(|(name, _)| name.clone())
			.collect();
		self.jitter.await_held(held, MAX_REORDER_SPAN);
	}

	/// Whether the export outlives the failure of track `name`, which [`Self::fill`] ended.
	///
	/// A spare of its kind continues it at once. Otherwise, while another track still reads,
	/// only that rendition ends: a publisher that loses a source, such as a microphone, may
	/// list a replacement, which continues it then. With nothing left reading, the failure is
	/// the export's, as before. Returns whether a spare continued a track.
	fn survive(&mut self, name: &Name, err: crate::Error) -> Result<bool> {
		let continued = self.settle_spares()?;
		if self.tracks.values().all(MkvTrack::finished) {
			return Err(err);
		}
		if self.tracks.get(name).is_some_and(|track| track.read == Read::Lost) {
			tracing::warn!(track = %name, %err, "rendition failed; the export keeps its other media");
		}
		Ok(continued)
	}

	/// Continue each failed track with a spare of its kind, holding the other spares while a
	/// track of their kind still reads. A spare with neither is a rendition the header never
	/// declared, which fails the export. Returns whether a spare continued a track, whose new
	/// source has yet to be polled.
	fn settle_spares(&mut self) -> Result<bool> {
		let Some(catalog) = self.catalog_snapshot.as_ref() else {
			return Ok(false);
		};
		let mut names: Vec<Name> = self.spares.iter().cloned().collect();
		// By name, not the order they joined in.
		names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
		let mut continued = false;
		for name in names {
			let kind = match (
				catalog.video.renditions.get(&*name),
				catalog.audio.renditions.get(&*name),
			) {
				(Some(_), _) => TrackKind::Video,
				(None, Some(_)) => TrackKind::Audio,
				(None, None) => continue,
			};
			let failed = self
				.tracks
				.iter()
				.filter(|(_, track)| track.kind == kind && track.read == Read::Lost)
				.map(|(key, track)| (track.track_number, key.clone()))
				.min();
			let Some((_, key)) = failed else {
				if !self
					.tracks
					.values()
					.any(|track| track.kind == kind && !track.finished())
				{
					return Err(Error::HeaderAddedTrack(name.to_string()).into());
				}
				continue;
			};
			let source = match kind {
				TrackKind::Video => {
					ExportSource::for_video(&self.source, &name, &catalog.video.renditions[&*name], self.delay)?
				}
				TrackKind::Audio => {
					ExportSource::for_audio(&self.source, &name, &catalog.audio.renditions[&*name], self.delay)?
				}
			};
			let Some(source) = source else {
				continue;
			};
			self.spares.remove(&name);
			let track = self.tracks.get_mut(&key).expect("a failed track");
			tracing::info!(track = %name, replaces = %track.rendition, "continuing a failed rendition");
			track.rebind(&key, source, &mut self.jitter)?;
			let failed = std::mem::replace(&mut track.rendition, name);
			if kind == TrackKind::Video {
				track.config = catalog.video.renditions.get(&*track.rendition).cloned();
				track.reorder = None;
			}
			self.replaced.insert(failed);
			continued = true;
		}
		Ok(continued)
	}

	fn update_catalog(&mut self, mut catalog: Catalog) -> Result<()> {
		let held: HashSet<&Name> = self.tracks.values().map(|track| &track.rendition).collect();
		self.disabled
			.update(&catalog, |name| held.contains(name), |name| self.names.intern(name));
		self.source.retain_selectable(&mut catalog);

		// Checked on every listing, so a rendition moved to a CMAF track is refused too.
		let mut listed: BTreeSet<&str> = BTreeSet::new();
		for (name, config) in &catalog.video.renditions {
			ensure_legacy(&config.container, "video", name)?;
			listed.insert(name);
		}
		for (name, config) in &catalog.audio.renditions {
			ensure_legacy(&config.container, "audio", name)?;
			listed.insert(name);
		}
		let active: BTreeSet<Name> = listed.into_iter().map(|name| self.names.intern(name)).collect();

		// The MKV `Tracks` element is written once and can't be amended, so a rendition added
		// once the header has been emitted only continues a declared track of its kind that
		// failed ([`Self::settle_spares`]).
		//
		// A declared rendition that leaves the catalog (disabled, or retired) keeps its
		// track and is read to its own end: a disabled rendition idles until it re-enables,
		// and a retired one finishes on its own.
		if self.header_emitted {
			for (name, track) in &mut self.subtitles {
				let Some(config) = catalog.text.renditions.get(name) else {
					continue;
				};
				if !track.config.same_identity(config) {
					if track.ended {
						continue;
					}
					tracing::warn!(%name, "subtitle identity changed after the Matroska header");
					track.ended = true;
					track.source.stop();
				} else if !track.source.reads(&self.source, name, config)
					&& let Some(source) = ExportSource::for_text(&self.source, name, config, self.delay)?
				{
					track.source = source.continuing(&track.source);
					track.decoder = Decoder::of(config)?;
					track.ended = false;
				} else {
					track.decoder.reclip(config);
				}
			}
			// Which track reads each rendition.
			let reading: HashMap<Name, Name> = (self.tracks.iter())
				.map(|(key, track)| (track.rendition.clone(), key.clone()))
				.collect();
			let mut spares = HashSet::new();
			for name in &active {
				if self.replaced.contains(name) || reading.contains_key(name) {
					continue;
				}
				if !self.spares.contains(name) {
					tracing::warn!(track = %name, "rendition joined after the header; it waits to continue a failed one");
				}
				spares.insert(name.clone());
			}
			self.spares = spares;
			self.replaced.retain(|name| active.contains(name));
			let key = |name: &str| self.names.get(name).and_then(|name| reading.get(name));
			for (name, config) in &catalog.audio.renditions {
				let Some(key) = key(name) else { continue };
				let track = self.tracks.get_mut(key).expect("a track reads it");
				if track.read != Read::Omitted
					&& !track.source.reads(&self.source, name, config)
					&& let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)?
				{
					track.rebind(key, source, &mut self.jitter)?;
				}
			}
			for (name, config) in &catalog.video.renditions {
				let Some(key) = key(name) else { continue };
				let track = self.tracks.get_mut(key).expect("a track reads it");
				if track.read == Read::Omitted {
					continue;
				}
				if !track.source.reads(&self.source, name, config)
					&& let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)?
				{
					track.rebind(key, source, &mut self.jitter)?;
				}
				let timing_changed = track
					.config
					.as_ref()
					.is_some_and(|old| old.framerate != config.framerate);
				track.config = Some(config.clone());
				if timing_changed {
					track.reorder = None;
					track.release(key, &mut self.jitter, false)?;
				}
			}
			self.names
				.retain(|name| active.contains(name) || self.tracks.contains_key(name) || reading.contains_key(name));
			self.catalog_snapshot = Some(catalog);
			return self.settle_spares().map(|_| ());
		}

		// Nothing went out yet, so a rendition that left the catalog is dropped, and one the
		// catalog moved to another track starts over.
		self.tracks.retain(|name, track| {
			match (
				catalog.video.renditions.get(&**name),
				catalog.audio.renditions.get(&**name),
			) {
				(Some(config), _) => track.source.reads(&self.source, name, config),
				(None, Some(config)) => track.source.reads(&self.source, name, config),
				(None, None) => false,
			}
		});
		let mut next_track_number: u64 = self.tracks.values().map(|t| t.track_number).max().unwrap_or(0) + 1;

		for (name, config) in catalog.video.renditions.iter() {
			let key = self.names.intern(name);
			if self.tracks.contains_key(&key) {
				continue;
			}
			let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track = MkvTrack::new(&key, source, TrackKind::Video, Some(config.clone()), next_track_number);
			self.tracks.insert(key, track);
			next_track_number += 1;
		}

		for (name, config) in catalog.audio.renditions.iter() {
			let key = self.names.intern(name);
			if self.tracks.contains_key(&key) {
				continue;
			}
			let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track = MkvTrack::new(&key, source, TrackKind::Audio, None, next_track_number);
			self.tracks.insert(key, track);
			next_track_number += 1;
		}

		let mut previous = std::mem::take(&mut self.subtitles);
		for (name, config) in &catalog.text.renditions {
			if !Decoder::supports(&config.format) || !crate::catalog::hang::supported_text(name, &config.container) {
				continue;
			}
			if let Some(mut track) = previous.remove(name)
				&& track.config.same_identity(config)
				&& track.source.reads(&self.source, name, config)
			{
				track.decoder.reclip(config);
				track.config = config.clone();
				track.number = next_track_number;
				self.subtitles.insert(name.clone(), track);
				next_track_number += 1;
				continue;
			}
			let Some(source) = ExportSource::for_text(&self.source, name, config, self.delay)? else {
				continue;
			};
			self.subtitles.insert(
				name.clone(),
				Subtitle {
					number: next_track_number,
					source,
					config: config.clone(),
					decoder: Decoder::of(config)?,
					queue: Queue::default(),
					ended: false,
				},
			);
			next_track_number += 1;
		}

		if self.auto {
			let video = (catalog.video.renditions.values()).map(|config| (config.delay, config.jitter));
			let audio = (catalog.audio.renditions.values()).map(|config| (config.delay, config.jitter));
			let text = self
				.subtitles
				.values()
				.map(|track| (track.config.delay, track.config.jitter));
			let delay = crate::container::auto::delay(MARGIN, video.chain(audio).chain(text));
			if delay != self.jitter.delay() {
				tracing::info!(?delay, "sized the MKV export delay from the catalog");
				self.resize(delay);
			}
		}

		// Tracks change only before the header, so the clock waits on this set from here on.
		self.jitter.expect(self.tracks.keys().cloned());
		self.names.retain(|name| self.tracks.contains_key(name));
		self.catalog_snapshot = Some(catalog);
		Ok(())
	}

	/// Header is ready when the catalog snapshot has arrived, at least one track
	/// is subscribed, and every track's [`ExportSource`] has resolved its codec
	/// config (from the catalog `description` or built by the transform).
	///
	/// The non-empty guard matters for a mid-stream subscriber: before the
	/// catalog arrives `tracks` is empty, and `all()` would otherwise be
	/// vacuously true and send us into `build_header` with no snapshot.
	fn header_ready(&self) -> bool {
		let Some(catalog) = self.catalog_snapshot.as_ref() else {
			return false;
		};
		// A track that ended before its codec config can't be declared, and holds nothing back.
		// A live catalog may announce subtitles before its encoder has a video config.
		// Only commit to a text-only header once there is something to write.
		let text = !self.subtitles.is_empty()
			&& (self.catalog.is_none() || self.subtitles.values().any(|track| track.first().is_some()));
		(text || self.tracks.iter().any(|(name, track)| declarable(catalog, name, track)))
			&& self
				.tracks
				.iter()
				.all(|(name, track)| track.finished() || declarable(catalog, name, track))
			&& catalog
				.video
				.renditions
				.keys()
				.all(|name| self.names.get(name).is_some_and(|name| self.tracks.contains_key(name)))
	}

	fn build_header(&mut self) -> Result<Bytes> {
		let catalog = self.catalog_snapshot.as_ref().ok_or(Error::NoCatalogSnapshot)?;

		// Decide DocType: webm only if every codec is WebM-allowed.
		let webm_only = self.subtitles.is_empty()
			&& catalog
				.video
				.renditions
				.values()
				.all(|c| matches!(c.codec, VideoCodec::VP8 | VideoCodec::VP9(_) | VideoCodec::AV1(_)))
			&& catalog
				.audio
				.renditions
				.values()
				.all(|c| matches!(c.codec, AudioCodec::Opus));
		let doc_type = if webm_only { "webm" } else { "matroska" };

		let mut entries: Vec<MatroskaSpec> = Vec::new();
		let video = catalog.video.renditions.keys().map(|name| (name, TrackKind::Video));
		let audio = catalog.audio.renditions.keys().map(|name| (name, TrackKind::Audio));
		for (name, kind) in video.chain(audio) {
			let key = self.names.get(name);
			if let Some(track) = key.and_then(|key| self.tracks.get_mut(key))
				&& track.finished()
				&& !declarable(catalog, name, track)
			{
				track.read = Read::Omitted;
				continue;
			}
			let track = key.and_then(|key| self.tracks.get_mut(key)).ok_or_else(|| match kind {
				TrackKind::Video => Error::MissingVideoTrack(name.clone()),
				TrackKind::Audio => Error::MissingAudioTrack(name.clone()),
			})?;
			let entry = track.track_entry(catalog, name)?;
			track.entry = Some(entry.clone());
			entries.push(entry);
		}

		entries.extend(
			self.subtitles
				.values()
				.map(|track| build_text_track_entry(track.number, &track.config)),
		);
		let mut dest = Cursor::new(Vec::new());
		{
			let mut writer = WebmWriter::new(&mut dest);
			writer
				.write(&MatroskaSpec::Ebml(Master::Full(vec![
					MatroskaSpec::DocType(doc_type.to_string()),
					MatroskaSpec::DocTypeVersion(4),
					MatroskaSpec::DocTypeReadVersion(2),
				])))
				.map_err(Error::from)?;
			writer
				.write_advanced(
					&MatroskaSpec::Segment(Master::Start),
					WriteOptions::is_unknown_sized_element(),
				)
				.map_err(Error::from)?;
			writer
				.write(&MatroskaSpec::Info(Master::Full(vec![
					MatroskaSpec::TimestampScale(TIMESTAMP_SCALE_NS),
					MatroskaSpec::MuxingApp("moq-mux".to_string()),
					MatroskaSpec::WritingApp("moq-mux".to_string()),
				])))
				.map_err(Error::from)?;
			writer
				.write(&MatroskaSpec::Tracks(Master::Full(entries)))
				.map_err(Error::from)?;
			writer.flush().map_err(Error::from)?;
		}

		Ok(Bytes::from(dest.into_inner()))
	}

	fn fill_subtitles(&mut self, waiter: &kio::Waiter) {
		for (name, track) in &mut self.subtitles {
			if let Err(err) = track.fill(waiter, self.delay.max.is_some()) {
				tracing::warn!(%name, %err, "ending a failed subtitle track");
				track.source.stop();
				track.ended = true;
			}
		}
	}

	fn next_cue(&mut self, before: u128) -> Result<Option<(u64, TextFormat, Cue)>> {
		let Some((start, _, track)) = self
			.subtitles
			.values_mut()
			.filter_map(|track| Some((track.first()?.start, track.number, track)))
			.min_by_key(|(start, number, _)| (start.value(), *number))
		else {
			return Ok(None);
		};
		if start.as_millis()? > before {
			return Ok(None);
		}
		Ok(track
			.queue
			.pop()
			.map(|cue| (track.number, track.config.format.clone(), cue)))
	}

	fn feed_cue(&mut self, track_number: u64, format: &TextFormat, cue: Cue) -> Result<Option<Bytes>> {
		let (payload, additional) = match cue_block(format, &cue) {
			Ok(block) => block,
			Err(err) => {
				tracing::warn!(track_number, %err, "dropping a cue Matroska can't carry");
				return Ok(None);
			}
		};
		let (start, end) = crate::container::text::millis(&cue).map_err(|_| Error::TimestampOverflow)?;
		let start = u64::try_from(start).map_err(|_| Error::TimestampU64)?;
		let duration = u64::try_from(end).map_err(|_| Error::TimestampU64)? - start;
		let mut out = BytesMut::new();
		let offset = self
			.cluster
			.as_ref()
			.map(|cluster| i128::from(start) - i128::from(cluster.start_ticks));
		let rel = match offset {
			Some(delta) if delta < i128::from(i16::MIN) => {
				tracing::warn!(
					track_number,
					"dropping a cue that became final after the media past it was written"
				);
				return Ok(None);
			}
			Some(delta)
				if delta <= i128::from(i16::MAX)
					&& self.fragment_duration.is_none_or(|d| delta < d.as_millis() as i128) =>
			{
				delta as i16
			}
			_ => {
				self.cluster = Some(Cluster {
					start_ticks: start,
					has_video: false,
				});
				out.extend_from_slice(&CLUSTER_HEADER);
				write_element(&mut out, ID_TIMESTAMP, &encode_uint(start));
				0
			}
		};
		let mut group = BytesMut::new();
		let block = SimpleBlock {
			track_number,
			rel_ts: rel,
			keyframe: false,
			payload: payload.into(),
		};
		block.write_as(&mut group, ID_BLOCK);
		write_element(&mut group, ID_BLOCKDURATION, &encode_uint(duration));
		if let Some(additional) = additional {
			let mut more = BytesMut::new();
			write_element(&mut more, ID_BLOCKADDID, &encode_uint(1));
			write_element(&mut more, ID_BLOCKADDITIONAL, additional.as_bytes());
			let mut additions = BytesMut::new();
			write_element(&mut additions, ID_BLOCKMORE, &more);
			write_element(&mut group, ID_BLOCKADDITIONS, &additions);
		}
		write_element(&mut out, ID_BLOCKGROUP, &group);
		Ok(Some(out.freeze()))
	}

	/// Encode an already-transformed frame as a SimpleBlock, behind the header of a new cluster
	/// when the open one can't or shouldn't take it.
	fn feed_frame(&mut self, name: &Name, frame: Frame) -> Result<Bytes> {
		let track = self.tracks.get(name).ok_or(Error::MissingTrack)?;
		let track_number = track.track_number;
		let is_video = track.kind == TrackKind::Video;
		// Every audio frame is a seek point; its keyframe bit only marks where a group starts.
		let keyframe = !is_video || frame.keyframe;

		// MKV's wire scale is ms (TIMESTAMP_SCALE_NS = 1_000_000). Re-express the
		// frame's timestamp directly at MILLI rather than going through micros.
		let frame_ticks: u64 = frame
			.timestamp
			.as_millis()?
			.try_into()
			.map_err(|_| Error::TimestampU64)?;

		// The block's offset into the open cluster, or `None` to start a new one.
		let rel_ts = self.cluster.as_ref().and_then(|cluster| {
			// Roll on a video keyframe only once the cluster already has video
			// frames in it - otherwise audio that arrived before the first
			// keyframe would split into its own (un-renderable) cluster.
			let gop_boundary = is_video && keyframe && cluster.has_video;
			let too_long = self
				.fragment_duration
				.is_some_and(|d| u128::from(frame_ticks.saturating_sub(cluster.start_ticks)) >= d.as_millis());
			if gop_boundary || too_long {
				return None;
			}
			let rel_ts = (frame_ticks as i64).checked_sub(cluster.start_ticks as i64)?;
			i16::try_from(rel_ts).ok()
		});

		let block = SimpleBlock {
			track_number,
			rel_ts: rel_ts.unwrap_or(0),
			keyframe,
			payload: frame.payload,
		};
		let block_len = element_len(ID_SIMPLEBLOCK, block.len());

		let cluster = match &mut self.cluster {
			Some(cluster) if rel_ts.is_some() => {
				cluster.has_video |= is_video;
				None
			}
			cluster => {
				*cluster = Some(Cluster {
					start_ticks: frame_ticks,
					has_video: is_video,
				});
				Some(encode_uint(frame_ticks))
			}
		};
		// Both cases copy the payload once, into a buffer of the chunk's exact size.
		let cluster_len = cluster.as_ref().map_or(0, |timestamp| {
			CLUSTER_HEADER.len() + element_len(ID_TIMESTAMP, timestamp.len())
		});
		let len = cluster_len + block_len;
		let mut out = BytesMut::with_capacity(len);
		if let Some(timestamp) = cluster {
			out.extend_from_slice(&CLUSTER_HEADER);
			write_tag_id(&mut out, ID_TIMESTAMP);
			write_vint(&mut out, timestamp.len() as u64);
			out.extend_from_slice(&timestamp);
		}
		block.write_as(&mut out, ID_SIMPLEBLOCK);
		debug_assert_eq!(out.len(), len, "the chunk is the size computed for it");
		Ok(out.freeze())
	}
}

fn ensure_legacy(container: &Container, kind: &str, name: &str) -> Result<()> {
	match container {
		// MKV emits raw codec payloads, so it accepts wire formats whose
		// frames are raw codec bitstreams (Legacy, LOC, Raw, CTS).
		Container::Legacy | Container::Loc | Container::Raw | Container::Cts => Ok(()),
		Container::Cmaf { .. } => Err(Error::UnsupportedCmafTrack {
			kind: kind.to_string(),
			name: name.to_string(),
		}
		.into()),
		other => Err(crate::Error::unsupported_container(other)),
	}
}

/// Whether two TrackEntries configure the same decoder. The fields that only describe the track may
/// differ: a replacement in another language, or shown at another size or rotation, still decodes.
fn same_decoder(a: &MatroskaSpec, b: &MatroskaSpec) -> bool {
	match (a, b) {
		(MatroskaSpec::TrackEntry(Master::Full(a)), MatroskaSpec::TrackEntry(Master::Full(b)))
		| (MatroskaSpec::Video(Master::Full(a)), MatroskaSpec::Video(Master::Full(b))) => {
			let configures = |field: &&MatroskaSpec| {
				!matches!(
					field,
					MatroskaSpec::Language(_)
						| MatroskaSpec::LanguageIETF(_)
						| MatroskaSpec::DisplayWidth(_)
						| MatroskaSpec::DisplayHeight(_)
						// Written only for the rotation.
						| MatroskaSpec::Projection(_)
				)
			};
			let (mut a, mut b) = (a.iter().filter(configures), b.iter().filter(configures));
			loop {
				match (a.next(), b.next()) {
					(None, None) => return true,
					(Some(a), Some(b)) if same_decoder(a, b) => {}
					_ => return false,
				}
			}
		}
		_ => a == b,
	}
}

/// The size in pixels that shows `config`'s coded picture at its display aspect, or `None` when it
/// has square samples: the smallest multiple of the aspect that covers the picture, so the ratio
/// stays exact.
fn display_size(config: &VideoConfig) -> Option<(u64, u64)> {
	let positive = |size: Option<u32>| size.filter(|size| *size > 0).map(u64::from);
	let (width, height) = (positive(config.coded_width)?, positive(config.coded_height)?);
	let aspect_width = positive(config.display_aspect_width)?;
	let aspect_height = positive(config.display_aspect_height)?;
	if width * aspect_height == height * aspect_width {
		return None;
	}
	let scale = width.div_ceil(aspect_width).max(height.div_ceil(aspect_height));
	Some((aspect_width * scale, aspect_height * scale))
}

fn build_video_track_entry(
	track_number: u64,
	config: &VideoConfig,
	description: Option<&Bytes>,
	rotation: Option<Rotation>,
) -> Result<MatroskaSpec> {
	// The description came from either the catalog (avc1/hvc1 sources) or
	// the codec transform (Annex-B sources synthesizing it from inline params).
	let codec_private = description.map(|b| b.to_vec());

	let (codec_id, codec_private) = match &config.codec {
		VideoCodec::VP8 => ("V_VP8", None),
		VideoCodec::VP9(_) => ("V_VP9", None),
		VideoCodec::AV1(_) => ("V_AV1", codec_private),
		VideoCodec::H264(_) => {
			let avcc = codec_private.ok_or(Error::MissingH264Avcc)?;
			("V_MPEG4/ISO/AVC", Some(avcc))
		}
		VideoCodec::H265(_) => {
			let hvcc = codec_private.ok_or(Error::MissingH265Hvcc)?;
			("V_MPEGH/ISO/HEVC", Some(hvcc))
		}
		other => return Err(Error::UnsupportedVideoExport(format!("{:?}", other)).into()),
	};

	let mut video_children: Vec<MatroskaSpec> = Vec::new();
	if let Some(w) = config.coded_width {
		video_children.push(MatroskaSpec::PixelWidth(w as u64));
	}
	if let Some(h) = config.coded_height {
		video_children.push(MatroskaSpec::PixelHeight(h as u64));
	}
	if let Some((width, height)) = display_size(config) {
		video_children.push(MatroskaSpec::DisplayWidth(width));
		video_children.push(MatroskaSpec::DisplayHeight(height));
	}
	if let Some(colour) = config.color.as_ref().and_then(matroska_colour) {
		video_children.push(colour);
	}
	if let Some(roll) = rotation.and_then(Rotation::roll) {
		// The size elements above describe the picture before the roll.
		video_children.push(MatroskaSpec::Projection(Master::Full(vec![
			MatroskaSpec::ProjectionType(0),
			MatroskaSpec::ProjectionPoseYaw(0.0),
			MatroskaSpec::ProjectionPosePitch(0.0),
			MatroskaSpec::ProjectionPoseRoll(roll),
		])));
	}

	let mut entry: Vec<MatroskaSpec> = vec![
		MatroskaSpec::TrackNumber(track_number),
		MatroskaSpec::TrackUID(track_number),
		MatroskaSpec::TrackType(1),
		// An omitted Language means English.
		MatroskaSpec::Language(crate::container::lang::UNDETERMINED.into()),
		MatroskaSpec::CodecID(codec_id.to_string()),
	];
	if let Some(cp) = codec_private {
		entry.push(MatroskaSpec::CodecPrivate(cp));
	}
	if !video_children.is_empty() {
		entry.push(MatroskaSpec::Video(Master::Full(video_children)));
	}

	Ok(MatroskaSpec::TrackEntry(Master::Full(entry)))
}

/// The Matroska `Colour` element for a catalog colour, carrying only the fields it sets.
pub(super) fn matroska_colour(color: &hang::catalog::Color) -> Option<MatroskaSpec> {
	let mut children = Vec::new();
	if let Some(v) = color.matrix {
		children.push(MatroskaSpec::MatrixCoefficients(v.into()));
	}
	if let Some(range) = color.range {
		children.push(MatroskaSpec::Range(match range {
			hang::catalog::ColorRange::Limited => 1,
			hang::catalog::ColorRange::Full => 2,
		}));
	}
	if let Some(v) = color.transfer {
		children.push(MatroskaSpec::TransferCharacteristics(v.into()));
	}
	if let Some(v) = color.primaries {
		children.push(MatroskaSpec::Primaries(v.into()));
	}
	if let Some(light) = color.content_light {
		children.push(MatroskaSpec::MaxCLL(light.max_cll.into()));
		children.push(MatroskaSpec::MaxFALL(light.max_fall.into()));
	}
	if let Some(m) = color.mastering {
		children.push(MatroskaSpec::MasteringMetadata(Master::Full(vec![
			MatroskaSpec::PrimaryRChromaticityX(m.red.x),
			MatroskaSpec::PrimaryRChromaticityY(m.red.y),
			MatroskaSpec::PrimaryGChromaticityX(m.green.x),
			MatroskaSpec::PrimaryGChromaticityY(m.green.y),
			MatroskaSpec::PrimaryBChromaticityX(m.blue.x),
			MatroskaSpec::PrimaryBChromaticityY(m.blue.y),
			MatroskaSpec::WhitePointChromaticityX(m.white.x),
			MatroskaSpec::WhitePointChromaticityY(m.white.y),
			MatroskaSpec::LuminanceMax(m.max_luminance),
			MatroskaSpec::LuminanceMin(m.min_luminance),
		])));
	}
	(!children.is_empty()).then_some(MatroskaSpec::Colour(Master::Full(children)))
}

pub(super) fn build_audio_track_entry(track_number: u64, config: &AudioConfig) -> Result<MatroskaSpec> {
	let (codec_id, codec_private) = match &config.codec {
		AudioCodec::Opus => (
			"A_OPUS",
			Some(match &config.description {
				Some(description) => description.to_vec(),
				None => crate::codec::opus::Config::new(config.sample_rate, config.channel_count)
					.encode()?
					.to_vec(),
			}),
		),
		AudioCodec::AAC(_) => (
			"A_AAC",
			Some(
				config
					.description
					.as_ref()
					.ok_or(Error::MissingAacDescription)?
					.to_vec(),
			),
		),
		AudioCodec::Flac => (
			"A_FLAC",
			// A_FLAC CodecPrivate is the FLAC header (the `fLaC` marker plus metadata
			// blocks), which is exactly the catalog description.
			Some(
				config
					.description
					.as_ref()
					.ok_or(Error::MissingFlacDescription)?
					.to_vec(),
			),
		),
		// MP3 carries its config in band, so there's no codec private.
		AudioCodec::Mp3 => ("A_MPEG/L3", None),
		other => return Err(Error::UnsupportedAudioExport(format!("{:?}", other)).into()),
	};

	let mut entry = vec![
		MatroskaSpec::TrackNumber(track_number),
		MatroskaSpec::TrackUID(track_number),
		MatroskaSpec::TrackType(2),
		MatroskaSpec::Language(crate::container::lang::bibliographic(config.lang.as_deref())),
	];
	if let Some(lang) = config
		.lang
		.as_ref()
		.filter(|lang| crate::container::lang::well_formed(lang))
	{
		entry.push(MatroskaSpec::LanguageIETF(lang.clone()));
	}
	entry.push(MatroskaSpec::CodecID(codec_id.to_string()));
	// The catalog names the output rate. Under explicit SBR, Matroska puts the core's rate first
	// and the output after it, as a separate field.
	let core_rate = match (&config.codec, &codec_private) {
		(AudioCodec::AAC(aac), Some(asc)) if matches!(aac.profile, 5 | 29) => {
			Some(crate::codec::aac::in_band(asc)?.sample_rate)
		}
		_ => None,
	};
	if let Some(cp) = codec_private {
		entry.push(MatroskaSpec::CodecPrivate(cp));
	}
	let mut audio = vec![
		MatroskaSpec::SamplingFrequency(core_rate.unwrap_or(config.sample_rate) as f64),
		MatroskaSpec::Channels(config.channel_count as u64),
	];
	if core_rate.is_some_and(|core| core != config.sample_rate) {
		audio.push(MatroskaSpec::OutputSamplingFrequency(config.sample_rate as f64));
	}
	entry.push(MatroskaSpec::Audio(Master::Full(audio)));

	Ok(MatroskaSpec::TrackEntry(Master::Full(entry)))
}

/// EBML tag IDs we hand-encode.
const ID_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLEBLOCK: u32 = 0xA3;

/// A Cluster's ID and unknown size (in eight bytes, as the Segment's is), which ends it at the next
/// Cluster or the end of the stream.
const CLUSTER_HEADER: [u8; 12] = [0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

/// A SimpleBlock element, whose body on the wire is:
///   <track-number VINT> <timestamp i16 BE> <flags u8> <frame data>
struct SimpleBlock {
	track_number: u64,
	/// Ticks since the cluster's timestamp.
	rel_ts: i16,
	keyframe: bool,
	payload: Bytes,
}

impl SimpleBlock {
	/// The size of the element's body.
	fn len(&self) -> usize {
		vint_len(self.track_number) + 2 + 1 + self.payload.len()
	}

	fn write_as(&self, buf: &mut BytesMut, id: u32) {
		write_tag_id(buf, id);
		write_vint(buf, self.len() as u64);
		write_vint(buf, self.track_number);
		buf.put_i16(self.rel_ts);
		buf.put_u8(if self.keyframe { 0x80 } else { 0 });
		buf.extend_from_slice(&self.payload);
	}
}

/// The size of an element whose body is `body` bytes.
fn element_len(id: u32, body: usize) -> usize {
	(4 - id.leading_zeros() as usize / 8) + vint_len(body as u64) + body
}

/// Write an EBML tag ID (the canonical encoding has the high bit of the leading byte set).
fn write_tag_id(buf: &mut BytesMut, id: u32) {
	let bytes = id.to_be_bytes();
	let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
	buf.extend_from_slice(&bytes[start..]);
}

/// Encode a u64 as a big-endian byte sequence using the minimum number of bytes.
fn encode_uint(value: u64) -> Vec<u8> {
	if value == 0 {
		return vec![0];
	}
	let leading_zero_bytes = (value.leading_zeros() / 8) as usize;
	let bytes = value.to_be_bytes();
	bytes[leading_zero_bytes..].to_vec()
}

/// The bytes [`write_vint`] encodes `value` in.
fn vint_len(value: u64) -> usize {
	let mut width = 1;
	while width < 8 && value >= (1u64 << (7 * width)) - 1 {
		width += 1;
	}
	width
}

/// Encode an unsigned integer as an EBML variable-length integer (VINT).
fn write_vint(buf: &mut BytesMut, value: u64) {
	let width = vint_len(value);
	let marker = 1u8 << (8 - width);
	let mut bytes = [0u8; 8];
	for i in 0..width {
		bytes[width - 1 - i] = (value >> (8 * i)) as u8;
	}
	bytes[0] |= marker;
	buf.extend_from_slice(&bytes[..width]);
}

/// The TrackEntry of a text rendition: `S_TEXT/UTF8` for `utf8`, `S_TEXT/WEBVTT` for the rest.
fn build_text_track_entry(track_number: u64, config: &TextConfig) -> MatroskaSpec {
	let mut entry = vec![
		MatroskaSpec::TrackNumber(track_number),
		MatroskaSpec::TrackUID(track_number),
		MatroskaSpec::TrackType(17),
	];
	if config.format == TextFormat::Utf8 {
		entry.push(MatroskaSpec::CodecID("S_TEXT/UTF8".to_string()));
	} else {
		entry.push(MatroskaSpec::CodecID("S_TEXT/WEBVTT".to_string()));
		// The WebVTT file body before its first cue.
		entry.push(MatroskaSpec::CodecPrivate(b"WEBVTT".to_vec()));
		// A cue's settings and identifier ride in BlockAddID 1.
		entry.push(MatroskaSpec::MaxBlockAdditionID(1));
	}
	if let Some(label) = &config.label {
		entry.push(MatroskaSpec::Name(label.clone()));
	}
	// Without Language, readers take the track as English.
	entry.push(MatroskaSpec::Language(crate::container::lang::bibliographic(
		config.lang.as_deref(),
	)));
	if let Some(lang) = &config.lang {
		// LanguageBCP47, which readers that know it read instead of Language.
		entry.push(MatroskaSpec::LanguageIETF(lang.clone()));
	}
	MatroskaSpec::TrackEntry(Master::Full(entry))
}

/// A cue as a Block's payload and BlockAdditional for a track in `format`, per the Matroska codec
/// specification's `S_TEXT/UTF8` and `S_TEXT/WEBVTT`.
fn cue_block(format: &TextFormat, cue: &Cue) -> std::result::Result<(String, Option<String>), &'static str> {
	if *format == TextFormat::Utf8 {
		return Ok((crate::container::srt::text(&cue.text), None));
	}
	// Inline timestamps count from the Block's timestamp.
	let text = match crate::container::text::has_timestamp(&cue.text) {
		true => {
			let duration = cue
				.end
				.checked_sub(cue.start)
				.map_err(|_| "cue ends before it starts")?;
			let start = moq_net::Timestamp::from_micros(0).map_err(|_| "cue timestamp overflow")?;
			let end = start.checked_add(duration).map_err(|_| "cue timestamp overflow")?;
			crate::container::text::rebase(&cue.text, start..end, cue.start)?
		}
		false => cue.text.clone(),
	};
	// The settings line, then the identifier line.
	let additional =
		(!cue.settings.is_empty() || !cue.id.is_empty()).then(|| format!("{}\n{}\n", cue.settings, cue.id));
	Ok((text, additional))
}

/// EBML tag IDs we hand-encode.
const ID_BLOCKGROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCKDURATION: u32 = 0x9B;
const ID_BLOCKADDITIONS: u32 = 0x75A1;
const ID_BLOCKMORE: u32 = 0xA6;
const ID_BLOCKADDID: u32 = 0xEE;
const ID_BLOCKADDITIONAL: u32 = 0xA5;

/// Write an EBML element: its ID, its size, then `body`.
fn write_element(buf: &mut BytesMut, id: u32, body: &[u8]) {
	write_tag_id(buf, id);
	write_vint(buf, body.len() as u64);
	buf.extend_from_slice(body);
}
