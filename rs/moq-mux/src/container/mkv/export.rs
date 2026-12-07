use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::task::Poll;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use hang::catalog::{AudioCodec, AudioConfig, Catalog, Container, TextConfig, TextFormat, VideoCodec, VideoConfig};
use webm_iterable::matroska_spec::{Master, MatroskaSpec};
use webm_iterable::{WebmWriter, WriteOptions};

use crate::Result;
use crate::catalog::Stream;
use crate::container::ExportSource;
use crate::container::Frame;
use crate::container::consumer::Event;
use crate::container::decode::{DecodeClock, Settle};
use crate::container::mkv::Error;
use crate::container::text::{Cue, Decoder};

/// Matroska TimestampScale: 1 ms (in nanoseconds).
const TIMESTAMP_SCALE_NS: u64 = 1_000_000;

/// Subscribe to a moq broadcast and produce a single Matroska / WebM byte stream.
///
/// Built from a [`Source`](crate::Source), `Export` subscribes to the hang catalog,
/// (un)subscribes per-rendition tracks, decodes them via a per-track source, and
/// re-encodes everything as EBML + Segment + Tracks + Cluster/SimpleBlock (BlockGroup for text) tags ready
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
///
/// ## Text
///
/// Every text rendition whose format has cues ([`Decoder::supports`]), in a container other than
/// CMAF, becomes a subtitle track (one in a CMAF or unknown container is ignored with a warning):
/// `utf8` as `S_TEXT/UTF8` (SubRip text), and `vtt`, `ttml`, and `transcript` as `S_TEXT/WEBVTT`.
/// Each cue is a BlockGroup with its duration, written once every cue starting before it is
/// final, before the first media frame it does not follow. Text never holds media back: a cue
/// that becomes final after media past its start went out joins the open cluster, starting before
/// it, and is dropped with a warning once that is further back than a block timestamp reaches.
/// A malformed or unreadable text frame ends only its track, which keeps the cues it already wrote.
pub struct Export<S: Stream> {
	source: crate::Source,
	catalog: Option<S>,
	delay: crate::container::Delay,
	jitter: crate::jitter::Buffer<Key, Frame>,
	/// A released frame or cue waiting for the previous cluster to be returned, or a frame
	/// waiting for the cues that start before it.
	held: Option<Block>,
	fragment_duration: Option<Duration>,

	tracks: HashMap<Key, MkvTrack>,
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
	/// The timestamp of the latest cluster opened, which a late cue's cluster never precedes.
	cluster_start: Option<u64>,
}

/// What goes into a cluster next.
enum Block {
	/// A media frame the jitter buffer released, for the track under the key.
	Frame(Key, Frame),
	/// A final text cue of the track under the key.
	Cue(Key, Cue),
}

/// A track's place in the export: the kind and name of the rendition the header declared it for.
/// The kind tells apart renditions of different kinds sharing a name, such as English audio and
/// English captions.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Key {
	kind: TrackKind,
	name: String,
}

impl Key {
	fn new(kind: TrackKind, name: &str) -> Self {
		Self {
			kind,
			name: name.to_string(),
		}
	}
}

/// A text track's cues on their way to the clusters.
struct Cues {
	format: TextFormat,
	decoder: Decoder,
	/// Cues decoded but not yet written, in start order.
	queue: std::collections::VecDeque<Cue>,
	/// What `queue` holds, which stops reading the source once it reaches [`crate::jitter::MAX_BYTES`].
	bytes: usize,
	/// The latest frame timestamp read, which a moved rendition's new source resumes past.
	playhead: Option<moq_net::Timestamp>,
}

impl Cues {
	fn new(format: &TextFormat) -> Result<Self> {
		Ok(Self {
			format: format.clone(),
			decoder: Decoder::new(format)?,
			queue: Default::default(),
			bytes: 0,
			playhead: None,
		})
	}

	/// Queue cues in start order.
	fn queue(&mut self, cues: impl IntoIterator<Item = Cue>) {
		for cue in cues {
			self.bytes += cue_bytes(&cue);
			let at = self.queue.partition_point(|queued| queued.start <= cue.start);
			self.queue.insert(at, cue);
		}
	}

	/// The first queued cue, once nothing earlier can still arrive: the source `ended`, or a later
	/// frame settled it.
	fn first(&self, ended: bool) -> Option<&Cue> {
		let first = self.queue.front()?;
		let settled = ended || self.decoder.ready(first.start);
		settled.then_some(first)
	}

	fn pop(&mut self) -> Option<Cue> {
		let cue = self.queue.pop_front()?;
		self.bytes -= cue_bytes(&cue);
		Some(cue)
	}
}

fn cue_bytes(cue: &Cue) -> usize {
	cue.text.len() + cue.id.len() + cue.settings.len() + std::mem::size_of::<Cue>()
}

struct MkvTrack {
	/// The inferred decode clock of a rendition that declares no `reorder`.
	clock: DecodeClock<crate::jitter::Arrival<Frame>>,
	/// The current group's clock, when its rendition declared `reorder` at the group's start.
	declared: Option<crate::container::declared::DeclaredClock<crate::jitter::Arrival<Frame>>>,
	config: Option<VideoConfig>,
	restart: u64,
	reorder: Option<(u64, u64)>,
	source: ExportSource,
	pending: Option<crate::jitter::Arrival<Frame>>,
	// When the source was subscribed: nothing it delivers reached the export before then.
	subscribed: kio::clock::Instant,
	// The latest arrival read from the source, which settles the frames held for their DTS.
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
	/// A text track's cues.
	cues: Option<Cues>,
}

/// Whether a track still reads its source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
	Live,
	/// The track ended, cleanly or as a sibling identity went.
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
			cues: None,
		}
	}

	/// A text track numbered `track_number` reading rendition `name` in `format` from `source`.
	fn text(name: &str, source: ExportSource, format: &TextFormat, track_number: u64) -> Result<Self> {
		let mut track = Self::new(name, source, TrackKind::Text, None, track_number);
		track.cues = Some(Cues::new(format)?);
		Ok(track)
	}

	/// Read `source`, the track the catalog moved this rendition to, after releasing the
	/// frames the old one left held for their DTS.
	fn rebind(
		&mut self,
		key: &Key,
		source: ExportSource,
		jitter: &mut crate::jitter::Buffer<Key, Frame>,
	) -> Result<()> {
		self.release(key, jitter, true)?;
		self.clock = Default::default();
		self.declared = None;
		self.reorder = None;
		self.source = source.continuing(&self.source);
		self.read = Read::Live;
		self.subscribed = kio::clock::now();
		self.moved = true;
		Ok(())
	}

	/// Read a text track's source into its cues until it would block, ends, or holds its fill.
	/// Returns the error it was lost to, which the caller ends it on as [`Export::survive`] says.
	fn read_cues(
		&mut self,
		catalog: Option<&Catalog>,
		name: &str,
		waiter: &kio::Waiter,
	) -> Result<Option<crate::Error>> {
		if self.read != Read::Live {
			return Ok(None);
		}
		if self.moved
			&& let Some(catalog) = catalog
		{
			self.moved = false;
			// A subtitle track its header entry no longer describes (a new format, label, or
			// language, or none at all) ends alone: captions never cost the media.
			let changed = match self.track_entry(catalog, &self.rendition) {
				Ok(entry) if Some(&entry) == self.entry.as_ref() => None,
				Ok(_) => Some(Error::TrackChanged(name.to_string()).into()),
				Err(err) => Some(err),
			};
			if let Some(err) = changed {
				self.read = Read::Lost;
				self.source.stop();
				return Ok(Some(err));
			}
		}
		let Some(cues) = self.cues.as_mut() else {
			return Ok(None);
		};
		while self.read == Read::Live && cues.bytes < crate::jitter::MAX_BYTES {
			// Any failure reading captions ends only their track, like a malformed text frame.
			let event = match self.source.poll_event(waiter) {
				Poll::Ready(Err(err)) => {
					self.read = Read::Lost;
					if !self.source.lost() {
						self.source.stop();
					}
					return Ok(Some(err));
				}
				Poll::Ready(Ok(event)) => Poll::Ready(event),
				Poll::Pending => Poll::Pending,
			};
			match event {
				Poll::Ready(Some(Event::Frame { frame, .. })) => {
					// A moved rendition's new source starts where the previous one left off.
					if cues.playhead.is_some_and(|playhead| frame.timestamp < playhead) {
						continue;
					}
					cues.playhead = Some(frame.timestamp);
					let decoded = match cues.decoder.decode(&frame) {
						Ok(decoded) => decoded,
						// A malformed text frame ends only its track, as in fMP4: captions are
						// never worth the recording's video and audio.
						Err(err) => {
							self.read = Read::Lost;
							self.source.stop();
							return Ok(Some(err.into()));
						}
					};
					cues.queue(decoded);
				}
				Poll::Ready(Some(Event::FrameEnd { end, .. })) => {
					let cue = cues.decoder.end(end);
					cues.queue(cue);
				}
				Poll::Ready(Some(Event::GroupEnd | Event::Cut { .. })) => cues.decoder.group_end(),
				Poll::Ready(None) => self.read = Read::Finished,
				Poll::Pending => break,
			}
		}
		Ok(None)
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
				build_video_track_entry(self.track_number, &config, self.source.description())
			}
			TrackKind::Audio => {
				let config = catalog
					.audio
					.renditions
					.get(name)
					.ok_or_else(|| Error::MissingAudioTrack(name.to_string()))?;
				build_audio_track_entry(self.track_number, config)
			}
			TrackKind::Text => {
				let config = catalog.text.renditions.get(name).ok_or(Error::MissingTrack)?;
				Ok(build_text_track_entry(self.track_number, config))
			}
		}
	}

	/// Start a group: release the last one's frames, then clock this one at the depth its
	/// rendition declares now, or on the inferred clock when it declares none.
	fn start_group(&mut self, key: &Key, jitter: &mut crate::jitter::Buffer<Key, Frame>) -> Result<()> {
		let depth = match &self.config {
			Some(config) => crate::container::declared::depth(config)?,
			None => None,
		};
		// The inferred clock spans groups, so it is only flushed when a declaration replaces it.
		if self.declared.is_some() || depth.is_some() {
			self.release(key, jitter, true)?;
		}
		self.declared = depth.map(crate::container::declared::DeclaredClock::new);
		Ok(())
	}

	/// Hold a video frame on its clock, then release what it settles.
	fn push(
		&mut self,
		key: &Key,
		arrival: crate::jitter::Arrival<Frame>,
		jitter: &mut crate::jitter::Buffer<Key, Frame>,
	) -> Result<()> {
		let pts = (arrival.item.timestamp.as_nanos()? * 90_000 / 1_000_000_000) as u64;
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
		self.release(key, jitter, false)
	}

	fn release(&mut self, key: &Key, jitter: &mut crate::jitter::Buffer<Key, Frame>, flush: bool) -> Result<()> {
		if let Some(clock) = &mut self.declared {
			while let Some((mut arrival, dts, pts)) = clock.pop(flush)? {
				// A tie the clock moved presents on the tick it moved to.
				if (arrival.item.timestamp.as_nanos()? * 90_000 / 1_000_000_000) as u64 != pts {
					arrival.item.timestamp = moq_net::Timestamp::from_scale(pts, 90_000)?;
				}
				if self.read == Read::Live && !flush {
					arrival.arrived = arrival.arrived.max(self.latest);
				}
				arrival.decode = crate::jitter::Decode::from_ticks(dts);
				jitter.push(key.clone(), arrival)?;
			}
		}
		let Some(config) = &self.config else { return Ok(()) };
		let (floor, lookahead) = *self.reorder.get_or_insert_with(|| {
			let declared = self.source.description().and_then(|description| match config.codec {
				VideoCodec::H264(_) => {
					crate::codec::h264::sps_reorder(crate::codec::h264::Avcc::parse(description).ok()?.sps.first()?)
				}
				VideoCodec::H265(_) => crate::codec::h265::sps_reorder(
					crate::codec::h265::base_sps(&crate::codec::h265::Hvcc::parse(description).ok()?.sps).ok()??,
				),
				_ => None,
			});
			let (floor, lookahead) = declared.map_or((0, 0), |reorder| reorder.timing(config.framerate));
			let limit = crate::container::decode::MAX_REORDER;
			let lookahead = lookahead
				.max(
					config
						.jitter
						.map_or(0, |jitter| (jitter.as_nanos() * 90_000 / 1_000_000_000) as u64),
				)
				.min(limit);
			(floor.min(limit), lookahead)
		});
		loop {
			let settle = match flush {
				true => Settle::All,
				false => self
					.clock
					.settle(lookahead, self.latest, jitter.delay(), crate::jitter::MAX_BYTES),
			};
			let Some((mut arrival, dts)) = self.clock.pop(lookahead, floor, settle) else {
				break;
			};
			if !self.finished() && !flush {
				arrival.arrived = arrival.arrived.max(self.latest);
			}
			arrival.decode = moq_net::Timestamp::from_scale(dts, 90_000)?.try_into()?;
			jitter.push(key.clone(), arrival)?;
		}
		Ok(())
	}
}

/// Whether the header can declare `track`: its codec config, and a video track's geometry, are
/// known.
fn declarable(catalog: &Catalog, track: &MkvTrack) -> bool {
	track.source.header_ready()
		&& (track.kind != TrackKind::Video
			|| catalog
				.video
				.renditions
				.get(&track.rendition)
				.is_none_or(|config| track.source.video_geometry_ready(config)))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum TrackKind {
	Video,
	Audio,
	Text,
}

struct ClusterBuilder {
	/// Cluster.Timestamp in ticks (ms).
	start_ticks: u64,
	body: BytesMut,
	/// Whether the cluster has at least one video frame appended. Audio-only
	/// content shouldn't trigger a GOP-boundary rollover on the first video
	/// keyframe (audio that arrived ahead of the keyframe gets folded into
	/// this cluster instead of a stale one).
	has_video: bool,
}

impl ClusterBuilder {
	fn new(start_ticks: u64) -> Self {
		let mut body = BytesMut::with_capacity(64 * 1024);
		// Cluster.Timestamp (id = 0xE7).
		write_tag_id(&mut body, ID_TIMESTAMP as u32);
		let ts_bytes = encode_uint(start_ticks);
		write_vint(&mut body, ts_bytes.len() as u64);
		body.extend_from_slice(&ts_bytes);
		Self {
			start_ticks,
			body,
			has_video: false,
		}
	}

	fn append(
		&mut self,
		track_number: u64,
		frame_ticks: u64,
		keyframe: bool,
		payload: &[u8],
		is_video: bool,
	) -> Result<()> {
		let rel = self.relative(frame_ticks)?;
		let sb_body = encode_simple_block_body(track_number, rel, keyframe, payload);
		write_element(&mut self.body, ID_SIMPLEBLOCK as u32, &sb_body);
		if is_video {
			self.has_video = true;
		}
		Ok(())
	}

	/// Append a BlockGroup: a Block with its duration, and a BlockAdditional with BlockAddID 1
	/// when `additional` is set.
	fn append_group(
		&mut self,
		track_number: u64,
		ticks: u64,
		duration: u64,
		payload: &[u8],
		additional: Option<&[u8]>,
	) -> Result<()> {
		let rel = self.relative(ticks)?;
		let mut group = BytesMut::with_capacity(payload.len() + 32);
		// A Block is laid out as a SimpleBlock is, its flags carrying neither keyframe nor lacing.
		write_element(
			&mut group,
			ID_BLOCK,
			&encode_simple_block_body(track_number, rel, false, payload),
		);
		write_element(&mut group, ID_BLOCKDURATION, &encode_uint(duration));
		if let Some(additional) = additional {
			let mut more = BytesMut::with_capacity(additional.len() + 8);
			write_element(&mut more, ID_BLOCKADDID, &encode_uint(1));
			write_element(&mut more, ID_BLOCKADDITIONAL, additional);
			let mut additions = BytesMut::with_capacity(more.len() + 4);
			write_element(&mut additions, ID_BLOCKMORE, &more);
			write_element(&mut group, ID_BLOCKADDITIONS, &additions);
		}
		write_element(&mut self.body, ID_BLOCKGROUP, &group);
		Ok(())
	}

	/// A block's timestamp relative to the cluster's.
	fn relative(&self, ticks: u64) -> Result<i16> {
		let rel = (ticks as i64)
			.checked_sub(self.start_ticks as i64)
			.ok_or(Error::ClusterUnderflow)?;
		Ok(rel.try_into().map_err(|_| Error::BlockTimestampOverflow)?)
	}

	/// Returns true if a frame at the given timestamp can still fit in this cluster
	/// without overflowing the i16 block-relative-timestamp field.
	fn fits(&self, frame_ticks: u64) -> bool {
		self.relative(frame_ticks).is_ok()
	}

	/// Build the full Cluster element bytes.
	fn finish(self) -> Bytes {
		let mut out = BytesMut::with_capacity(self.body.len() + 16);
		write_tag_id(&mut out, ID_CLUSTER);
		write_vint(&mut out, self.body.len() as u64);
		out.extend_from_slice(&self.body);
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
			cluster_start: None,
		}
	}

	/// Set how far behind the live edge the export plays.
	///
	/// [`Delay::min`](crate::container::Delay::min) releases each frame that long after its decode
	/// time, dropping frames that arrive later, and is where each per-track source starts. A source
	/// whose clock runs further off ours than the output's may follow fails the export once it has
	/// used half of it. [`Delay::max`](crate::container::Delay::max) is how late a source's group may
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
			let block = match self.held.take() {
				Some(held) => held,
				None => match self.jitter.poll_next(waiter) {
					Poll::Ready(ready) => Block::Frame(ready.track, ready.item),
					Poll::Pending if std::mem::take(&mut released) => {
						self.fill(waiter)?;
						continue;
					}
					// With no media left to come, a final cue waits for nothing.
					Poll::Pending if self.jitter.is_empty() && self.media_finished() => match self.next_cue(None)? {
						Some(cue) => cue,
						None => break,
					},
					Poll::Pending => break,
				},
			};
			// The final cues starting before a frame go before it.
			let block = match block {
				Block::Frame(key, frame) => match self.next_cue(Some(ticks(&frame)?))? {
					Some(cue) => {
						self.held = Some(Block::Frame(key, frame));
						cue
					}
					None => Block::Frame(key, frame),
				},
				cue => cue,
			};
			released = true;
			let chunk = match block {
				Block::Frame(key, frame) => self.feed_frame(&key, frame)?,
				Block::Cue(key, cue) => self.feed_cue(key, cue)?,
			};
			if let Some(chunk) = chunk {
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
		for (key, track) in &mut self.tracks {
			if track.kind == TrackKind::Text {
				// Cues go out only after the header, so nothing is read for them before it.
				if self.header_emitted
					&& let Some(err) = track.read_cues(self.catalog_snapshot.as_ref(), &key.name, waiter)?
				{
					lost.push((key.clone(), err));
				}
				continue;
			}
			loop {
				if self.header_emitted && self.jitter.full(key, waiter) {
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
							lost.push((key.clone(), err));
							break;
						}
						event => event?,
					};
					let (frame, arrived) = match event {
						Poll::Ready(Some(Event::Frame { frame, arrived })) => (frame, arrived.max(track.subscribed)),
						// A group that ended or was cut short holds frames no later one can precede.
						Poll::Ready(Some(Event::GroupEnd | Event::Cut { .. })) => {
							if track.declared.is_some() {
								track.release(key, &mut self.jitter, true)?;
							}
							continue;
						}
						Poll::Ready(Some(Event::FrameEnd { .. })) => continue,
						Poll::Ready(None) => {
							track.read = Read::Finished;
							break;
						}
						Poll::Pending => break,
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
						if Some(track.track_entry(catalog, &track.rendition)?) != track.entry {
							return Err(Error::TrackChanged(key.name.clone()).into());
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
						bytes: frame.payload.len() + key.name.len(),
						item: frame,
					}
				};
				if !self.header_emitted {
					track.pending = Some(arrival);
					break;
				}
				let video = track.kind == TrackKind::Video;
				if video && arrival.restart != track.restart {
					track.release(key, &mut self.jitter, true)?;
					track.clock = Default::default();
					track.declared = None;
					track.restart = arrival.restart;
				}
				if video && arrival.item.keyframe {
					track.start_group(key, &mut self.jitter)?;
				}
				// A declared depth is checked even when nothing is scheduled by decode time.
				if video && (track.declared.is_some() || !self.delay.min.unwrap_or_default().is_zero()) {
					track.push(key, arrival, &mut self.jitter)?;
				} else {
					self.jitter.push(key.clone(), arrival)?;
				}
			}
			if track.finished() {
				track.release(key, &mut self.jitter, true)?;
			}
		}
		let mut continued = false;
		for (key, err) in lost {
			continued |= self.survive(&key, err)?;
		}
		// A track that ended may have been the last a spare could continue. A continued track's
		// new source is read now, since nothing else would wake the export for it.
		if self.settle_spares()? || continued {
			return self.fill(waiter);
		}
		Ok(())
	}

	/// Whether the export outlives the failure of the track under `key`, which [`Self::fill`] ended.
	///
	/// A spare of its kind continues it at once. Otherwise, while another track still reads,
	/// only that rendition ends: a publisher that loses a source, such as a microphone, may
	/// list a replacement, which continues it then. With no media left reading, a media failure is
	/// the export's; a subtitle track's is only in an export without media. Returns whether a
	/// spare continued a track.
	fn survive(&mut self, key: &Key, err: crate::Error) -> Result<bool> {
		let continued = self.settle_spares()?;
		// Captions never cost the media, even the last cluster as it ends, nor carry the export
		// alone once the media fails: a text track's failure fails only an export without media,
		// and a media track's once no media still reads.
		let media = |track: &&MkvTrack| track.kind != TrackKind::Text;
		let fatal = match key.kind {
			TrackKind::Text => {
				!self.tracks.values().any(|track| media(&track)) && self.tracks.values().all(MkvTrack::finished)
			}
			TrackKind::Video | TrackKind::Audio => self.tracks.values().filter(media).all(MkvTrack::finished),
		};
		if fatal {
			return Err(err);
		}
		if self.tracks.get(key).is_some_and(|track| track.read == Read::Lost) {
			tracing::warn!(track = %key.name, %err, "rendition failed; the export keeps its other media");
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
				TrackKind::Text => unreachable!("spares are video or audio"),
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
		// Unlike media, a text rendition no exporter can read is ignored: captions never fail the export.
		catalog
			.text
			.renditions
			.retain(|name, config| crate::catalog::hang::supported_text(name, &config.container));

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
				let tracked = |track: &MkvTrack| track.kind != TrackKind::Text && track.rendition == *name;
				if self.replaced.contains(name) || self.tracks.values().any(tracked) {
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
				if let Some((key, track)) = self.tracks.iter_mut().find(|(_, track)| {
					track.kind == TrackKind::Audio && track.rendition == *name && track.read != Read::Omitted
				}) && !track.source.reads(&self.source, name, config)
					&& let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)?
				{
					track.rebind(key, source, &mut self.jitter)?;
				}
			}
			for (name, config) in &catalog.video.renditions {
				if let Some((key, track)) = self.tracks.iter_mut().find(|(_, track)| {
					track.kind == TrackKind::Video && track.rendition == *name && track.read != Read::Omitted
				}) {
					if !track.source.reads(&self.source, name, config)
						&& let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)?
					{
						track.rebind(key, source, &mut self.jitter)?;
					}
					if track
						.config
						.as_ref()
						.is_some_and(|old| old.jitter != config.jitter || old.framerate != config.framerate)
					{
						track.reorder = None;
					}
					track.config = Some(config.clone());
				}
			}
			for (name, config) in &catalog.text.renditions {
				if let Some((key, track)) = self
					.tracks
					.iter_mut()
					.find(|(_, track)| track.kind == TrackKind::Text && track.rendition == *name)
					&& Decoder::supports(&config.format)
					&& !track.source.reads(&self.source, name, config)
					&& let Some(source) = ExportSource::for_text(&self.source, name, config, self.delay)?
				{
					track.rebind(key, source, &mut self.jitter)?;
					if let Some(cues) = track.cues.as_mut()
						&& cues.format != config.format
					{
						cues.decoder = Decoder::new(&config.format)?;
						cues.format = config.format.clone();
					}
				}
			}
			self.catalog_snapshot = Some(catalog);
			return self.settle_spares().map(|_| ());
		}

		// Nothing went out yet, so a rendition that left the catalog is dropped, and one the
		// catalog moved to another track starts over.
		self.tracks.retain(|key, track| {
			let name = &key.name;
			match key.kind {
				TrackKind::Video => (catalog.video.renditions.get(name))
					.is_some_and(|config| track.source.reads(&self.source, name, config)),
				TrackKind::Audio => (catalog.audio.renditions.get(name))
					.is_some_and(|config| track.source.reads(&self.source, name, config)),
				TrackKind::Text => catalog.text.renditions.get(name).is_some_and(|config| {
					track.cues.as_ref().is_some_and(|cues| cues.format == config.format)
						&& track.source.reads(&self.source, name, config)
				}),
			}
		});
		let mut next_track_number: u64 = self.tracks.values().map(|t| t.track_number).max().unwrap_or(0) + 1;

		for (name, config) in catalog.video.renditions.iter() {
			let key = Key::new(TrackKind::Video, name);
			if self.tracks.contains_key(&key) {
				continue;
			}
			let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track = MkvTrack::new(name, source, TrackKind::Video, Some(config.clone()), next_track_number);
			self.tracks.insert(key, track);
			next_track_number += 1;
		}

		for (name, config) in catalog.audio.renditions.iter() {
			let key = Key::new(TrackKind::Audio, name);
			if self.tracks.contains_key(&key) {
				continue;
			}
			let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track = MkvTrack::new(name, source, TrackKind::Audio, None, next_track_number);
			self.tracks.insert(key, track);
			next_track_number += 1;
		}

		for (name, config) in catalog.text.renditions.iter() {
			let key = Key::new(TrackKind::Text, name);
			if !Decoder::supports(&config.format) || self.tracks.contains_key(&key) {
				continue;
			}
			let Some(source) = ExportSource::for_text(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track = MkvTrack::text(name, source, &config.format, next_track_number)?;
			self.tracks.insert(key, track);
			next_track_number += 1;
		}

		// Tracks change only before the header, so the clock waits on this set from here on. Text
		// never goes through it: sparse, it would hold every acquisition for its longest.
		self.jitter.expect(
			self.tracks
				.iter()
				.filter(|(_, track)| track.kind != TrackKind::Text)
				.map(|(key, _)| key.clone()),
		);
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
		self.tracks.values().any(|track| declarable(catalog, track))
			&& self
				.tracks
				.values()
				.all(|track| track.finished() || declarable(catalog, track))
			&& catalog
				.video
				.renditions
				.keys()
				.all(|name| self.tracks.contains_key(&Key::new(TrackKind::Video, name)))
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
				.all(|c| matches!(c.codec, AudioCodec::Opus))
			// WebM spells WebVTT `D_WEBVTT/*`, and has no SubRip.
			&& self.tracks.values().all(|track| track.kind != TrackKind::Text);
		let doc_type = if webm_only { "webm" } else { "matroska" };

		let mut entries: Vec<MatroskaSpec> = Vec::new();
		let video = catalog.video.renditions.keys().map(|name| (name, TrackKind::Video));
		let audio = catalog.audio.renditions.keys().map(|name| (name, TrackKind::Audio));
		// Only the renditions whose cues the export reads have a text track.
		let text: Vec<_> = catalog
			.text
			.renditions
			.keys()
			.filter(|name| self.tracks.contains_key(&Key::new(TrackKind::Text, name)))
			.map(|name| (name, TrackKind::Text))
			.collect();
		for (name, kind) in video.chain(audio).chain(text) {
			let key = Key::new(kind, name);
			if let Some(track) = self.tracks.get_mut(&key)
				&& track.finished()
				&& !declarable(catalog, track)
			{
				track.read = Read::Omitted;
				continue;
			}
			let track = self.tracks.get_mut(&key).ok_or_else(|| match kind {
				TrackKind::Video => Error::MissingVideoTrack(name.clone()),
				TrackKind::Audio => Error::MissingAudioTrack(name.clone()),
				TrackKind::Text => Error::MissingTrack,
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

	/// Whether every media track has stopped reading, so no frame can come that a cue should wait
	/// for. Vacuously so for an export of text alone.
	fn media_finished(&self) -> bool {
		self.tracks
			.values()
			.all(|track| track.kind == TrackKind::Text || track.finished())
	}

	/// Take the earliest final cue of any text track, when it starts no later than `before`.
	fn next_cue(&mut self, before: Option<u64>) -> Result<Option<Block>> {
		let earliest = self
			.tracks
			.iter()
			.filter_map(|(key, track)| {
				let cue = track.cues.as_ref()?.first(track.finished())?;
				Some((cue.start, track.track_number, key))
			})
			.min_by(|a, b| {
				a.0.partial_cmp(&b.0)
					.unwrap_or(std::cmp::Ordering::Equal)
					.then(a.1.cmp(&b.1))
			});
		let Some((start, _, key)) = earliest else {
			return Ok(None);
		};
		if let Some(before) = before
			&& start.as_millis()? > u128::from(before)
		{
			return Ok(None);
		}
		let key = key.clone();
		let cue = self.tracks.get_mut(&key).and_then(|track| track.cues.as_mut()?.pop());
		Ok(cue.map(|cue| Block::Cue(key, cue)))
	}

	/// Open a cluster at `ticks`, returning the one it closes.
	fn open_cluster(&mut self, ticks: u64) -> Option<Bytes> {
		self.cluster_start = Some(ticks);
		self.cluster
			.replace(ClusterBuilder::new(ticks))
			.map(ClusterBuilder::finish)
	}

	/// Write a cue as a BlockGroup, rolling the cluster over as [`Self::feed_frame`] does but never
	/// for a GOP. A cue that starts before the open cluster joins it, or is dropped when its block
	/// timestamp can't reach back that far.
	fn feed_cue(&mut self, key: Key, cue: Cue) -> Result<Option<Bytes>> {
		let track = self.tracks.get(&key).ok_or(Error::MissingTrack)?;
		let track_number = track.track_number;
		let format = &track.cues.as_ref().ok_or(Error::MissingTrack)?.format;
		let (payload, additional) = match cue_block(format, &cue) {
			Ok(block) => block,
			Err(err) => {
				tracing::warn!(track = %track.rendition, %err, "dropping a cue Matroska can't carry");
				return Ok(None);
			}
		};
		let start = u64::try_from(cue.start.as_micros()? / 1000).map_err(|_| Error::TimestampU64)?;
		let end = u64::try_from(cue.end.as_micros()?.div_ceil(1000)).map_err(|_| Error::TimestampU64)?;
		let duration = end.saturating_sub(start).max(1);

		let zero = self.fragment_duration == Some(Duration::ZERO);
		let roll_over = match &self.cluster {
			None => true,
			// A zero cap closes a cluster a reconfiguration left open with the cue in it, so a
			// frame parked behind the cue keeps its place.
			Some(_) if zero => false,
			Some(cluster) => {
				start >= cluster.start_ticks
					&& (!cluster.fits(start)
						|| self
							.fragment_duration
							.is_some_and(|d| start.saturating_sub(cluster.start_ticks) >= d.as_millis() as u64))
			}
		};
		// A new cluster never starts before the last, so a late cue reaches back from it.
		let base = match (&self.cluster, roll_over) {
			(Some(cluster), false) => cluster.start_ticks,
			_ => start.max(self.cluster_start.unwrap_or_default()),
		};
		if i16::try_from(start as i64 - base as i64).is_err() {
			tracing::warn!(
				track = %track.rendition,
				late_ms = base - start,
				"dropping a cue that became final after the media past it was written"
			);
			return Ok(None);
		}
		let emit = if roll_over { self.open_cluster(base) } else { None };
		let cluster = self.cluster.as_mut().expect("a cluster was opened");
		cluster.append_group(
			track_number,
			start,
			duration,
			payload.as_bytes(),
			additional.as_ref().map(String::as_bytes),
		)?;
		if zero {
			return Ok(self.cluster.take().map(ClusterBuilder::finish));
		}
		Ok(emit)
	}

	/// Route an already-transformed frame through the cluster builder. Returns
	/// a chunk if the cluster rolled over (the returned chunk is the
	/// *previous* cluster; the new frame becomes the first block of a new
	/// open cluster).
	fn feed_frame(&mut self, key: &Key, frame: Frame) -> Result<Option<Bytes>> {
		let track = self.tracks.get_mut(key).ok_or(Error::MissingTrack)?;
		let track_number = track.track_number;
		let is_video = track.kind == TrackKind::Video;
		let keyframe = frame.keyframe;

		let frame_ticks = ticks(&frame)?;

		// A zero cap means one cluster per frame. Emit immediately instead of
		// holding the frame until its successor rolls the cluster.
		if self.fragment_duration == Some(Duration::ZERO) {
			// A reconfiguration can leave a cluster open. Roll it out first and
			// retry this frame on the next poll.
			if let Some(open) = self.cluster.take() {
				self.held = Some(Block::Frame(key.clone(), frame));
				return Ok(Some(open.finish()));
			}
			self.cluster_start = Some(frame_ticks);
			let mut cluster = ClusterBuilder::new(frame_ticks);
			cluster.append(track_number, frame_ticks, keyframe, &frame.payload, is_video)?;
			return Ok(Some(cluster.finish()));
		}

		let payload = &frame.payload;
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
			self.open_cluster(frame_ticks)
		} else {
			None
		};

		self.cluster
			.as_mut()
			.unwrap()
			.append(track_number, frame_ticks, keyframe, payload, is_video)?;

		Ok(emit)
	}
}

/// A frame's timestamp in MKV's wire scale, ms (TIMESTAMP_SCALE_NS = 1_000_000), re-expressed
/// directly at MILLI rather than going through micros.
fn ticks(frame: &Frame) -> Result<u64> {
	Ok(frame
		.timestamp
		.as_millis()?
		.try_into()
		.map_err(|_| Error::TimestampU64)?)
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

fn build_video_track_entry(
	track_number: u64,
	config: &VideoConfig,
	description: Option<&Bytes>,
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
	if let Some(colour) = config.color.as_ref().and_then(matroska_colour) {
		video_children.push(colour);
	}

	let mut entry: Vec<MatroskaSpec> = vec![
		MatroskaSpec::TrackNumber(track_number),
		MatroskaSpec::TrackUID(track_number),
		MatroskaSpec::TrackType(1),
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
		MatroskaSpec::CodecID(codec_id.to_string()),
	];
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
	entry.push(MatroskaSpec::Language(
		crate::container::language::iso639_bibliographic(config.lang.as_deref()),
	));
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
const ID_CLUSTER: u32 = 0x1F43B675;
const ID_TIMESTAMP: u16 = 0xE7;
const ID_SIMPLEBLOCK: u16 = 0xA3;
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

/// Encode the body of a SimpleBlock element. The on-wire format is:
///   <track-number VINT> <timestamp i16 BE> <flags u8> <frame data>
fn encode_simple_block_body(track_number: u64, rel_ts: i16, keyframe: bool, payload: &[u8]) -> Bytes {
	let mut data = BytesMut::with_capacity(payload.len() + 11);
	write_vint(&mut data, track_number);
	data.put_i16(rel_ts);
	let mut flags: u8 = 0;
	if keyframe {
		flags |= 0x80;
	}
	data.put_u8(flags);
	data.extend_from_slice(payload);
	data.freeze()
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

/// Encode an unsigned integer as an EBML variable-length integer (VINT).
fn write_vint(buf: &mut BytesMut, value: u64) {
	let mut width = 1;
	while width < 8 && value >= (1u64 << (7 * width)) - 1 {
		width += 1;
	}
	let marker = 1u8 << (8 - width);
	let mut bytes = [0u8; 8];
	for i in 0..width {
		bytes[width - 1 - i] = (value >> (8 * i)) as u8;
	}
	bytes[0] |= marker;
	buf.extend_from_slice(&bytes[..width]);
}
