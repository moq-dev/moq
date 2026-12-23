use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::task::Poll;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use hang::catalog::{AudioCodec, AudioConfig, Catalog, Container, VideoCodec, VideoConfig};
use webm_iterable::matroska_spec::{Master, MatroskaSpec};
use webm_iterable::{WebmWriter, WriteOptions};

use crate::Result;
use crate::catalog::Stream;
use crate::container::Frame;
use crate::container::consumer::Event;
use crate::container::decode::{Bound, DecodeClock, MAX_REORDER_SPAN, Settle};
use crate::container::mkv::Error;
use crate::container::rotation::Rotation;
use crate::container::{ExportSource, NINETY_KHZ, ticks};

/// Matroska TimestampScale: 1 ms (in nanoseconds).
const TIMESTAMP_SCALE_NS: u64 = 1_000_000;

/// Subscribe to a moq broadcast and produce a single Matroska / WebM byte stream.
///
/// Built from a [`Source`](crate::Source), `Export` subscribes to the hang catalog,
/// (un)subscribes per-rendition tracks, decodes them via a per-track source, and
/// re-encodes everything as EBML + Segment + Tracks + Cluster/SimpleBlock tags ready
/// for any Matroska-aware consumer (ffplay, libwebm, browser MSE for WebM).
///
/// Use [`poll_next`](Self::poll_next) to pull byte chunks. The first chunk is the file
/// header (EBML + unknown-size Segment + Info + Tracks); subsequent chunks are
/// complete Cluster elements. By default a Cluster contains one GOP (rolled
/// over on each video keyframe, or on i16 timestamp overflow);
/// [`with_fragment_duration`](Self::with_fragment_duration) caps Cluster
/// duration for downstream consumers that throttle by fragment rate.
/// Returns `None` when the broadcast ends.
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
	jitter: crate::jitter::Buffer<String, Frame>,
	/// An already released frame waiting for the previous cluster to be returned.
	held: Option<(String, Frame)>,
	fragment_duration: Option<Duration>,

	tracks: HashMap<String, MkvTrack>,
	/// Renditions that joined after the header while a declared track of their kind still
	/// reads: each waits to continue a declared track of its kind that fails, and fails the
	/// export once none is left that could.
	spares: HashSet<String>,
	/// Renditions a spare replaced after their track failed, ignored while still listed.
	replaced: HashSet<String>,
	/// Catalog snapshot used to build the header. Retained until header emission;
	/// subsequent catalog updates only (un)subscribe tracks.
	catalog_snapshot: Option<Catalog>,

	/// Whether the file header has been emitted.
	header_emitted: bool,

	/// Currently-open cluster, accumulating frames until it's time to flush.
	cluster: Option<ClusterBuilder>,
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
	rendition: String,
	track_number: u64,
	kind: TrackKind,
	/// The TrackEntry the header declared.
	entry: Option<MatroskaSpec>,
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
	fn new(name: &str, source: ExportSource, kind: TrackKind, config: Option<VideoConfig>, track_number: u64) -> Self {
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
			rendition: name.to_string(),
			track_number,
			kind,
			entry: None,
			moved: false,
		}
	}

	/// Read `source`, the track the catalog moved this rendition to, after releasing the
	/// frames the old one left held for their DTS.
	fn rebind(
		&mut self,
		name: &str,
		source: ExportSource,
		jitter: &mut crate::jitter::Buffer<String, Frame>,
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

	/// Nothing more is read: the track ended or failed.
	fn finished(&self) -> bool {
		self.read != Read::Live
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
	fn start_group(&mut self, name: &str, jitter: &mut crate::jitter::Buffer<String, Frame>) -> Result<()> {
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
		name: &str,
		arrival: crate::jitter::Arrival<Frame>,
		jitter: &mut crate::jitter::Buffer<String, Frame>,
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

	fn release(&mut self, name: &str, jitter: &mut crate::jitter::Buffer<String, Frame>, flush: bool) -> Result<()> {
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
				jitter.push(name.to_owned(), arrival)?;
			}
		}
		let Some(config) = &self.config else { return Ok(()) };
		let bound = *self.reorder.get_or_insert_with(|| {
			let description = self.source.description();
			let declared = description.and_then(|description| match config.codec {
				VideoCodec::H264(_) => {
					crate::codec::h264::sps_reorder(crate::codec::h264::Avcc::parse(description).ok()?.sps.first()?)
				}
				VideoCodec::H265(_) => crate::codec::h265::sps_reorder(
					crate::codec::h265::base_sps(&crate::codec::h265::Hvcc::parse(description).ok()?.sps).ok()??,
				),
				_ => None,
			});
			let fields = description
				.filter(|_| matches!(config.codec, VideoCodec::H264(_)))
				.and_then(|description| {
					crate::codec::h264::sps_interlaced(crate::codec::h264::Avcc::parse(description).ok()?.sps.first()?)
				})
				.unwrap_or(false);
			crate::codec::video::Reorder::bound(declared, fields, crate::codec::video::CatalogTiming::new(config))
		});
		loop {
			let settle = match flush {
				true => Settle::All,
				false => self
					.clock
					.settle(bound, self.latest, jitter.delay(), crate::jitter::MAX_BYTES),
			};
			let Some((mut arrival, dts)) = self.clock.pop(bound, settle) else {
				break;
			};
			if !self.finished() && !flush {
				bound.release(&mut arrival.arrived, &mut arrival.read, self.latest);
			}
			arrival.decode = crate::jitter::Decode::from_ticks(dts);
			jitter.push(name.to_owned(), arrival)?;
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

struct ClusterBuilder {
	/// Cluster.Timestamp in ticks (ms).
	start_ticks: u64,
	/// The frames so far, copied once into the finished cluster.
	blocks: Vec<SimpleBlock>,
	/// Highest frame timestamp seen in this cluster.
	max_ticks: u64,
	/// Whether the cluster has at least one video frame appended. Audio-only
	/// content shouldn't trigger a GOP-boundary rollover on the first video
	/// keyframe (audio that arrived ahead of the keyframe gets folded into
	/// this cluster instead of a stale one).
	has_video: bool,
}

impl ClusterBuilder {
	fn new(start_ticks: u64) -> Self {
		Self {
			start_ticks,
			blocks: Vec::new(),
			max_ticks: start_ticks,
			has_video: false,
		}
	}

	fn append(
		&mut self,
		track_number: u64,
		frame_ticks: u64,
		keyframe: bool,
		payload: Bytes,
		is_video: bool,
	) -> Result<()> {
		let rel = (frame_ticks as i64)
			.checked_sub(self.start_ticks as i64)
			.ok_or(Error::ClusterUnderflow)?;
		let rel: i16 = rel.try_into().map_err(|_| Error::BlockTimestampOverflow)?;

		self.blocks.push(SimpleBlock {
			track_number,
			rel_ts: rel,
			keyframe,
			payload,
		});

		if frame_ticks > self.max_ticks {
			self.max_ticks = frame_ticks;
		}
		if is_video {
			self.has_video = true;
		}
		Ok(())
	}

	/// Returns true if a frame at the given timestamp can still fit in this cluster
	/// without overflowing the i16 block-relative-timestamp field.
	fn fits(&self, frame_ticks: u64) -> bool {
		match (frame_ticks as i64).checked_sub(self.start_ticks as i64) {
			Some(rel) => i16::try_from(rel).is_ok(),
			None => false,
		}
	}

	/// Build the full Cluster element bytes, in one buffer of their exact size.
	fn finish(self) -> Bytes {
		let ts_bytes = encode_uint(self.start_ticks);
		let ts_len = element_len(ID_TIMESTAMP, ts_bytes.len());
		let body_len = ts_len
			+ (self.blocks.iter())
				.map(|block| element_len(ID_SIMPLEBLOCK, block.len()))
				.sum::<usize>();

		let len = element_len(ID_CLUSTER, body_len);
		let mut out = BytesMut::with_capacity(len);
		write_tag_id(&mut out, ID_CLUSTER);
		write_vint(&mut out, body_len as u64);
		write_tag_id(&mut out, ID_TIMESTAMP);
		write_vint(&mut out, ts_bytes.len() as u64);
		out.extend_from_slice(&ts_bytes);
		for block in &self.blocks {
			block.write(&mut out);
		}
		debug_assert_eq!(out.len(), len, "the cluster is the size computed for it");
		out.freeze()
	}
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
			jitter: crate::jitter::Buffer::new(Duration::ZERO),
			held: None,
			fragment_duration: None,
			tracks: HashMap::new(),
			spares: HashSet::new(),
			replaced: HashSet::new(),
			catalog_snapshot: None,
			header_emitted: false,
			cluster: None,
		}
	}

	/// Set how far behind the live edge the export plays.
	///
	/// [`Delay::min`](crate::container::Delay::min) releases each frame that long after its decode
	/// time, dropping frames that arrive later, and is where each per-track source starts. A source
	/// whose clock runs further off ours than the output's may follow fails the export once it has
	/// used half of it. A feed more than 0.1 % off real time, as an importer starved of CPU or a
	/// path narrower than the media drained oldest first, is no clock: the export re-anchors a
	/// delay behind it once per timeline, and fails if it falls that far behind again once a new
	/// upstream group arrived, or once a track's frames have missed every deadline for ten
	/// minutes. [`Delay::max`](crate::container::Delay::max) is how late a source's group may
	/// fall before it is skipped. Zero for both (the default) releases each frame as soon as it is
	/// read and drops none as late, but a stalled group is still skipped once a newer one is ready.
	pub fn with_delay(mut self, delay: crate::container::Delay) -> Self {
		self.delay = delay;
		self.jitter = crate::jitter::Buffer::new(delay.min.unwrap_or_default());
		self
	}

	/// Cap the fragment (Cluster) duration.
	///
	/// By default Clusters roll over only on video keyframes (one cluster per GOP)
	/// or i16 timestamp overflow. Setting this caps each Cluster to roughly
	/// `duration` of frames, useful for downstream consumers that throttle by
	/// fragment rate. [`Duration::ZERO`] emits one Cluster per frame; otherwise
	/// the cap applies in addition to GOP / overflow rollover.
	///
	/// Accepts either `Duration` or `Option<Duration>` (where `None` restores
	/// the per-GOP default).
	pub fn with_fragment_duration(mut self, duration: impl Into<Option<Duration>>) -> Self {
		self.fragment_duration = duration.into();
		self
	}

	/// Get the next MKV byte chunk, or `None` once the export ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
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

		// A frame released into the open cluster returns nothing, yet may be what kept its track
		// from reading on: read again, since a track whose end already arrived wakes nothing.
		let mut released = false;
		loop {
			let (name, frame) = match self.held.take() {
				Some(held) => held,
				None => match self.jitter.poll_next(waiter) {
					Poll::Ready(ready) => {
						let ready = ready?;
						(ready.track, ready.item)
					}
					Poll::Pending if std::mem::take(&mut released) => {
						self.fill(waiter)?;
						continue;
					}
					Poll::Pending => break,
				},
			};
			released = true;
			if let Some(chunk) = self.feed_frame(&name, frame)? {
				return Poll::Ready(Ok(Some(chunk)));
			}
		}
		if !self.jitter.is_empty() {
			return Poll::Pending;
		}

		// 6. End-of-stream: flush any open cluster when every subscribed track
		// has finished. We don't require catalog EOS here - a long-lived
		// producer may keep the catalog open even after every active track has
		// ended, and we'd rather flush the cluster than hold the last frames.
		if !self.tracks.is_empty() && self.tracks.values().all(MkvTrack::finished) {
			if let Some(cluster) = self.cluster.take() {
				return Poll::Ready(Ok(Some(cluster.finish())));
			}
			if self.catalog.is_none() {
				return Poll::Ready(Ok(None));
			}
		} else if self.catalog.is_none() && self.tracks.is_empty() {
			return Poll::Ready(Ok(None));
		}

		// A finished track keeps its place: the header declared it, and the catalog may still
		// list it or move it to another track.
		Poll::Pending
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
					let geometry_ready = track.kind == TrackKind::Audio
						|| self
							.catalog_snapshot
							.as_ref()
							.and_then(|catalog| catalog.video.renditions.get(&track.rendition))
							.is_some_and(|config| track.source.video_geometry_ready(config));
					let declaring = !self.header_emitted || track.moved;
					if declaring && (!track.source.header_ready() || !geometry_ready) {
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
							return Err(Error::TrackChanged(name.clone()).into());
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
						bytes: frame.payload.len() + name.len(),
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
				if video && (track.declared.is_some() || !self.delay.min.unwrap_or_default().is_zero()) {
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
				while let Poll::Ready(now) = track.clock.poll_overdue(bound, self.jitter.delay(), waiter) {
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
	fn survive(&mut self, name: &str, err: crate::Error) -> Result<bool> {
		let continued = self.settle_spares()?;
		if self.tracks.values().all(MkvTrack::finished) {
			return Err(err);
		}
		if self.tracks.get(name).is_some_and(|track| track.read == Read::Lost) {
			tracing::warn!(track = name, %err, "rendition failed; the export keeps its other media");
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
		let mut names: Vec<String> = self.spares.iter().cloned().collect();
		names.sort();
		let mut continued = false;
		for name in names {
			let kind = match (catalog.video.renditions.get(&name), catalog.audio.renditions.get(&name)) {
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
					return Err(Error::HeaderAddedTrack(name).into());
				}
				continue;
			};
			let source = match kind {
				TrackKind::Video => {
					ExportSource::for_video(&self.source, &name, &catalog.video.renditions[&name], self.delay)?
				}
				TrackKind::Audio => {
					ExportSource::for_audio(&self.source, &name, &catalog.audio.renditions[&name], self.delay)?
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
				track.config = catalog.video.renditions.get(&track.rendition).cloned();
				track.reorder = None;
			}
			self.replaced.insert(failed);
			continued = true;
		}
		Ok(continued)
	}

	fn update_catalog(&mut self, mut catalog: Catalog) -> Result<()> {
		self.source.retain_selectable(&mut catalog);

		// Checked on every listing, so a rendition moved to a CMAF track is refused too.
		let mut active: HashMap<String, ()> = HashMap::new();
		for (name, config) in &catalog.video.renditions {
			ensure_legacy(&config.container, "video", name)?;
			active.insert(name.clone(), ());
		}
		for (name, config) in &catalog.audio.renditions {
			ensure_legacy(&config.container, "audio", name)?;
			active.insert(name.clone(), ());
		}

		// The MKV `Tracks` element is written once and can't be amended, so a rendition added
		// once the header has been emitted only continues a declared track of its kind that
		// failed ([`Self::settle_spares`]).
		//
		// A declared rendition that leaves the catalog (disabled, or retired) keeps its
		// track and is read to its own end: a disabled rendition idles until it re-enables,
		// and a retired one finishes on its own.
		if self.header_emitted {
			let mut spares = HashSet::new();
			for name in active.keys() {
				if self.replaced.contains(name) || self.tracks.values().any(|track| track.rendition == *name) {
					continue;
				}
				if !self.spares.contains(name) {
					tracing::warn!(track = %name, "rendition joined after the header; it waits to continue a failed one");
				}
				spares.insert(name.clone());
			}
			self.spares = spares;
			self.replaced.retain(|name| active.contains_key(name));
			for (name, config) in &catalog.audio.renditions {
				if let Some((key, track)) = self
					.tracks
					.iter_mut()
					.find(|(_, track)| track.rendition == *name && track.read != Read::Omitted)
					&& !track.source.reads(&self.source, name, config)
					&& let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)?
				{
					track.rebind(key, source, &mut self.jitter)?;
				}
			}
			for (name, config) in &catalog.video.renditions {
				if let Some((key, track)) = self
					.tracks
					.iter_mut()
					.find(|(_, track)| track.rendition == *name && track.read != Read::Omitted)
				{
					if !track.source.reads(&self.source, name, config)
						&& let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)?
					{
						track.rebind(key, source, &mut self.jitter)?;
					}
					let timing_changed = track
						.config
						.as_ref()
						.is_some_and(|old| old.jitter != config.jitter || old.framerate != config.framerate);
					track.config = Some(config.clone());
					if timing_changed {
						track.reorder = None;
						track.release(key, &mut self.jitter, false)?;
					}
				}
			}
			self.catalog_snapshot = Some(catalog);
			return self.settle_spares().map(|_| ());
		}

		// Nothing went out yet, so a rendition that left the catalog is dropped, and one the
		// catalog moved to another track starts over.
		self.tracks.retain(|name, track| {
			match (catalog.video.renditions.get(name), catalog.audio.renditions.get(name)) {
				(Some(config), _) => track.source.reads(&self.source, name, config),
				(None, Some(config)) => track.source.reads(&self.source, name, config),
				(None, None) => false,
			}
		});
		let mut next_track_number: u64 = self.tracks.values().map(|t| t.track_number).max().unwrap_or(0) + 1;

		for (name, config) in catalog.video.renditions.iter() {
			if self.tracks.contains_key(name) {
				continue;
			}
			let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track = MkvTrack::new(name, source, TrackKind::Video, Some(config.clone()), next_track_number);
			self.tracks.insert(name.clone(), track);
			next_track_number += 1;
		}

		for (name, config) in catalog.audio.renditions.iter() {
			if self.tracks.contains_key(name) {
				continue;
			}
			let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track = MkvTrack::new(name, source, TrackKind::Audio, None, next_track_number);
			self.tracks.insert(name.clone(), track);
			next_track_number += 1;
		}

		// Tracks change only before the header, so the clock waits on this set from here on.
		self.jitter.expect(self.tracks.keys().cloned());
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
		self.tracks.iter().any(|(name, track)| declarable(catalog, name, track))
			&& self
				.tracks
				.iter()
				.all(|(name, track)| track.finished() || declarable(catalog, name, track))
			&& catalog
				.video
				.renditions
				.keys()
				.all(|name| self.tracks.contains_key(name))
	}

	fn build_header(&mut self) -> Result<Bytes> {
		let catalog = self.catalog_snapshot.as_ref().ok_or(Error::NoCatalogSnapshot)?;

		// Decide DocType: webm only if every codec is WebM-allowed.
		let webm_only = catalog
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
			if let Some(track) = self.tracks.get_mut(name)
				&& track.finished()
				&& !declarable(catalog, name, track)
			{
				track.read = Read::Omitted;
				continue;
			}
			let track = self.tracks.get_mut(name).ok_or_else(|| match kind {
				TrackKind::Video => Error::MissingVideoTrack(name.clone()),
				TrackKind::Audio => Error::MissingAudioTrack(name.clone()),
			})?;
			let entry = track.track_entry(catalog, name)?;
			track.entry = Some(entry.clone());
			entries.push(entry);
		}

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

	/// Route an already-transformed frame through the cluster builder. Returns
	/// a chunk if the cluster rolled over (the returned chunk is the
	/// *previous* cluster; the new frame becomes the first block of a new
	/// open cluster).
	fn feed_frame(&mut self, name: &str, frame: Frame) -> Result<Option<Bytes>> {
		let track = self.tracks.get_mut(name).ok_or(Error::MissingTrack)?;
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

		// A zero cap means one cluster per frame. Emit immediately instead of
		// holding the frame until its successor rolls the cluster.
		if self.fragment_duration == Some(Duration::ZERO) {
			// A reconfiguration can leave a cluster open. Roll it out first and
			// retry this frame on the next poll.
			if let Some(open) = self.cluster.take() {
				self.held = Some((name.to_string(), frame));
				return Ok(Some(open.finish()));
			}
			let mut cluster = ClusterBuilder::new(frame_ticks);
			cluster.append(track_number, frame_ticks, keyframe, frame.payload, is_video)?;
			return Ok(Some(cluster.finish()));
		}

		let roll_over = match &self.cluster {
			None => true,
			Some(cluster) => {
				let overflow = !cluster.fits(frame_ticks);
				// Roll on a video keyframe only once the cluster already has video
				// frames in it - otherwise audio that arrived before the first
				// keyframe would split into its own (un-renderable) cluster.
				let gop_boundary = is_video && keyframe && cluster.has_video;
				let too_long = self
					.fragment_duration
					.is_some_and(|d| frame_ticks.saturating_sub(cluster.start_ticks) >= d.as_millis() as u64);
				overflow || gop_boundary || too_long
			}
		};

		let emit = if roll_over {
			let finished = self.cluster.take().map(|c| c.finish());
			self.cluster = Some(ClusterBuilder::new(frame_ticks));
			finished
		} else {
			None
		};

		self.cluster
			.as_mut()
			.unwrap()
			.append(track_number, frame_ticks, keyframe, frame.payload, is_video)?;

		Ok(emit)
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
const ID_CLUSTER: u32 = 0x1F43B675;
const ID_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLEBLOCK: u32 = 0xA3;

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

	fn write(&self, buf: &mut BytesMut) {
		write_tag_id(buf, ID_SIMPLEBLOCK);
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
