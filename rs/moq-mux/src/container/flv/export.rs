//! FLV muxer.
//!
//! [`Export`] reads a catalog stream and the broadcast it describes, and produces
//! a single FLV byte stream: the file header, the video/audio sequence headers,
//! then one tag per media frame interleaved by timestamp. Legacy H.264 + AAC + MP3
//! are muxed as the classic CodecID tags; HEVC, AV1, VP9, Opus, AC-3, and E-AC-3
//! are muxed as the enhanced-RTMP (E-RTMP) FourCC payloads. Frames flow through
//! [`ExportSource`], which normalizes H.264/H.265 to length-prefixed NALU plus a
//! resolved avcC/hvcC (parsing inline avc3/hev1 parameter sets when needed) and
//! hands the other codecs through unchanged.
//!
//! Narrow renditions with [`Stream::select`](crate::catalog::Stream::select)
//! before construction. By default FLV carries a single video and a single audio
//! stream, so only the best video rendition (see [`Video::ranked`](hang::catalog::Video::ranked))
//! and the best audio rendition (see [`Audio::ranked`](hang::catalog::Audio::ranked))
//! the stream yields are muxed and the rest are ignored. Each pick follows the
//! catalog until the stream header goes out, then stays, following that rendition to another
//! track when the catalog moves it (under a new sequence-header tag when its codec config
//! record changes; a move back in time fails the export). A pick whose track fails ends alone
//! while another track still reads, and continues on the best rendition of its kind and codec
//! that the catalog lists and no track reads, as a publisher that loses a microphone lists the
//! reopened one under a new name. A pick whose track ends cleanly continues only on a rendition
//! whose media starts after it, as a publisher whose decoder config changes ends one track and
//! starts the next; one of another codec fails the export. With
//! [`with_multitrack`](Export::with_multitrack) every rendition the stream yields
//! is muxed instead, each as an enhanced-RTMP multitrack track addressed by its own
//! track id (use this only for a player that advertised the `Multitrack` capability).

use std::collections::{BTreeMap, HashSet};
use std::task::Poll;

use super::Error;
use bytes::{BufMut, Bytes, BytesMut};
use hang::catalog::{AV1, AudioCodec, Catalog, Container, Reference, VideoCodec};

use super::{
	AAC_AUDIO_TAG_HEADER, AAC_RAW, AAC_SEQUENCE_HEADER, AUDIO_FORMAT_EX, AUDIO_PACKET_CODED_FRAMES,
	AUDIO_PACKET_MULTITRACK, AUDIO_PACKET_SEQUENCE_START, AVC_NALU, AVC_SEQUENCE_HEADER, FRAME_TYPE_INTER,
	FRAME_TYPE_KEY, MP3_AUDIO_TAG_HEADER, MULTITRACK_ONE_TRACK, TAG_AUDIO, TAG_HEADER_LEN, TAG_VIDEO, VIDEO_CODEC_AVC,
	VIDEO_EX_HEADER, VIDEO_PACKET_CODED_FRAMES, VIDEO_PACKET_MULTITRACK, VIDEO_PACKET_SEQUENCE_START,
};
use crate::catalog::Stream;
use crate::codec::video::Reorder;
use crate::container::consumer::Event;
use crate::container::declared::{DeclaredClock, Floor};
use crate::container::decode::{Bound, DecodeClock, MAX_REORDER_SPAN, Settle};
use crate::container::name::{Name, Names};
use crate::container::{ExportSource, Frame, merge};
use moq_net::stats::Bill;

/// How far behind the source an [auto delay](Export::with_auto_delay) runs past what the catalog
/// declares, for network variation and uneven polling.
const MARGIN: std::time::Duration = std::time::Duration::from_millis(500);

/// Before the header, unbind every track the catalog no longer lists (removed, or disabled) or
/// moved to another track, so the header declares only what the snapshot offers. A single-track
/// stream also follows the best rendition, so a snapshot that lacks it doesn't fix the pick.
/// Unbinding unsubscribes the track; nothing was emitted from it yet.
fn unbind<C: Reference>(
	tracks: &mut Vec<FlvTrack>,
	catalog: &BTreeMap<String, C>,
	best: Option<(&String, &C)>,
	multitrack: bool,
	source: &crate::Source,
) {
	if multitrack {
		tracks.retain(|track| {
			catalog
				.get(&*track.name)
				.is_some_and(|config| track.source.reads(source, &track.name, config))
		});
	} else if !tracks.first().zip(best).is_some_and(|(track, (name, config))| {
		name.as_str() == &*track.name && track.source.reads(source, name, config)
	}) {
		tracks.clear();
	}
	// Ids follow bind order, so close the gaps an unbind left.
	for (id, track) in tracks.iter_mut().enumerate() {
		track.track_id = id as u8;
	}
}

/// Which FLV payload shape a bound track is muxed as: a legacy CodecID
/// (`Avc`/`Aac`) or an enhanced-RTMP FourCC codec.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
	Avc,
	Hevc,
	Av1,
	Vp9,
	Aac,
	Mp3,
	Opus,
	Ac3,
	Eac3,
}

impl Flavor {
	/// The enhanced-RTMP FourCC for this codec, or `None` for the legacy
	/// (CodecID-signaled) AVC, AAC, and MP3 shapes.
	fn fourcc(self) -> Option<[u8; 4]> {
		match self {
			Flavor::Hevc => Some(*b"hvc1"),
			Flavor::Av1 => Some(*b"av01"),
			Flavor::Vp9 => Some(*b"vp09"),
			Flavor::Opus => Some(*b"Opus"),
			Flavor::Ac3 => Some(*b"ac-3"),
			Flavor::Eac3 => Some(*b"ec-3"),
			Flavor::Avc | Flavor::Aac | Flavor::Mp3 => None,
		}
	}

	/// The enhanced-RTMP FourCC to use in multitrack framing, where every codec
	/// (including the ones with a legacy CodecID) is identified by FourCC.
	fn multitrack_fourcc(self) -> [u8; 4] {
		match self {
			Flavor::Avc => *b"avc1",
			Flavor::Aac => *b"mp4a",
			Flavor::Mp3 => *b".mp3",
			// The rest share their single-track FourCC.
			_ => self.fourcc().expect("enhanced flavor has a FourCC"),
		}
	}

	fn is_video(self) -> bool {
		matches!(self, Flavor::Avc | Flavor::Hevc | Flavor::Av1 | Flavor::Vp9)
	}

	fn has_composition_time(self) -> bool {
		matches!(self, Flavor::Avc | Flavor::Hevc)
	}

	/// True if the codec carries an out-of-band config record (emitted as a
	/// sequence-header tag). VP9 / MP3 / AC-3 / E-AC-3 carry their config in band.
	fn has_sequence_header(self) -> bool {
		matches!(
			self,
			Flavor::Avc | Flavor::Hevc | Flavor::Av1 | Flavor::Aac | Flavor::Opus
		)
	}
}

/// Produce an FLV byte stream from a broadcast, following a catalog stream.
///
/// Use [`poll_next`](Self::poll_next) to pull byte chunks. The first chunk is the FLV file
/// header followed by the AVC/AAC sequence headers; each subsequent chunk is the
/// tag for one media frame. Returns `None` when the broadcast ends. Narrow the
/// renditions first with [`Stream::select`](crate::catalog::Stream::select).
///
/// ## Annex-B sources
///
/// Annex-B H.264 (an empty `description`, whatever the codec string) is accepted: an
/// [`Avc1`](crate::codec::h264::Avc1) transform caches the inline SPS/PPS, builds
/// the avcC for the sequence-header tag, and length-prefixes each sample. The
/// header is deferred until that codec config is available (typically the first
/// keyframe). Only Legacy and LOC container tracks (raw codec payloads) are
/// supported; CMAF tracks are rejected.
pub struct Export<S: Stream> {
	source: crate::Source,
	catalog: Option<S>,
	delay: crate::container::Delay,
	/// The catalog sizes [`Self::delay`] until the header goes out.
	auto: bool,
	/// Frames as tags, encoded only once released.
	jitter: crate::jitter::Buffer<(u8, usize), Tag>,
	/// Emit every rendition as an enhanced-RTMP multitrack track, rather than only
	/// the best video and audio rendition.
	multitrack: bool,

	names: Names,
	video: Vec<FlvTrack>,
	audio: Vec<FlvTrack>,

	/// True once the file header and sequence headers have been emitted.
	header_emitted: bool,
	/// The latest catalog, where a track that ended after the header finds a rendition to
	/// continue on.
	listed: Catalog,
	disabled: crate::container::auto::Disabled<Name>,
	/// Renditions a track left after theirs ended, never picked again while still listed.
	replaced: HashSet<Name>,
	/// Milliseconds added to every tag's timestamps, so the decode times a declared reorder
	/// depth puts before a group's earliest presentation still fit FLV's unsigned clock.
	shift: u32,
	/// Warns while the video is rotated.
	rotation: crate::container::rotation::Unsupported,
}

/// A frame waiting to go out as a tag.
struct Tag {
	frame: Frame,
	/// The tag timestamp, the authored DTS for a codec with composition time.
	timestamp: u32,
	/// The presentation time on the tag clock.
	presentation: u32,
	/// The codec config record the frame was read under, which a sequence-header tag must
	/// have announced before it.
	record: Option<Bytes>,
	/// Counts its payload once it goes out.
	bill: Bill,
}

/// A frame read, with the config record it was read under and the bill of
/// the source it was read from.
type Held = (crate::jitter::Arrival<Frame>, Option<Bytes>, Bill);

/// A subscribed rendition feeding the muxer.
struct FlvTrack {
	name: Name,
	/// The enhanced-RTMP track id, assigned by bind order within its kind. Only
	/// used when muxing multitrack; a single-track FLV stream carries no id.
	track_id: u8,
	source: ExportSource,
	/// A frame read before the header went out, with the bill of the source it was read from.
	pending: Option<(crate::jitter::Arrival<Frame>, Bill)>,
	/// When the source was last empty, before which no frame it holds can have landed.
	empty: kio::clock::Instant,
	read: Read,
	/// The FLV payload shape (legacy CodecID vs enhanced FourCC) to mux this
	/// track as, fixed from its catalog codec when it's bound.
	flavor: Flavor,
	/// A codec config record synthesized at bind time for the sequence-header
	/// tag, used when the catalog (and thus [`ExportSource::description`]) carries
	/// none. Only AV1 needs this today (its av1C is optional in the catalog).
	fallback_description: Option<Bytes>,
	/// The video rendition's catalog entry as last listed.
	config: Option<hang::catalog::VideoConfig>,
	/// The current group's clock, when its rendition declared `reorder` at the group's start,
	/// holding each frame with the config record it was read under and its source's bill.
	declared: Option<DeclaredClock<Held>>,
	/// Clocks the frames of video that declares no `reorder`, across groups, until one that does.
	clock: DecodeClock<Held>,
	/// How [`Self::clock`] bounds the reordering, read at each keyframe.
	bound: Bound,
	/// The source's count of timeline restarts when [`Self::clock`] last started over.
	restart: u64,
	/// The latest arrival read, or when the clock's timer found its longest-held frame overdue.
	latest: kio::clock::Instant,
	/// How long the frames its clock holds keep back a merge.
	grace: merge::Grace,
	/// Last authored video DTS, in FLV milliseconds.
	last_dts: Option<u32>,
	/// The config record the last sequence-header tag announced.
	announced: Option<Bytes>,
	/// Listed renditions whose trial failed: they ran alongside this track or had no more media.
	alongside: HashSet<Name>,
}

/// A rendition a cleanly ended track may continue on, held apart from the track until its first
/// frame decides: a successor's media starts after the track's last frame, while a rendition that
/// ran alongside it overlaps.
struct Trial {
	name: Name,
	/// Reads from the oldest group held, whatever the export's delay, so an overlap shows.
	source: ExportSource,
	/// The catalog entry of a video rendition.
	config: Option<hang::catalog::VideoConfig>,
	/// Whether the rendition has another codec, so its media fails the export.
	changed: bool,
}

/// Whether a track still reads its source.
enum Read {
	Live,
	/// The track ended cleanly. The rendition on trial continues it once proven to follow it.
	Finished {
		trial: Option<Box<Trial>>,
	},
	/// The track itself failed. Another rendition of its kind and codec may continue it.
	Lost,
	/// The track ended before its codec config, so the header left it out: nothing may continue
	/// it, or the file would carry media its header never declared.
	Omitted,
}

impl FlvTrack {
	/// Read `source`, the track the catalog moved this rendition to, once the frames the old one
	/// left held for their DTS are released.
	fn rebind(&mut self, source: ExportSource) {
		self.clock = Default::default();
		self.source = source.continuing(&self.source);
		self.read = Read::Live;
		self.empty = kio::clock::now();
	}

	/// Continue this ended track on rendition `name`, read from `source` and listed as `config` if
	/// it is a video, returning the rendition it left for good.
	///
	/// A declared reorder depth deepens the `shift` before the first DTS, as one declared after
	/// the header does ([`Export::update_catalog`]).
	fn replace(
		&mut self,
		name: Name,
		source: ExportSource,
		config: Option<hang::catalog::VideoConfig>,
		shift: &mut u32,
	) -> Name {
		tracing::info!(track = %name, replaces = %self.name, "continuing an ended rendition");
		if let Some(config) = config {
			if self.flavor.has_composition_time() {
				*shift = (*shift).max(config.reorder.map_or(0, u32::from));
			}
			self.fallback_description = fallback_description(&config);
			self.clock = Default::default();
			self.config = Some(config);
		}
		self.source = source;
		self.read = Read::Live;
		std::mem::replace(&mut self.name, name)
	}

	/// Move this ended track to rendition `name`: a failed track reads it at once, from its live
	/// edge, and a finished one puts it on [`Trial`], in place of any other.
	fn succeed(
		&mut self,
		name: Name,
		source: ExportSource,
		config: Option<hang::catalog::VideoConfig>,
		changed: bool,
		shift: &mut u32,
		replaced: &mut HashSet<Name>,
	) {
		let source = source.continuing(&self.source);
		self.empty = kio::clock::now();
		match &mut self.read {
			Read::Finished { trial } => {
				*trial = Some(Box::new(Trial {
					name,
					source: source.oldest(),
					config,
					changed,
				}));
			}
			_ => {
				replaced.insert(self.replace(name, source, config, shift));
			}
		}
	}

	/// The rendition on trial to continue this track, which ended cleanly.
	fn trial(&self) -> Option<&Trial> {
		match &self.read {
			Read::Finished { trial } => trial.as_deref(),
			_ => None,
		}
	}

	/// Whether the track, with no frame queued, may still queue one a merge should wait for: its
	/// source has media on the way, or its clock holds a frame. Once the [`merge::Grace`] ends, the
	/// frames an inferred clock holds are queued instead, so the other tracks never pass them.
	fn owes(
		&mut self,
		key: (u8, usize),
		shift: u32,
		jitter: &mut crate::jitter::Buffer<(u8, usize), Tag>,
		waiter: &kio::Waiter,
	) -> crate::Result<bool> {
		match &mut self.read {
			Read::Live => {}
			Read::Finished { trial: Some(trial) } => return Ok(!trial.source.caught_up(waiter)),
			Read::Finished { trial: None } | Read::Lost | Read::Omitted => return Ok(false),
		}
		if !self.source.caught_up(waiter) {
			return Ok(true);
		}
		let held = (self.declared.as_ref().and_then(|clock| clock.front())).or(self.clock.front());
		if held.is_some_and(|(arrival, ..)| self.grace.runs(arrival.read, waiter)) {
			return Ok(true);
		}
		self.infer(key, shift, true, jitter)?;
		Ok(false)
	}

	/// Nothing more is read under this track's own rendition: it ended or failed.
	fn finished(&self) -> bool {
		!matches!(self.read, Read::Live)
	}

	/// Whether the track ended with nothing yet to continue it, or `None` where it owes the output
	/// nothing. A failed track keeps waiting for a rendition to continue it.
	fn ended(&self, disabled: &crate::container::auto::Disabled<Name>) -> Option<bool> {
		match self.read {
			_ if disabled.contains(&self.name) => None,
			Read::Omitted => None,
			Read::Live | Read::Lost | Read::Finished { trial: Some(_) } => Some(false),
			Read::Finished { trial: None } => Some(true),
		}
	}

	/// Start a group: queue the last one's frames, settled by `arrived`, the keyframe's arrival,
	/// then clock this one at the depth its rendition declares now, or on the inferred clock.
	fn start_group(
		&mut self,
		key: (u8, usize),
		arrived: kio::clock::Instant,
		shift: u32,
		jitter: &mut crate::jitter::Buffer<(u8, usize), Tag>,
	) -> crate::Result<()> {
		self.release(key, Some(arrived), shift, true, jitter)?;
		let depth = match &self.config {
			Some(config) if self.flavor.has_composition_time() => crate::container::declared::depth(config)?,
			_ => None,
		};
		// The inferred clock spans groups, so it is only flushed when a declaration replaces it.
		if depth.is_some() {
			self.infer(key, shift, true, jitter)?;
			self.clock = Default::default();
		} else if let Some(config) = &self.config {
			let config = self.source.video_config(config).unwrap_or_else(|| config.clone());
			self.bound = Reorder::inferred(&config, self.source.description().map(|record| record.as_ref()));
		}
		let prior = self.declared.take();
		self.declared = depth.map(|depth| DeclaredClock::after(prior, depth));
		Ok(())
	}

	/// Queue each frame the declared clock releases, every one when `flush`. A frame held for a
	/// later one is judged as arriving with it, at `settled`.
	fn release(
		&mut self,
		key: (u8, usize),
		settled: Option<kio::clock::Instant>,
		shift: u32,
		flush: bool,
		jitter: &mut crate::jitter::Buffer<(u8, usize), Tag>,
	) -> crate::Result<()> {
		let Some(mut clock) = self.declared.take() else {
			return Ok(());
		};
		let released = (|| {
			// The leading frames fit at or past the tag clock's zero and above the track's last tag.
			let floor = self.last_dts.map_or(0, |last| i128::from(last) + 1);
			clock.floor(Floor::At(floor - i128::from(shift)));
			while let Some(((mut arrival, record, bill), dts, pts)) = clock.pop(flush)? {
				// A tie the clock moved presents on the tick it moved to.
				if arrival.item.timestamp.as_millis()? != u128::from(pts) {
					arrival.item.timestamp = moq_net::Timestamp::from_millis(pts)?;
				}
				if let Some(settled) = settled {
					arrival.arrived = arrival.arrived.max(settled);
				}
				// Where not even a tick per leading frame fits above the last tag, each still goes a
				// tick past the one before, as on the inferred clock ([`Self::infer`]).
				let timestamp = dts + i128::from(shift);
				let timestamp = (self.last_dts).map_or(timestamp, |last| timestamp.max(i128::from(last) + 1));
				let timestamp = u32::try_from(timestamp).map_err(|_| Error::TimestampRange)?;
				self.queue(key, (arrival, record, bill), timestamp, timestamp.into(), shift, jitter)?;
			}
			Ok::<_, crate::Error>(())
		})();
		self.declared = Some(clock);
		released
	}

	/// Queue each frame the inferred clock settles, every one when `flush`. A DTS before the tag
	/// clock's zero is written on the first tick free there, but goes out when it decodes: judged by
	/// its tag, every frame after the first there would be late. A merge drops nothing as late, so it
	/// orders those by their tags too.
	fn infer(
		&mut self,
		key: (u8, usize),
		shift: u32,
		flush: bool,
		jitter: &mut crate::jitter::Buffer<(u8, usize), Tag>,
	) -> crate::Result<()> {
		loop {
			let settle = match flush {
				true => Settle::All,
				false => (self.clock).settle(
					self.bound,
					self.latest,
					merge::patience(jitter),
					crate::jitter::MAX_BYTES,
				),
			};
			let Some(((mut arrival, record, bill), dts)) = self.clock.pop(self.bound, settle) else {
				return Ok(());
			};
			if !flush {
				(self.bound).release(&mut arrival.arrived, &mut arrival.read, self.latest);
			}
			let floor = self.last_dts.map_or(0, |last| i128::from(last) + 1);
			let dts = dts.div_euclid(90) + i128::from(shift);
			let timestamp = u32::try_from(dts.max(floor)).map_err(|_| Error::TimestampRange)?;
			let decode = match dts < 0 && !jitter.merges() {
				true => dts,
				false => i128::from(timestamp),
			};
			self.queue(key, (arrival, record, bill), timestamp, decode, shift, jitter)?;
		}
	}

	/// Queue `arrival` as a tag at `timestamp`, going out at `decode` in milliseconds, under the config `record` it was read with,
	/// counted on the `bill` of the source it was read from.
	fn queue(
		&mut self,
		key: (u8, usize),
		(arrival, record, bill): Held,
		timestamp: u32,
		decode: i128,
		shift: u32,
		jitter: &mut crate::jitter::Buffer<(u8, usize), Tag>,
	) -> crate::Result<()> {
		if self.flavor.has_composition_time() {
			self.last_dts = Some(timestamp);
		}
		let presentation = frame_timestamp_ms(&arrival.item, shift)?;
		let crate::jitter::Arrival {
			arrived,
			read,
			restart,
			sync,
			leading,
			bytes,
			delivered,
			item,
			..
		} = arrival;
		let pushed = jitter.push(
			key,
			crate::jitter::Arrival {
				arrived,
				read,
				deadline_floor: None,
				decode: crate::jitter::Decode::from_ticks(decode * 90),
				restart,
				sync,
				leading,
				bytes,
				delivered,
				item: Tag {
					frame: item,
					timestamp,
					presentation,
					record,
					bill,
				},
			},
		)?;
		if pushed == crate::jitter::Push::Late {
			tracing::warn!(
				kind = key.0,
				index = key.1,
				dropped = jitter.dropped(),
				"frame missed its deadline; dropped"
			);
		}
		Ok(())
	}

	/// The out-of-band config record for this track's sequence-header tag, or
	/// `None` for codecs that carry their config in band.
	fn config_record(&self) -> crate::Result<Option<Bytes>> {
		if !self.flavor.has_sequence_header() {
			return Ok(None);
		}
		let record = self
			.source
			.description()
			.or(self.fallback_description.as_ref())
			.ok_or_else(|| Error::MissingConfigRecord(self.name.to_string()))?;
		Ok(Some(record.clone()))
	}
}

impl<S: Stream> Export<S> {
	/// Subscribe to `source` and produce FLV byte chunks, driving track
	/// subscription from `catalog`.
	///
	/// `catalog` is any [`Stream`] of catalog snapshots, typically a
	/// [`catalog::Consumer`](crate::catalog::Consumer) directly, or narrowed to
	/// one rendition set via [`Stream::select`](crate::catalog::Stream::select).
	pub fn new(mut source: crate::Source, catalog: S) -> Self {
		// The jitter buffer drops what a join trims or what arrives late, so only what goes out counts.
		source.bill();
		Self {
			source,
			catalog: Some(catalog),
			delay: crate::container::Delay::default(),
			auto: false,
			jitter: crate::jitter::Buffer::new(std::time::Duration::ZERO),
			multitrack: false,
			names: Names::default(),
			video: Vec::new(),
			audio: Vec::new(),
			header_emitted: false,
			listed: Catalog::default(),
			disabled: Default::default(),
			replaced: Default::default(),
			shift: 0,
			rotation: Default::default(),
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
	/// unless its own track fills the buffer first.
	/// Whatever the delay, video that may reorder waits until its decode order settles.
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
	fn resize(&mut self, delay: std::time::Duration) {
		self.delay = crate::container::Delay::default().with_max(delay);
		self.jitter = self.jitter.resized(delay);
		for track in self.video.iter_mut().chain(&mut self.audio) {
			track.source.set_delay(self.delay);
		}
	}

	/// Mux every rendition as an enhanced-RTMP multitrack track (one FLV stream
	/// carrying several video and/or audio tracks), rather than only the best
	/// video and audio rendition.
	///
	/// Only enable this for a player that advertised the enhanced-RTMP
	/// `Multitrack` capability in its `connect` `capsEx`; a legacy player can't
	/// parse the multitrack framing. Defaults to off.
	pub fn with_multitrack(mut self, multitrack: bool) -> Self {
		self.multitrack = multitrack;
		self
	}

	/// Get the next FLV byte chunk, or `None` once the export ends.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Bytes>>> {
		// 1. Drain catalog updates to discover the track layout.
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

		// 3. Emit the header once every track's codec config has resolved.
		if !self.header_emitted {
			if self.header_ready() {
				let header = self.build_header()?;
				self.header_emitted = true;
				return Poll::Ready(Ok(Some(header)));
			}
			// The catalog closed and nothing more can resolve a codec config (no
			// tracks arrived, or every bound track ended first): there's no header.
			if self.catalog.is_none() && (!self.has_tracks() || self.tracks().all(FlvTrack::finished)) {
				return Poll::Ready(Ok(None));
			}
			return Poll::Pending;
		}

		self.merge(waiter)?;
		if let Poll::Ready(ready) = self.jitter.poll_next(waiter) {
			let ready = ready?;
			let (kind, index) = ready.track;
			return Poll::Ready(Ok(Some(self.encode_frame(kind == 0, index, ready.item)?)));
		}
		if let Poll::Ready((kind, index)) = self.jitter.poll_starved(waiter, |&(kind, index)| {
			let tracks = if kind == 0 { &self.video } else { &self.audio };
			tracks.get(index).and_then(|track| track.ended(&self.disabled))
		}) {
			let track = if kind == 0 {
				&self.video[index]
			} else {
				&self.audio[index]
			};
			return Poll::Ready(Err(self.empty(track)));
		}
		if !self.jitter.is_empty() {
			return Poll::Pending;
		}

		// 5. End-of-stream once every subscribed track is drained.
		if self.has_tracks() && (self.tracks()).all(|t| t.finished() && t.trial().is_none() && t.pending.is_none()) {
			if self.catalog.is_none() {
				return Poll::Ready(self.end());
			}
		} else if self.catalog.is_none() && !self.has_tracks() {
			return Poll::Ready(Ok(None));
		}

		Poll::Pending
	}

	/// Hold a merge back while a track with nothing queued owes a frame, reading the others on.
	fn merge(&mut self, waiter: &kio::Waiter) -> crate::Result<()> {
		while self.jitter.merges() {
			let mut owed = false;
			for (kind, tracks) in [(0, &mut self.video), (1, &mut self.audio)] {
				for (index, track) in tracks.iter_mut().enumerate() {
					let key = (kind, index);
					if !self.jitter.holds(&key) && !self.disabled.contains(&track.name) {
						owed |= track.owes(key, self.shift, &mut self.jitter, waiter)?;
					}
				}
			}
			if !self.jitter.hold_merge(owed) || !owed {
				break;
			}
			self.fill(waiter)?;
		}
		Ok(())
	}

	/// The end of the stream, or the failure of the first track that wrote nothing of what it read.
	fn end(&self) -> crate::Result<Option<Bytes>> {
		let keys = (0..self.video.len())
			.map(|index| (0, index))
			.chain((0..self.audio.len()).map(|index| (1, index)));
		match (self.tracks().zip(keys))
			.find(|(track, key)| track.ended(&self.disabled).is_some() && self.jitter.starved(key))
		{
			Some((track, _)) => Err(self.empty(track)),
			None => Ok(None),
		}
	}

	fn empty(&self, track: &FlvTrack) -> crate::Error {
		crate::Error::EmptyTrack {
			track: track.name.to_string(),
			delay: self.jitter.delay(),
		}
	}

	/// Iterate the subscribed tracks (video first, then audio).
	fn tracks(&self) -> impl Iterator<Item = &FlvTrack> {
		self.video.iter().chain(self.audio.iter())
	}

	fn has_tracks(&self) -> bool {
		!self.video.is_empty() || !self.audio.is_empty()
	}

	#[cfg(test)]
	pub(super) fn next_deadline(&self) -> Option<kio::clock::Instant> {
		self.jitter.next_deadline()
	}

	/// How many frames the export holds between its sources and the output.
	#[cfg(test)]
	pub(super) fn buffered(&self) -> usize {
		self.jitter.len() + self.video.iter().map(|track| track.clock.len()).sum::<usize>()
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

	#[cfg(test)]
	pub(super) fn update_catalog_for_test(&mut self, catalog: Catalog) -> crate::Result<()> {
		self.update_catalog(catalog)
	}

	#[cfg(test)]
	pub(super) fn has_interned_name(&self, name: &str) -> bool {
		self.names.get(name).is_some()
	}

	/// Read each track within its jitter window, preserving ingress timing before buffering.
	fn fill(&mut self, waiter: &kio::Waiter) -> crate::Result<()> {
		let mut lost = Vec::new();
		let mut finished = false;
		for kind in [0, 1] {
			let count = if kind == 0 { self.video.len() } else { self.audio.len() };
			for index in 0..count {
				let mut silent = false;
				loop {
					let track = if kind == 0 {
						&mut self.video[index]
					} else {
						&mut self.audio[index]
					};
					if self.header_emitted && self.jitter.full(&(kind, index), waiter) {
						let _ = track.source.poll_received(waiter);
						break;
					}
					if !self.header_emitted && track.pending.is_some() {
						break;
					}
					let (mut arrival, bill) = if let Some(pending) = track.pending.take() {
						// Held for the header, it kept a track that ended meanwhile from being continued.
						finished |= track.finished();
						pending
					} else {
						let event = match &mut track.read {
							Read::Live => track.source.poll_event(waiter),
							Read::Finished { trial: slot @ Some(_) } => {
								let trial = slot.as_mut().expect("just matched");
								let event = trial.source.poll_event(waiter);
								let overlapped = trial.source.overlapped();
								match event {
									// Its first frame past the ended track's last proves it.
									Poll::Ready(Ok(Some(Event::Frame { .. }))) if !overlapped => {
										if trial.changed {
											return Err(Error::CodecChanged(track.name.to_string()).into());
										}
										let trial = *slot.take().expect("just matched");
										let mut source = trial.source;
										source.set_delay(self.delay);
										let left = track.replace(trial.name, source, trial.config, &mut self.shift);
										self.replaced.insert(left);
										event
									}
									Poll::Ready(Ok(Some(_))) if !overlapped => continue,
									Poll::Pending if !overlapped => {
										track.empty = kio::clock::now();
										break;
									}
									// It ran alongside, or has no media to give. Nothing of it went out, so
									// even its failure ends only the trial.
									event => {
										match event {
											Poll::Ready(Err(err)) if !overlapped => {
												tracing::warn!(track = %trial.name, ended = %track.name, %err, "rendition failed before it could continue the ended one");
											}
											_ => {
												tracing::debug!(track = %trial.name, ended = %track.name, "rendition does not follow the ended one");
											}
										}
										track.alongside.insert(std::mem::take(&mut trial.name));
										*slot = None;
										finished = true;
										break;
									}
								}
							}
							Read::Finished { trial: None } | Read::Lost | Read::Omitted => break,
						};
						let event = match event {
							Poll::Ready(Err(err)) if track.source.lost() => {
								track.read = Read::Lost;
								lost.push((track.name.clone(), err));
								break;
							}
							event => event?,
						};
						let (frame, landed) = match event {
							Poll::Ready(Some(Event::Frame { frame, arrived })) => (frame, arrived),
							// A group that ended or was cut short holds frames no later one can precede.
							Poll::Ready(Some(Event::GroupEnd | Event::Cut { .. })) => {
								track.release((kind, index), None, self.shift, true, &mut self.jitter)?;
								continue;
							}
							Poll::Ready(Some(Event::FrameEnd { .. })) => continue,
							Poll::Ready(None) => {
								track.read = Read::Finished { trial: None };
								finished = true;
								break;
							}
							Poll::Pending => {
								track.empty = kio::clock::now();
								silent = true;
								break;
							}
						};
						// Until its codec config resolves, a frame has no sequence header to follow.
						if !track.source.header_ready() {
							continue;
						}
						let arrival = crate::jitter::Arrival {
							arrived: landed.max(track.empty),
							read: kio::clock::now(),
							deadline_floor: None,
							decode: frame.timestamp.try_into()?,
							restart: track.source.markers(),
							sync: kind == 1 || frame.keyframe,
							leading: false,
							bytes: frame.payload.len(),
							delivered: track.source.take_heard(),
							item: frame,
						};
						(arrival, track.source.bill())
					};
					if !self.header_emitted {
						track.pending = Some((arrival, bill));
						break;
					}
					let key = (kind, index);
					let record = track.config_record()?;
					// The frame holds the record while it waits, so the record counts against the budget too.
					arrival.bytes += record.as_ref().map_or(0, Bytes::len);
					track.latest = track.latest.max(arrival.arrived);
					if arrival.restart != track.restart {
						track.infer(key, self.shift, true, &mut self.jitter)?;
						track.clock = Default::default();
						track.restart = arrival.restart;
					}
					if kind == 0 && arrival.item.keyframe {
						track.start_group(key, arrival.arrived, self.shift, &mut self.jitter)?;
					}
					match &mut track.declared {
						Some(clock) => {
							// Clocked in FLV's milliseconds, the tag clock's tick.
							let source = arrival.item.timestamp;
							let arrived = arrival.arrived;
							clock.push(
								(arrival, record, bill),
								crate::container::ticks(source, moq_net::Timescale::MILLI)?,
								source,
							)?;
							track.release(key, Some(arrived), self.shift, false, &mut self.jitter)?;
						}
						None if track.flavor.has_composition_time() => {
							let pts = crate::container::ticks(arrival.item.timestamp, crate::container::NINETY_KHZ)?;
							let (arrived, bytes) = (arrival.arrived, arrival.bytes);
							track.clock.push((arrival, record, bill), pts, arrived, bytes);
							track.infer(key, self.shift, false, &mut self.jitter)?;
						}
						None => {
							let timestamp = frame_timestamp_ms(&arrival.item, self.shift)?;
							track.queue(
								key,
								(arrival, record, bill),
								timestamp,
								timestamp.into(),
								self.shift,
								&mut self.jitter,
							)?;
						}
					}
				}
				let track = if kind == 0 {
					&mut self.video[index]
				} else {
					&mut self.audio[index]
				};
				// Nothing settles the frames held when a track ends, so they keep their own arrival.
				if track.finished() && self.header_emitted {
					track.release((kind, index), None, self.shift, true, &mut self.jitter)?;
					track.infer((kind, index), self.shift, true, &mut self.jitter)?;
				}
				// A silent source reads no later arrival to settle what its clock holds, so its timer does.
				if silent {
					while let Poll::Ready(now) =
						track
							.clock
							.poll_overdue(track.bound, merge::patience(&self.jitter), waiter)
					{
						track.latest = track.latest.max(now);
						track.infer((kind, index), self.shift, false, &mut self.jitter)?;
					}
				}
			}
		}
		let mut continued = finished && self.replace_ended()?;
		for (name, err) in lost {
			continued |= self.survive(&name, err)?;
		}
		// A continued track's new source is read now, since nothing else would wake the export for it.
		if continued {
			return self.fill(waiter);
		}
		// A clock counting pictures can hold its first past two delays, so an acquisition waits for it.
		let held = (self.video.iter().enumerate())
			.filter(|(_, track)| !track.finished() && track.clock.holds_first(track.bound))
			.map(|(index, _)| (0, index))
			.collect();
		self.jitter.await_held(held, MAX_REORDER_SPAN);
		Ok(())
	}

	/// Whether the export outlives the failure of track `name`, which [`Self::fill`] ended.
	///
	/// A listed rendition of its kind and codec continues it at once. Otherwise, while another
	/// track still reads, only that rendition ends: a publisher that loses a source, such as a
	/// microphone, may list a replacement, which continues it then. With nothing left reading,
	/// the failure is the export's, as before. Returns whether a track continued on another rendition.
	fn survive(&mut self, name: &Name, err: crate::Error) -> crate::Result<bool> {
		let continued = self.replace_ended()?;
		if self.tracks().all(FlvTrack::finished) {
			return Err(err);
		}
		if self
			.tracks()
			.any(|track| track.name == *name && matches!(track.read, Read::Lost))
		{
			tracing::warn!(track = %name, %err, "rendition failed; the export keeps its other media");
		}
		Ok(continued)
	}

	/// Continue each track that ended after the header on the best listed rendition
	/// [eligible](Self::eligible): a failed one at once, a finished one by putting the rendition on
	/// [`Trial`]. Returns whether a track has a new source, which has yet to be polled.
	fn replace_ended(&mut self) -> crate::Result<bool> {
		if !self.header_emitted {
			return Ok(false);
		}
		let mut continued = false;
		for index in 0..self.video.len() {
			let track = &self.video[index];
			if !matches!(track.read, Read::Lost | Read::Finished { .. }) || track.pending.is_some() {
				continue;
			}
			let changed = |config| video_flavor(config).ok() != Some(track.flavor);
			// The first of its own codec, else the first of another.
			let Some((name, config)) = (self.listed.video.ranked())
				.filter(|(name, config)| {
					self.eligible(&self.video, index, name, video_flavor(config).ok(), &config.container)
				})
				.min_by_key(|(_, config)| changed(config))
				.filter(|(name, _)| track.trial().is_none_or(|trial| &*trial.name != name.as_str()))
			else {
				continue;
			};
			let changed = changed(config);
			let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)? else {
				continue;
			};
			let (name, config) = (self.names.intern(name), Some(config.clone()));
			self.video[index].succeed(name, source, config, changed, &mut self.shift, &mut self.replaced);
			continued = true;
		}
		for index in 0..self.audio.len() {
			let track = &self.audio[index];
			if !matches!(track.read, Read::Lost | Read::Finished { .. }) || track.pending.is_some() {
				continue;
			}
			let changed = |config| audio_flavor(config).ok() != Some(track.flavor);
			// The first of its own codec, else the first of another.
			let Some((name, config)) = (self.listed.audio.ranked())
				.filter(|(name, config)| {
					self.eligible(&self.audio, index, name, audio_flavor(config).ok(), &config.container)
				})
				.min_by_key(|(_, config)| changed(config))
				.filter(|(name, _)| track.trial().is_none_or(|trial| &*trial.name != name.as_str()))
			else {
				continue;
			};
			let changed = changed(config);
			let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)? else {
				continue;
			};
			let (name, config) = (self.names.intern(name), None);
			self.audio[index].succeed(name, source, config, changed, &mut self.shift, &mut self.replaced);
			continued = true;
		}
		Ok(continued)
	}

	/// Whether `tracks[index]` ended and may continue on rendition `name`, which no other track
	/// reads. The header fixed the tag shape, so a failed track takes only its own codec. A finished
	/// one also tries a codec no track of its kind has: media that goes on in it would otherwise
	/// drop out of a file that still looks whole.
	fn eligible(
		&self,
		tracks: &[FlvTrack],
		index: usize,
		name: &str,
		flavor: Option<Flavor>,
		container: &Container,
	) -> bool {
		let track = &tracks[index];
		// Its last frame has yet to go out under its own codec config.
		if track.pending.is_some() {
			return false;
		}
		let carried = matches!(
			container,
			Container::Legacy | Container::Loc | Container::Raw | Container::Cts
		);
		if !carried {
			return false;
		}
		let same = flavor == Some(track.flavor);
		let interned = self.names.get(name);
		let fits = match track.read {
			Read::Live | Read::Omitted => false,
			Read::Lost => same,
			// Without a frame of the ended track, nothing tells a change of codec from a rendition
			// that ran alongside it.
			Read::Finished { .. } => {
				let other = || track.source.latest().is_some() && !tracks.iter().any(|t| flavor == Some(t.flavor));
				!interned.is_some_and(|key| track.alongside.contains(key)) && (same || other())
			}
		};
		if !fits {
			return false;
		}
		let taken = interned.is_some_and(|key| {
			tracks.iter().enumerate().any(|(other, track)| {
				track.name == *key || (other != index && track.trial().is_some_and(|trial| trial.name == *key))
			})
		});
		!taken && !interned.is_some_and(|key| self.replaced.contains(key))
	}

	fn update_catalog(&mut self, mut catalog: Catalog) -> crate::Result<()> {
		let held: HashSet<&Name> = self.video.iter().chain(&self.audio).map(|track| &track.name).collect();
		self.disabled
			.update(&catalog, |name| held.contains(name), |name| self.names.intern(name));
		self.source.retain_selectable(&mut catalog);

		// A single-track FLV stream binds one rendition of each kind; multitrack
		// binds them all.
		//
		// Only bind before the header is emitted: the header announces the stream's
		// tracks, so a rendition first seen afterward is left unmuxed. Until then a
		// single-track stream rebinds to a better-ranked rendition. A bound rendition the
		// catalog moves to another track follows it, under a new sequence-header tag when
		// its config record changes.
		for track in &mut self.video {
			if let Some(config) = catalog.video.renditions.get(&*track.name) {
				// A depth declared after the header deepens the shift, so its group's first DTS stays
				// at or past zero. The shift never shrinks, so tag times keep increasing.
				if self.header_emitted && track.flavor.has_composition_time() {
					self.shift = self.shift.max(config.reorder.map_or(0, u32::from));
				}
				track.config = Some(config.clone());
			}
			if let Read::Finished { trial: slot } = &mut track.read
				&& let Some(trial) = slot
				&& let Some(config) = catalog.video.renditions.get(&*trial.name)
			{
				// Another track under the same name is another candidate.
				match trial.source.reads(&self.source, &trial.name, config) {
					true => trial.config = Some(config.clone()),
					false => *slot = None,
				}
			}
		}
		for track in &mut self.audio {
			if let Read::Finished { trial: slot } = &mut track.read
				&& let Some(trial) = slot
				&& let Some(config) = catalog.audio.renditions.get(&*trial.name)
				&& !trial.source.reads(&self.source, &trial.name, config)
			{
				*slot = None;
			}
		}
		self.replaced.retain(|name| {
			catalog.video.renditions.contains_key(&**name) || catalog.audio.renditions.contains_key(&**name)
		});
		for track in self.video.iter_mut().chain(&mut self.audio) {
			track.alongside.retain(|name| {
				catalog.video.renditions.contains_key(&**name) || catalog.audio.renditions.contains_key(&**name)
			});
		}
		self.rotation.check(&catalog.video, "FLV");
		if !self.header_emitted {
			self.bind_video(&catalog)?;
			self.bind_audio(&catalog)?;
			if self.auto {
				let video = self.video.iter().filter_map(|track| track.config.as_ref());
				let audio = (self.audio.iter()).filter_map(|track| catalog.audio.renditions.get(&*track.name));
				let declared = (video.map(|config| (config.delay, config.jitter)))
					.chain(audio.map(|config| (config.delay, config.jitter)));
				let delay = crate::container::auto::delay(MARGIN, declared);
				if delay != self.jitter.delay() {
					tracing::info!(?delay, "sized the FLV export delay from the catalog");
					self.resize(delay);
				}
			}
			self.listed = catalog;
		} else {
			self.rebind(&catalog)?;
			if self.multitrack
				&& (catalog.video.renditions.len() > self.video.len()
					|| catalog.audio.renditions.len() > self.audio.len())
			{
				tracing::warn!("ignoring FLV rendition that appeared after the stream header");
			}
			self.listed = catalog;
			self.replace_ended()?;
		}

		let mut kept: HashSet<&Name> = HashSet::new();
		for track in self.video.iter().chain(&self.audio) {
			kept.insert(&track.name);
			if let Some(trial) = track.trial() {
				kept.insert(&trial.name);
			}
			kept.extend(&track.alongside);
		}
		self.names
			.retain(|name| kept.contains(name) || self.replaced.contains(name) || self.disabled.contains(name));

		// A bound track leaving the catalog is read to its own end rather than refused. A
		// publisher retires a rendition as its track finishes or drops, and the catalog
		// update races that end on another stream, so only the track's end can say which it
		// was: a finish ends it cleanly, and a drop is the error the export reports.
		// Only binding adds tracks, so the clock waits on the bound set as of this update.
		self.jitter.expect(
			(0..self.video.len())
				.map(|i| (0, i))
				.chain((0..self.audio.len()).map(|i| (1, i))),
		);
		Ok(())
	}

	/// Move each bound track the catalog moved to another track or broadcast onto it. The tag
	/// shape is fixed by the header, so the new track must carry the same codec.
	fn rebind(&mut self, catalog: &Catalog) -> crate::Result<()> {
		for (index, track) in self.video.iter_mut().enumerate() {
			let Some(config) = catalog.video.renditions.get(&*track.name) else {
				continue;
			};
			if matches!(track.read, Read::Omitted) || track.source.reads(&self.source, &track.name, config) {
				continue;
			}
			if video_flavor(config)? != track.flavor {
				return Err(Error::CodecChanged(track.name.to_string()).into());
			}
			ensure_legacy(&config.container, "video", &track.name)?;
			if let Some(source) = ExportSource::for_video(&self.source, &track.name, config, self.delay)? {
				track.fallback_description = fallback_description(config);
				let key = (0, index);
				track.release(key, None, self.shift, true, &mut self.jitter)?;
				track.infer(key, self.shift, true, &mut self.jitter)?;
				track.rebind(source);
			}
		}
		for track in &mut self.audio {
			let Some(config) = catalog.audio.renditions.get(&*track.name) else {
				continue;
			};
			if matches!(track.read, Read::Omitted) || track.source.reads(&self.source, &track.name, config) {
				continue;
			}
			if audio_flavor(config)? != track.flavor {
				return Err(Error::CodecChanged(track.name.to_string()).into());
			}
			ensure_legacy(&config.container, "audio", &track.name)?;
			if let Some(source) = ExportSource::for_audio(&self.source, &track.name, config, self.delay)? {
				track.rebind(source);
			}
		}
		Ok(())
	}

	fn bind_video(&mut self, catalog: &Catalog) -> crate::Result<()> {
		let renditions: Vec<_> = if self.multitrack {
			// Name order (the catalog is a BTreeMap), so each keeps a stable track id.
			catalog.video.renditions.iter().collect()
		} else {
			// The best rendition FLV can carry, whatever the names. The rest follow in
			// rank order so a catalog with nothing FLV carries fails on its best one.
			let mut ranked: Vec<_> = catalog.video.ranked().collect();
			ranked.sort_by_key(|(_, config)| {
				video_flavor(config).is_err()
					|| !matches!(
						config.container,
						Container::Legacy | Container::Loc | Container::Raw | Container::Cts
					)
			});
			ranked
		};

		unbind(
			&mut self.video,
			&catalog.video.renditions,
			renditions.first().copied(),
			self.multitrack,
			&self.source,
		);

		let existing: HashSet<Name> = self.video.iter().map(|t| t.name.clone()).collect();
		for (name, config) in renditions {
			if !self.multitrack && !self.video.is_empty() {
				break;
			}
			if self.names.get(name).is_some_and(|key| existing.contains(key)) {
				continue;
			}
			let flavor = video_flavor(config)?;
			ensure_legacy(&config.container, "video", name)?;
			let fallback_description = fallback_description(config);
			let Some(source) = ExportSource::for_video(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track_id = u8::try_from(self.video.len()).map_err(|_| Error::TooManyTracks("video"))?;
			self.video.push(FlvTrack {
				name: self.names.intern(name),
				track_id,
				source,
				pending: None,
				empty: kio::clock::now(),
				read: Read::Live,
				flavor,
				fallback_description,
				config: Some(config.clone()),
				declared: None,
				clock: Default::default(),
				bound: Bound::Ticks { floor: 0, lookahead: 0 },
				restart: 0,
				latest: kio::clock::Instant::ZERO,
				grace: Default::default(),
				last_dts: None,
				announced: None,
				alongside: Default::default(),
			});
		}
		Ok(())
	}

	fn bind_audio(&mut self, catalog: &Catalog) -> crate::Result<()> {
		let renditions: Vec<_> = if self.multitrack {
			// Name order (the catalog is a BTreeMap), so each keeps a stable track id.
			catalog.audio.renditions.iter().collect()
		} else {
			// The best rendition FLV can carry, whatever the names. The rest follow in
			// rank order so a catalog with nothing FLV carries fails on its best one.
			let mut ranked: Vec<_> = catalog.audio.ranked().collect();
			ranked.sort_by_key(|(_, config)| {
				audio_flavor(config).is_err()
					|| !matches!(
						config.container,
						Container::Legacy | Container::Loc | Container::Raw | Container::Cts
					)
			});
			ranked
		};

		unbind(
			&mut self.audio,
			&catalog.audio.renditions,
			renditions.first().copied(),
			self.multitrack,
			&self.source,
		);

		let existing: HashSet<Name> = self.audio.iter().map(|t| t.name.clone()).collect();
		for (name, config) in renditions {
			if !self.multitrack && !self.audio.is_empty() {
				tracing::warn!("FLV export only supports one audio track; ignoring the rest (enable multitrack)");
				break;
			}
			if self.names.get(name).is_some_and(|key| existing.contains(key)) {
				continue;
			}
			let flavor = audio_flavor(config)?;
			ensure_legacy(&config.container, "audio", name)?;
			let Some(source) = ExportSource::for_audio(&self.source, name, config, self.delay)? else {
				continue;
			};
			let track_id = u8::try_from(self.audio.len()).map_err(|_| Error::TooManyTracks("audio"))?;
			self.audio.push(FlvTrack {
				name: self.names.intern(name),
				track_id,
				source,
				pending: None,
				empty: kio::clock::now(),
				read: Read::Live,
				flavor,
				fallback_description: None,
				config: None,
				declared: None,
				clock: Default::default(),
				bound: Bound::Ticks { floor: 0, lookahead: 0 },
				restart: 0,
				latest: kio::clock::Instant::ZERO,
				grace: Default::default(),
				last_dts: None,
				announced: None,
				alongside: Default::default(),
			});
		}
		Ok(())
	}

	/// Header is ready once a bound track and every bound track still reading has resolved its
	/// codec config through its [`ExportSource`] (from the catalog `description` or synthesized by
	/// the Avc3 transform).
	fn header_ready(&self) -> bool {
		// A track that ended before its codec config has no sequence header, and holds nothing back.
		self.tracks().any(|t| t.source.header_ready()) && self.tracks().all(|t| t.finished() || t.source.header_ready())
	}

	/// Build the FLV file header plus every bound track's sequence-header tag.
	fn build_header(&mut self) -> crate::Result<Bytes> {
		let mut out = BytesMut::new();

		// FLV file header: signature, version 1, type flags, data offset = 9.
		out.put_slice(b"FLV");
		out.put_u8(1);
		// A track that ended before its codec config is left out: it has nothing to announce.
		let declared = |track: &FlvTrack| !track.finished() || track.source.header_ready();
		let mut flags = 0u8;
		if self.video.iter().any(declared) {
			flags |= 0x01;
		}
		if self.audio.iter().any(declared) {
			flags |= 0x04;
		}
		out.put_u8(flags);
		out.put_u32(9);
		// PreviousTagSize0 is always zero.
		out.put_u32(0);

		for track in self.video.iter().chain(&self.audio).filter(|track| declared(track)) {
			if let Some(config) = track.config_record()? {
				let (tag_type, body) = self.sequence_header(track, &config);
				write_tag(&mut out, tag_type, 0, &body)?;
			}
		}
		for track in self.video.iter_mut().chain(&mut self.audio) {
			match declared(track) {
				true => track.announced = track.config_record()?,
				false => track.read = Read::Omitted,
			}
		}
		// A group decodes its first `reorder` frames before its earliest presentation, at least a
		// millisecond apart, and the clock's floor keeps them at or past the shifted zero where
		// they fit: the deepest declaration bounds how far before zero a DTS can fall.
		self.shift = self
			.video
			.iter()
			.filter(|track| track.flavor.has_composition_time())
			.filter_map(|track| track.config.as_ref()?.reorder)
			.max()
			.map_or(0, u32::from);

		Ok(out.freeze())
	}

	/// Encode one frame as a single FLV tag, after the sequence-header tag announcing its
	/// config record when the last one announced another.
	fn encode_frame(&mut self, is_video: bool, index: usize, tag: Tag) -> crate::Result<Bytes> {
		let Tag {
			frame,
			timestamp: timestamp_ms,
			presentation: pts_ms,
			record,
			bill,
		} = tag;
		let mut out = BytesMut::with_capacity(TAG_HEADER_LEN + frame.payload.len() + 8);
		let track = match is_video {
			true => &self.video[index],
			false => &self.audio[index],
		};
		if let Some(record) = record.filter(|record| track.announced.as_ref() != Some(record)) {
			let (tag_type, body) = self.sequence_header(track, &record);
			write_tag(&mut out, tag_type, timestamp_ms, &body)?;
			let tracks = match is_video {
				true => &mut self.video,
				false => &mut self.audio,
			};
			tracks[index].announced = Some(record);
		}
		let multitrack = self.multitrack;
		if is_video {
			let track = &self.video[index];
			let flavor = track.flavor;
			let track_id = track.track_id;
			let frame_type = if frame.keyframe {
				FRAME_TYPE_KEY
			} else {
				FRAME_TYPE_INTER
			};
			let cts = if flavor.has_composition_time() {
				composition_time(pts_ms, timestamp_ms)?
			} else {
				0
			};
			let mut body = BytesMut::with_capacity(12 + frame.payload.len());
			if multitrack {
				// Enhanced multitrack CodedFrames: ex-header + framing byte + FourCC +
				// track id, then the per-codec composition time (avc1/hvc1) and payload.
				body.put_u8(VIDEO_EX_HEADER | (frame_type << 4) | VIDEO_PACKET_MULTITRACK);
				body.put_u8((MULTITRACK_ONE_TRACK << 4) | VIDEO_PACKET_CODED_FRAMES);
				body.put_slice(&flavor.multitrack_fourcc());
				body.put_u8(track_id);
				if flavor.has_composition_time() {
					write_i24(&mut body, cts)?;
				}
			} else {
				match flavor.fourcc() {
					// Legacy AVC: CodecID + AVCPacketType + signed composition time.
					None => {
						body.put_u8((frame_type << 4) | VIDEO_CODEC_AVC);
						body.put_u8(AVC_NALU);
						write_i24(&mut body, cts)?;
					}
					// Enhanced FourCC CodedFrames. hvc1 keeps the 3-byte composition
					// time; av01/vp09 omit it.
					Some(fourcc) => {
						body.put_u8(VIDEO_EX_HEADER | (frame_type << 4) | VIDEO_PACKET_CODED_FRAMES);
						body.put_slice(&fourcc);
						if flavor == Flavor::Hevc {
							write_i24(&mut body, cts)?;
						}
					}
				}
			}
			body.put_slice(&frame.payload);
			write_tag(&mut out, TAG_VIDEO, timestamp_ms, &body)?;
		} else {
			let track = &self.audio[index];
			let flavor = track.flavor;
			let track_id = track.track_id;
			let mut body = BytesMut::with_capacity(7 + frame.payload.len());
			if multitrack {
				body.put_u8((AUDIO_FORMAT_EX << 4) | AUDIO_PACKET_MULTITRACK);
				body.put_u8((MULTITRACK_ONE_TRACK << 4) | AUDIO_PACKET_CODED_FRAMES);
				body.put_slice(&flavor.multitrack_fourcc());
				body.put_u8(track_id);
			} else {
				match flavor {
					// Legacy AAC: tag header + AACPacketType (raw frame follows).
					Flavor::Aac => {
						body.put_u8(AAC_AUDIO_TAG_HEADER);
						body.put_u8(AAC_RAW);
					}
					// Legacy MP3: tag header only; the raw frame carries its own config.
					Flavor::Mp3 => body.put_u8(MP3_AUDIO_TAG_HEADER),
					// Enhanced FourCC CodedFrames.
					_ => {
						let fourcc = flavor.fourcc().expect("enhanced audio flavor missing FourCC");
						body.put_u8((AUDIO_FORMAT_EX << 4) | AUDIO_PACKET_CODED_FRAMES);
						body.put_slice(&fourcc);
					}
				}
			}
			body.put_slice(&frame.payload);
			write_tag(&mut out, TAG_AUDIO, timestamp_ms, &body)?;
		}
		// Only once encoding can no longer fail, so a frame the export errors on counts nothing.
		bill.deliver(frame.payload.len() as u64);
		Ok(out.freeze())
	}

	/// The tag type and body of the sequence-header tag announcing `config` for `track`.
	fn sequence_header(&self, track: &FlvTrack, config: &[u8]) -> (u8, BytesMut) {
		let tag_type = match track.flavor.is_video() {
			true => TAG_VIDEO,
			false => TAG_AUDIO,
		};
		let mut body = BytesMut::new();
		if self.multitrack {
			ex_multitrack_sequence_start(
				&mut body,
				tag_type,
				&track.flavor.multitrack_fourcc(),
				track.track_id,
				config,
			);
			return (tag_type, body);
		}
		match track.flavor {
			Flavor::Avc => {
				body.put_u8((FRAME_TYPE_KEY << 4) | VIDEO_CODEC_AVC);
				body.put_u8(AVC_SEQUENCE_HEADER);
				body.put_slice(&[0, 0, 0]); // composition time
				body.put_slice(config);
			}
			Flavor::Hevc => ex_video_sequence_start(&mut body, b"hvc1", config),
			Flavor::Av1 => ex_video_sequence_start(&mut body, b"av01", config),
			Flavor::Aac => {
				body.put_u8(AAC_AUDIO_TAG_HEADER);
				body.put_u8(AAC_SEQUENCE_HEADER);
				body.put_slice(config);
			}
			Flavor::Opus => {
				body.put_u8((AUDIO_FORMAT_EX << 4) | AUDIO_PACKET_SEQUENCE_START);
				body.put_slice(b"Opus");
				body.put_slice(config);
			}
			// Codecs with no out-of-band record are filtered out by `config_record`.
			Flavor::Vp9 | Flavor::Mp3 | Flavor::Ac3 | Flavor::Eac3 => {
				unreachable!("no sequence header for {:?}", track.name)
			}
		}
		(tag_type, body)
	}
}

/// Append one FLV tag (header + body + trailing `PreviousTagSize`) to `out`.
///
/// Errors if `body` exceeds FLV's 24-bit `DataSize` field (16 MiB), which would
/// otherwise be silently truncated into a corrupt header.
fn write_tag(out: &mut BytesMut, tag_type: u8, timestamp_ms: u32, body: &[u8]) -> crate::Result<()> {
	let size: u32 = body
		.len()
		.try_into()
		.ok()
		.filter(|n| *n <= 0x00FF_FFFF)
		.ok_or(Error::TagTooLarge(body.len()))?;
	out.put_u8(tag_type);
	out.put_slice(&size.to_be_bytes()[1..]); // 24-bit data size
	out.put_slice(&timestamp_ms.to_be_bytes()[1..]); // 24-bit timestamp (low)
	out.put_u8((timestamp_ms >> 24) as u8); // timestamp extension (high)
	out.put_slice(&[0, 0, 0]); // stream id
	out.put_slice(body);
	out.put_u32(TAG_HEADER_LEN as u32 + size);
	Ok(())
}

fn ensure_legacy(container: &Container, kind: &'static str, name: &str) -> crate::Result<()> {
	match container {
		Container::Legacy | Container::Loc | Container::Raw | Container::Cts => Ok(()),
		Container::Cmaf { .. } => Err(Error::UnsupportedContainer {
			kind,
			name: name.to_string(),
			container: "cmaf".to_string(),
		}
		.into()),
		other => Err(Error::UnsupportedContainer {
			kind,
			name: name.to_string(),
			container: crate::error::container_kind(other),
		}
		.into()),
	}
}

/// AV1's av1C is optional in the catalog, so synthesize one from the codec struct and the
/// enhanced SequenceStart tag always has a config record.
fn fallback_description(config: &hang::catalog::VideoConfig) -> Option<Bytes> {
	match (&config.codec, config.description.as_ref()) {
		(VideoCodec::AV1(av1), None) => Some(Bytes::copy_from_slice(&av1c_bytes(av1))),
		_ => None,
	}
}

fn video_flavor(config: &hang::catalog::VideoConfig) -> crate::Result<Flavor> {
	match &config.codec {
		VideoCodec::H264(_) => Ok(Flavor::Avc),
		VideoCodec::H265(_) => Ok(Flavor::Hevc),
		VideoCodec::AV1(_) => Ok(Flavor::Av1),
		VideoCodec::VP9(_) => Ok(Flavor::Vp9),
		other => Err(Error::UnsupportedVideoCodec(other.to_string()).into()),
	}
}

fn audio_flavor(config: &hang::catalog::AudioConfig) -> crate::Result<Flavor> {
	match &config.codec {
		AudioCodec::AAC(_) => Ok(Flavor::Aac),
		AudioCodec::Mp3 => Ok(Flavor::Mp3),
		AudioCodec::Opus => Ok(Flavor::Opus),
		AudioCodec::Ac3 => Ok(Flavor::Ac3),
		AudioCodec::Ec3 => Ok(Flavor::Eac3),
		other => Err(Error::UnsupportedAudioCodec(other.to_string()).into()),
	}
}

/// The frame's presentation time on the tag clock, `shift` milliseconds past its own.
fn frame_timestamp_ms(frame: &Frame, shift: u32) -> crate::Result<u32> {
	u32::try_from(frame.timestamp.as_millis()?)
		.ok()
		.and_then(|pts| pts.checked_add(shift))
		.ok_or_else(|| Error::TimestampRange.into())
}

fn composition_time(pts: u32, dts: u32) -> crate::Result<i32> {
	let cts = i64::from(pts) - i64::from(dts);
	i32::try_from(cts)
		.ok()
		.filter(|cts| (-0x80_0000..=0x7f_ffff).contains(cts))
		.ok_or_else(|| Error::CompositionTimeRange.into())
}

fn write_i24(out: &mut BytesMut, value: i32) -> crate::Result<()> {
	if !(-0x80_0000..=0x7f_ffff).contains(&value) {
		return Err(Error::CompositionTimeRange.into());
	}
	out.put_slice(&(value as u32).to_be_bytes()[1..]);
	Ok(())
}

/// Append an enhanced-RTMP video `SequenceStart` tag body: ex-header + FourCC +
/// the codec config record.
fn ex_video_sequence_start(body: &mut BytesMut, fourcc: &[u8; 4], config: &[u8]) {
	body.put_u8(VIDEO_EX_HEADER | (FRAME_TYPE_KEY << 4) | VIDEO_PACKET_SEQUENCE_START);
	body.put_slice(fourcc);
	body.put_slice(config);
}

/// Append an enhanced-RTMP multitrack `SequenceStart` tag body (a single
/// `OneTrack` record): ex-header + multitrack framing + FourCC + track id + the
/// codec config record. `tag_type` selects the video vs audio ex-header byte.
fn ex_multitrack_sequence_start(body: &mut BytesMut, tag_type: u8, fourcc: &[u8; 4], track_id: u8, config: &[u8]) {
	if tag_type == TAG_VIDEO {
		body.put_u8(VIDEO_EX_HEADER | (FRAME_TYPE_KEY << 4) | VIDEO_PACKET_MULTITRACK);
		body.put_u8((MULTITRACK_ONE_TRACK << 4) | VIDEO_PACKET_SEQUENCE_START);
	} else {
		body.put_u8((AUDIO_FORMAT_EX << 4) | AUDIO_PACKET_MULTITRACK);
		body.put_u8((MULTITRACK_ONE_TRACK << 4) | AUDIO_PACKET_SEQUENCE_START);
	}
	body.put_slice(fourcc);
	body.put_u8(track_id);
	body.put_slice(config);
}

/// Build a minimal `AV1CodecConfigurationRecord` (av1C) from the catalog AV1
/// struct, with an empty `configOBUs` (the sequence header is carried in band).
fn av1c_bytes(av1: &AV1) -> [u8; 4] {
	let high_bitdepth = av1.bit_depth >= 10;
	let twelve_bit = av1.bit_depth >= 12;
	[
		0x81, // marker (1) + version (1)
		((av1.profile & 0x07) << 5) | (av1.level & 0x1f),
		((av1.tier == hang::catalog::Tier::High) as u8) << 7
			| (high_bitdepth as u8) << 6
			| (twelve_bit as u8) << 5
			| (av1.mono_chrome as u8) << 4
			| (av1.chroma_subsampling_x as u8) << 3
			| (av1.chroma_subsampling_y as u8) << 2
			| (av1.chroma_sample_position & 0x03),
		0x00, // no initial presentation delay
	]
}
