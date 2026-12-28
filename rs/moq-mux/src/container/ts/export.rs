//! MPEG-TS muxer.
//!
//! [`Export`] subscribes to a MoQ broadcast and produces MPEG-TS: PAT/PMT program
//! tables and PES packets, packetized into 188-byte TS packets, with a PCR on a
//! fixed media-time grid. Output is sliced on that grid rather than per media
//! frame. Each slot opens with its PCR, followed by the bytes scheduled in it.
//! At a multiplex rate the PCR rides the adaptation field
//! of the clock PID's packet when one can open the slot; otherwise it takes an
//! adaptation-field-only packet of its own. With a delay, each [`Frame`] is
//! released and stamped at its first packet's time within the slot.
//! Video is carried as Annex-B, audio as ADTS AAC.
//!
//! Every frame is muxed a fixed delay after its release time, its decode time less its
//! send-ahead ([`Export::new`]), so tracks interleave in one order whatever the
//! arrival skew between them, and the output keeps the source's pace.
//!
//! Video flows through `ExportSource`, which normalizes every H.264/H.265
//! source to length-prefixed NALU plus a resolved avcC/hvcC (parsing the
//! parameter sets out of an Annex-B bitstream, or taking the catalog
//! `description` for a length-prefixed one). The muxer then does one
//! length-prefixed -> Annex-B conversion, re-injecting the parameter sets as
//! inline NALs on every keyframe. CMAF tracks are rejected with a clear error.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::task::{Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig, Container, VideoCodec, VideoConfig};
use mpeg2ts::es::StreamId;
use mpeg2ts::es::StreamType;
use mpeg2ts::time::Timestamp as TsTimestamp;
use mpeg2ts::ts::payload::{Bytes as TsBytes, Pat, Pes, Section};
use mpeg2ts::ts::{
	AdaptationField, ContinuityCounter, Pid, ProgramAssociation, TransportScramblingControl, TsHeader, TsPacket,
	TsPacketWriter, TsPayload, VersionNumber, WriteTsPacket,
};

use moq_net::Timestamp;
use rustc_hash::FxHashMap;

use super::catalog::Catalog as _;
use super::error::{Context, Error, Result, bail_unsupported, ensure, ensure_supported, malformed, unsupported};
use crate::catalog::Stream;
use crate::catalog::hang::Catalog;
use crate::codec::annexb::InBandCodec;
use crate::codec::video::{CatalogTiming, Hrd, Reorder};
use crate::codec::{aac, annexb, opus};
use crate::container::consumer::Event;
use crate::container::declared::{DeclaredClock, Floor};
use crate::container::decode::{Bound, DecodeClock, MAX_REORDER, MAX_REORDER_SPAN, Settle};
use crate::container::name::{Name, Names};
use crate::container::{ExportSource, Frame};
use crate::jitter::{self, Arrival, Push};

use super::adts;
use super::catalog;
use super::psi;
use super::release::{Spread, poll_deadline};
use super::schedule::{self, Buffer, Pace, Schedule};

mod select;
pub use select::{TrackFilter, TrackKind};

/// How far behind the source an [auto delay](Export::with_auto_delay) runs past what the catalog
/// declares, for the send-ahead that comes out of the delay, network variation and uneven polling.
const MARGIN: Duration = Duration::from_secs(1);
/// PID of the single program's PMT.
const PMT_PID: u16 = 0x1000;
/// First elementary-stream PID; each track gets the next one.
const FIRST_ES_PID: u16 = 0x1001;
/// Re-emit PAT/PMT at least this often (wall-clock of the media) for tune-in.
pub(super) const PSI_INTERVAL: Duration = Duration::from_millis(500);
/// The cadence of changed SI snapshots, bounding how fast a revising publisher
/// can make the mux re-emit its tables. Clock revisions use an absolute grid;
/// ordinary SI measures from the last emission. The import side
/// debounces its own snapshot cuts (`si::DEBOUNCE`), but export consumes any
/// catalog-named snapshot track, so the bound cannot live only there; this one is
/// enforced on the media timeline. Clamped to the entry's own interval, so a
/// table asking for faster repetition than this still gets it.
const SI_REVISION_INTERVAL: Duration = Duration::from_secs(1);
/// Emit a PCR on every crossing of this media-time grid ([`Schedule`]).
/// TR 101 290 V1.4.1 flags a gap over 100 ms; broadcast muxes emit every 25-40 ms.
pub(super) const PCR_INTERVAL: Duration = Duration::from_millis(25);
// Every leading frame a declared clock steps back from its group fits the schedule's lead.
const _: () = assert!(schedule::LEAD.as_nanos() * 90_000 / 1_000_000_000 >= MAX_REORDER as u128);
/// The earliest DTS the schedule carries, in signed 90 kHz ticks: the longest reorder span before
/// the timeline's zero, where a declared group's leading frames may decode.
const EARLIEST_DTS: Floor = Floor::At(-(MAX_REORDER as i128));
/// A null packet: PID 0x1FFF, payload only, all stuffing. Its continuity counter
/// is don't-care (ISO 13818-1), so one template serves every one.
pub(super) const NULL_PACKET: [u8; TsPacket::SIZE] = {
	let mut packet = [0xff; TsPacket::SIZE];
	packet[0] = 0x47;
	packet[1] = 0x1f;
	packet[2] = 0xff;
	packet[3] = 0x10;
	packet
};
/// Upper bound on an accepted multiplex rate, in bits per second: far above any
/// broadcast contribution multiplex, while bounding one slot's null allocation
/// to a few megabytes.
const MAX_MUX_RATE: u64 = 1_000_000_000;
/// Default catalog padding ceiling, based on the DVB-ASI 270 Mb/s line rate.
pub const DEFAULT_MAX_MUX_RATE: u64 = 270_000_000 * 8 / 10 * 188 / 190;

/// The slowest multiplex an export pads to: two packets a slot, the clock's and one more, or what
/// it carries would never go out.
const MIN_MUX_RATE: u64 = 2 * schedule::PACKET;

/// The multiplex a source that recorded `rate` is padded to: a packet a slot more, for the
/// export's own framing, and at least [`MIN_MUX_RATE`]. Every slot carries a clock, and a PES
/// holds no more than the decoder buffer, where a source may clock only each PES and pack more:
/// FFmpeg's default audio has no nulls and a clock only every 186 ms, so its recorded rate has no
/// room for either.
fn padded(rate: u64) -> u64 {
	rate.saturating_add(schedule::PACKET).max(MIN_MUX_RATE)
}

/// The multiplex a padded export needs when its delay is too short to send audio a slot ahead:
/// each slot then carries the AAC its own decode times hold, beside a clock and tables. Sent
/// further ahead, the audio spreads over slots and needs no floor.
///
/// A slot holds as many frames as its span at the sample rate allows (three at 96 kHz), each
/// counted as its own PES with its own ADTS header and its first packet flagging random access,
/// as a group's first frame does, as a zero delay sends them. A frame is as large
/// as the catalog's `bitrate` makes the average one, when declared, or the largest the export has
/// read, so the floor rises as frames arrive.
struct AudioFloor {
	/// The padded catalog rate, which the floor only raises.
	rate: u64,
	renditions: Vec<FloorRendition>,
}

/// An AAC rendition an [`AudioFloor`] sizes.
struct FloorRendition {
	name: Name,
	/// The average raw frame its declared bitrate gives.
	declared: u64,
	/// The explicit program config element repeated on the first frame after PAT/PMT, if any.
	pce: u64,
	/// Whether observed frames already carry an ADTS header (`Kind::Adts`).
	adts_framed: bool,
	/// The decoder buffer no raw frame outgrows.
	size: u64,
	/// The most frames whose decode times one slot spans.
	per_slot: u64,
}

impl AudioFloor {
	fn new(rate: u64, catalog: &Catalog<impl catalog::Catalog>, names: &mut Names) -> Self {
		let renditions = catalog
			.audio
			.renditions
			.iter()
			.filter(|(_, config)| matches!(config.codec, AudioCodec::AAC(_)))
			.filter_map(|(name, config)| {
				let kind = audio_kind(config, name).ok()?;
				// The catalog is untrusted: no frame outgrows the decoder buffer that holds it.
				let size = audio_buffer(config, &kind).size? as u64;
				let (pce, adts_framed) = match &kind {
					Kind::Aac { config, .. } => (config.program_config.as_ref().map_or(0, Bytes::len) as u64, false),
					Kind::Adts { .. } => (0, true),
					_ => return None,
				};
				let declared = config.bitrate.map_or(0, |bitrate| {
					(bitrate / 8).saturating_mul(1024) / u64::from(config.sample_rate.max(1))
				});
				// A frame codes 1024 samples (HE-AAC's core at half its rate, so fewer frames).
				let span = PCR_INTERVAL.as_nanos() as u64;
				let per_slot = span.saturating_mul(u64::from(config.sample_rate)) / (1024 * 1_000_000_000) + 1;
				Some(FloorRendition {
					name: names.intern(name),
					declared,
					pce,
					adts_framed,
					size,
					per_slot,
				})
			})
			.collect();
		Self { rate, renditions }
	}

	/// The rate with the largest frame each rendition has read, through `largest`.
	fn rate(&self, largest: impl Fn(&Name) -> u64) -> u64 {
		let packets: u64 = self
			.renditions
			.iter()
			.map(|rendition| {
				let observed = largest(&rendition.name);
				let framed = match rendition.adts_framed {
					true => {
						let declared = if rendition.declared > 0 {
							rendition.declared.min(rendition.size) + adts::MIN_HEADER_LEN as u64
						} else {
							0
						};
						let observed = observed.min(rendition.size + adts::MIN_HEADER_LEN as u64);
						declared.max(observed)
					}
					false => match rendition.declared.max(observed) {
						0 => 0,
						raw => raw.saturating_add(rendition.pce).min(rendition.size) + adts::MIN_HEADER_LEN as u64,
					},
				};
				match framed {
					0 => 0,
					framed => {
						let pes = framed + (PES_PREFIX_LEN + PES_OPTIONAL_LEN + FLAGS_FIELD_LEN) as u64;
						pes.div_ceil(schedule::PAYLOAD as u64)
							.saturating_mul(rendition.per_slot)
					}
				}
			})
			.fold(0, u64::saturating_add);
		let floor = match packets {
			0 => 0,
			packets => packets
				.saturating_add(3)
				.saturating_mul(schedule::PACKET)
				.min(MAX_MUX_RATE),
		};
		self.rate.max(floor)
	}
}

/// Subscribe to a broadcast and produce an MPEG-TS byte stream.
///
/// Use [`poll_next`](Self::poll_next) to pull runs of TS packets paced on the PCR grid. The
/// leading PAT/PMT rides on the first frame (so it inherits a real timestamp), and
/// is re-emitted at video keyframes and periodically for mid-stream tune-in. SI and
/// whole PES or sections wait until a PCR interval has followed it, since a reader
/// places them on the program clock and the PMT is what names it.
/// Returns `None` once the catalog ends and its media drains. Finishing only the media
/// tracks keeps it waiting for catalog updates. A publisher that leaves instead fails the
/// export with its cause once what was already buffered has gone out on schedule.
///
/// A rendition the catalog moves to another track (a new `track` or `broadcast`) goes on out
/// of its PID from the new track's first sync frame past what was read, when the PMT can
/// announce it unchanged; one that goes back in time fails the export.
pub struct Export<S: Stream>
where
	S::Ext: catalog::Catalog,
{
	program: Program<S>,
	/// The catalog sizes the delay until the first program's tables are built.
	auto: bool,
	/// A program's tables were built, so the delay is fixed.
	anchored: bool,
	jitter: jitter::Buffer<TrackKey, Queued>,
	held: Option<jitter::Ready<TrackKey, Queued>>,
	pending: Option<Box<Program<S>>>,
	next_program: u64,
	active_program: u64,
	follow_until: Option<kio::clock::Instant>,
	follow_timer: Option<std::pin::Pin<Box<kio::clock::Sleep>>>,
	/// When a read last found nothing more due: the output had caught up then ([`Self::shed`]).
	caught_up: Option<kio::clock::Instant>,
	/// The current slot, whose bytes may leave across several reads.
	spread: Option<(Spread, Tally)>,
}

#[derive(Clone, Copy)]
enum RateHandoff {
	Settled,
	/// The clock must show fresh headroom before we can key audio earlier.
	WaitingForSpare {
		next_epoch: u64,
		stalled_windows: u8,
		/// The wait was logged, once for the handoff.
		warned: bool,
	},
	/// Tables can switch in this wire slot, after all old keys are due.
	Draining {
		from: u128,
	},
}

/// Input and mux state belonging to one publisher identity. The release clock
/// stays on the export so a replacement cannot discard the program still playing.
struct Program<S: Stream>
where
	S::Ext: catalog::Catalog,
{
	id: u64,
	expected: Vec<TrackKey>,
	expected_changed: bool,
	source: crate::Source,
	/// Kept once read no further, for its format, which a follower subscribes a return with,
	/// until a follow runs out on it: a replacement is then selected, and the subscription goes.
	catalog: Option<S>,
	/// A snapshot arrived on `catalog` since it was subscribed.
	cataloged: bool,
	filters: Vec<TrackFilter>,
	feed: Feed,
	/// The identity of the broadcast being exported, `None` for one not resolved through an
	/// origin.
	identity: Option<moq_net::Identity>,
	/// The PMT `version_number` the program's first tables go out at, advanced by each switch to
	/// another identity so a demux that caches tables by version reads the new ones.
	version: VersionNumber,
	/// The PAT's, advanced by each switch alike.
	pat_version: VersionNumber,
	/// After a switch to another identity, the PIDs whose first packet is queued flagging the
	/// break. `None` for an export that never switched.
	flagged: Option<HashSet<u16>>,
	/// How long after its decode time each frame goes out.
	delay: Duration,
	/// Jitter-buffer generation of the program being muxed; a newer one rewinds it.
	generation: u64,

	names: Names,
	tracks: HashMap<Name, Track>,
	/// SI muxed with frames still packed, which rides ahead of the next unit queued, so it
	/// goes out in the order it was written.
	tables: Vec<u8>,
	/// What [`Self::tables`] hold of their tracks' budgets.
	tables_held: Vec<schedule::Charge>,
	/// The program tables are due ahead of the next unit queued.
	psi_due: bool,
	/// The program tables changed, so the next frame muxed is a tune-in point that leads with them.
	revised: bool,
	/// The next continuity counter per PID, numbered as packets go out.
	counters: FxHashMap<u16, u8>,
	/// PMT program-level descriptors captured on import, re-emitted in the PMT.
	program_descriptors: Vec<catalog::Descriptor>,
	/// Transport/service identity captured on import, used to rebuild a consistent
	/// PAT/PMT. `None` for a media-only source, so a minimal identity is synthesized.
	program: Option<catalog::Program>,
	/// Standalone SI subscriptions, keyed by `(PID, table_id)` from the catalog's
	/// `mpegts.si` map. Each reduces its snapshot track into the section set
	/// re-emitted verbatim on its PID at its own cadence. Opaque: export never
	/// parses a table it carries.
	si: BTreeMap<(u16, u8), SiTrack>,
	/// Last muxed media time, including audio that continues past the final video picture.
	last_pts: Option<Timestamp>,
	/// The last video PTS. The importer stamps SI on the video clock even when audio follows it,
	/// and on the audio or PCR clock only in a program without video.
	video_pts: Option<Timestamp>,
	/// The schedule's clock at the last returned run ([`Export::clock`]), shared by its trailing SI
	/// frame.
	last_output: Option<Timestamp>,
	/// The trailing SI flush ran (once, just before end of stream).
	si_flushed: bool,

	/// Program tables, built once the track layout is known and revised as it changes.
	psi: Option<Psi>,
	/// Media timestamp of the last PAT/PMT emission ([`due`]).
	last_psi: Option<Timestamp>,
	/// Program generation being muxed; source counters are local to each rendition.
	epoch: u64,
	/// Generation of the last returned frame, updated only at the output boundary.
	emitted_epoch: u64,
	pcr_discontinuity: bool,
	/// Lays the muxed packets onto the PCR grid.
	schedule: Schedule,
	/// Read each track from the oldest group the delay still reaches, rather than the live
	/// edge: a test exporting a broadcast it wrote whole.
	replay: bool,
	/// Wakes the export when the next slot or run is due on the jitter buffer's clock.
	slot_timer: Option<std::pin::Pin<Box<kio::clock::Sleep>>>,
	/// Output bytes ready to hand out, one frame per grid slot, each with what it tells
	/// [`Export::stats`] once returned.
	queue: VecDeque<(Frame, Tally)>,
	/// The slots still to lay behind [`Self::queue`], laid as it is read ([`Export::lay`]).
	laying: Option<Laying>,
	/// The rate to pad the output to with null packets, in bits per second: the
	/// builder override when set, else the catalog's recorded multiplex rate, else
	/// none and the output is unpadded ([`Schedule`]).
	mux_rate: Option<u64>,
	mux_rate_override: Option<u64>,
	/// Maximum catalog-driven padding rate.
	max_mux_rate: u64,
	max_mux_rate_warned: bool,
	/// Replaces a program whose output is already going out unpadded, so a rate waits for its
	/// first tables, before which video whose HRD outlasts the delay declines it ([`Self::decline_rate`]).
	joins_unpadded: bool,
	/// The rate the last program tables carried to the schedule, which pads to it from there.
	led_rate: Option<u64>,
	/// What a padded export too short to send audio ahead raises its rate to ([`AudioFloor`]).
	audio_floor: Option<AudioFloor>,
	handoff: RateHandoff,
	/// Tune-in point: the first video keyframe's timestamp, captured when the program
	/// tables are built. Non-video frames before it are dropped so the keyframe leads
	/// the stream.
	///
	/// MPEG-TS carries the H.264/H.265 parameter sets in-band on the keyframe (unlike
	/// RTMP/CMAF, which carry the codec config out-of-band in the header). On a
	/// mid-stream join the audio source can start over a second before the oldest
	/// cached video keyframe; emitting that lead audio first would bury the parameter
	/// sets behind an audio-only preamble, and a live decoder probing the stream gives
	/// up before it ever configures video. `None` until the tables are built, or once
	/// the program starts without video.
	video_start: Option<Timestamp>,
	/// The jitter buffer key of the first video frame out since `video_start` was set.
	/// A video track whose start group went stale starts at its next keyframe instead
	/// ([`jitter::Buffer`]). Other tracks wait while video can still start the program.
	video_out: Option<Timestamp>,
	/// Frames dropped before the jitter buffer: ahead of the first video keyframe, or of their
	/// codec config.
	trimmed: u64,
	disabled: crate::container::auto::Disabled<Name>,
	/// The first track retired with nothing written of what it read, which fails the export's end.
	empty: Option<Name>,
	/// Each elementary stream's access units and silence on the PCR returned ([`Export::stats`]).
	liveness: super::import::Liveness,
	/// Warns while the video is rotated.
	rotation: crate::container::rotation::Unsupported,
}

/// Settled slots still to be laid ([`Export::lay`]).
#[derive(Clone, Copy)]
struct Laying {
	/// The first slot a frame still to be muxed could be due in, `None` when nothing more is coming.
	known: Option<u128>,
	/// The program clock runs through slots without media.
	continuous: bool,
	/// Every source had ended when they settled, so a unit may go out late.
	ended: bool,
}

/// How many slots [`Export::lay`] keeps queued: the one going out, and the one after it, which it
/// is spread up to.
const LAID: usize = 2;

/// How many frames a track may have in the schedule, which goes over every unit it holds to lay a
/// slot. A frame enters only once it may go out, so the 10 s of video a receiver may hold at 300
/// frames a second fit.
const MAX_QUEUED: usize = 4_096;

struct Loss {
	tracks: Vec<(Name, crate::Error)>,
	since: kio::clock::Instant,
	timer: std::pin::Pin<Box<kio::clock::Sleep>>,
}

/// Where a program's input stands.
enum Feed {
	/// Reading catalog updates, possibly awaiting withdrawal of the last reader.
	Live(Option<Loss>),
	/// The publisher ended the catalog.
	Ended,
	/// The input stopped ([`Export::retire`]), with why the publisher left if it did, reported
	/// once the output it buffered has gone out.
	Retired(Option<crate::Error>),
}

/// What a queued output frame tells [`Export::stats`], applied only once the frame is
/// returned: a rewind drops the queue unwritten.
struct Tally {
	index: u128,
	/// The rate used to lay out this slot, before any tables in it take effect.
	pace: Option<Pace>,
	/// The frame's PCR in 27 MHz ticks.
	pcr: u64,
	/// The PID of each access unit whose packets begin in the frame.
	units: Vec<u16>,
	/// The last program tables to finish in the frame.
	tables: Option<Laid>,
	/// Charges ordered by how many packets need to go out to complete their unit.
	charges: schedule::Completions,
}

/// A video frame waiting on a decode clock, with the codec config it was read under.
type Held = (Pending, Option<Arc<Record>>);

/// What a track checks of the frames its inferred decode clock gives out after a return
/// mid-group.
///
/// Leaving flushes the clock, settling a DTS for every frame it held before the rest of the group
/// showed how far it reorders, so a frame read on after the return can be given a DTS past its
/// PTS. The first such frame cuts the rest of the group, counted as a cut group is. The check runs
/// on the DTS the clock actually gives out, so no prediction of the clock's settling can miss one.
/// The next keyframe drains the group before it, so the cut is settled by then, and a cut arms
/// recovery there: its leading pictures may reference what the cut dropped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Returned {
	/// Nothing to check.
	Settled,
	/// Each frame must decode no later than it presents, until a keyframe.
	Following,
	/// A frame did not: the rest of its group drops, until a keyframe, across returns too.
	Cut,
}

/// A frame read from its source.
struct Pending {
	frame: Frame,
	/// How many marker groups had declared a break in the track's timeline when the frame
	/// was read.
	restart: u64,
	/// How many times its playhead had jumped (a skipped group, or a restart) when the frame
	/// was read.
	skip: u64,
	/// How many of those jumps cut a group short ([`ExportSource::cuts`]).
	cut: u64,
	/// When it landed in this node's cache ([`moq_net::frame::Frame::created`]), so a stall
	/// that holds the export back too does not hide that it came late.
	arrived: kio::clock::Instant,
	/// When it was read.
	read: kio::clock::Instant,
	/// What its upstream delivery said of it, for the release clock.
	delivered: jitter::Delivered,
}

/// A frame waiting in the jitter buffer, with what it needs from the moment it was read.
struct Queued {
	frame: Frame,
	/// When the frame decodes on the schedule's timeline ([`on_schedule`]): its DTS, else its PTS.
	decode: Timestamp,
	/// Where the jitter buffer orders it ([`Track::release_key`]).
	key: Timestamp,
	/// Authored decode timestamp, as [`PesUnit::dts`].
	dts: Option<u64>,
	/// The avcC/hvcC the frame was read under, for video.
	record: Option<Arc<Record>>,
	/// The PES it may share ([`Track::pack_start`]).
	pes: Option<PesStart>,
	/// Counts its payload once the unit carrying it goes out.
	bill: moq_net::stats::Bill,
	/// What it holds of [`Track::budget`] once the jitter buffer let it go.
	held: schedule::Held,
}

/// The PES an audio frame may share ([`Track::pack_start`]): the place of its first frame on
/// the media timeline, and its [`Track::psi_slot`].
type PesStart = (u128, Option<u128>);

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct TrackKey {
	program: u64,
	name: Name,
}
impl TrackKey {
	fn new(program: u64, name: &Name) -> Self {
		Self {
			program,
			name: name.clone(),
		}
	}
}

struct Track {
	key: TrackKey,
	source: ExportSource,
	/// The first frame, held until the program tables are built.
	pending: Option<Pending>,
	/// When the source was subscribed. Nothing it delivers reached the export before then,
	/// however long the cache held it.
	subscribed: kio::clock::Instant,
	/// The latest frame arrival or observed loss, or the time the decode clock's timer found the
	/// frame held longest overdue, which settles frames held for their DTS.
	latest: kio::clock::Instant,
	/// The marker count the decode clock runs under.
	restart: u64,
	/// The marker, skip and cut counts of the sources the track read before this one, so the
	/// counts keep rising across a resubscription.
	base: (u64, u64, u64),
	/// How many unmarked steps back the track's timeline took ([`Self::steps_back`]), each
	/// counted as a marker of its own.
	steps: u64,
	/// The highest PTS read on the track's timeline, and the marker count it was read under.
	high: Option<(u64, Timestamp)>,
	read: Read,
	pid: u16,
	/// The PMT lists it until it fails or leaves the catalog and its last frame goes out.
	/// Its PID, kind and descriptors stay as listed.
	listed: bool,
	/// The catalog lists it.
	cataloged: bool,
	/// Frames released while its PID still carries the stream before it, which go out once
	/// that stream's last has.
	parked: VecDeque<Queued>,
	kind: Kind,
	/// PMT ES-level descriptors to re-announce, captured verbatim on import (language,
	/// registration, ...). Empty for non-TS sources; AC-3/E-AC-3 then synthesize one.
	descriptors: Vec<catalog::Descriptor>,
	/// Authors each video frame's DTS, holding the frames until it can, for a rendition that
	/// declares no `reorder`.
	clock: DecodeClock<Held>,
	/// The current group's clock, when its rendition declared `reorder` at the group's start.
	/// A trimmed leading picture holds its slot as `None`.
	declared: Option<DeclaredClock<Option<Held>>>,
	/// The source group that clock runs for.
	declared_group: Option<u64>,
	/// What the inferred clock's frames are checked for after a return mid-group.
	returned: Returned,
	/// Loss counter at the last read, excluding declared ends.
	recovery_gap: Option<u64>,
	/// Leading pictures below the recovery keyframe have unavailable references, and whether
	/// the track queued frames ahead of that keyframe, so dropping them leaves a hole.
	leading_floor: Option<(Timestamp, bool)>,
	/// The source's cut count at the last frame queued. A cut since clears what a track that
	/// has not started holds.
	held: Option<u64>,
	/// The source ended a group, cleanly or cut. The next group presents after every picture
	/// of this one, its leading pictures included, so the end settles each DTS the clock holds:
	/// waiting on the next group instead would make what this one delivered late behind a hole
	/// upstream. Settled once the source has nothing more right now, so a track's end, read
	/// with its last group's, still takes the end of the stream's settlement.
	settle: bool,
	/// The PTS of the last keyframe queued, which leading pictures present before.
	keyframe: Option<Timestamp>,
	/// The avcC/hvcC the last video frame was read under ([`Self::record`]).
	record: Option<Arc<Record>>,
	/// What the catalog and the SPS declare about the video's reordering.
	timing: Timing,
	/// The receiver's buffers for an audio or verbatim track; video's come from [`Timing`].
	buffer: Option<Buffer>,
	/// The tables lead a multiplex rate, so the schedule times each packet exactly ([`Self::fit`]).
	padded: bool,
	/// The audio frames muxed into a PES that has yet to go out.
	pack: Option<Pack>,
	/// The last frame's decode time, its jitter buffer key ([`Self::release_key`]) and the PES
	/// it may share.
	released: Option<(Timestamp, Timestamp, Option<PesStart>)>,
	/// The earliest next video DTS, inherited from the previous PID holder
	/// until this track queues its first video frame.
	decode_floor: Floor,
	/// The largest frame payload read, which sizes an [`AudioFloor`] and a [`Self::demand`].
	largest: usize,
	/// What its frames hold from the jitter buffer until the output carrying them has gone out,
	/// charged as they were there: payload and parameter sets, which a keyframe writes out in full.
	/// Each counts for a [`MAX_QUEUED`]th at least, and the SI muxed ahead of it on its own.
	budget: schedule::Budget,
	/// What its [`Self::parked`] frames hold, apart from [`Self::budget`], which they join as they
	/// join the schedule.
	waiting: schedule::Budget,
	/// How long the last frame muxed lasts, if it may share a PES ([`Self::samples`]).
	cadence: Option<Duration>,
	/// How far its program's schedule runs ahead of the media's timeline ([`Schedule::origin`]).
	origin: Duration,
}

/// Whether a track still reads its source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
	Live,
	/// Read to its end: the source ended, the program retired, or a track listed on its PID
	/// replaced it.
	Ended,
	/// The catalog withdrew it before listing. A return under the same name reads it on.
	Withdrawn,
	/// It no longer matches. A return must subscribe again after the buffered tail.
	Unselected,
	/// [`Export::follow`] left it on the ended broadcast. The returned catalog resubscribes it.
	Stale,
}

/// Shared program state needed while reading one track.
struct Input<'a> {
	waiting_for_header: bool,
	/// Trim on read only after video starts. Earlier audio can anchor the jitter clock.
	video_start: Option<Timestamp>,
	jitter: &'a mut jitter::Buffer<TrackKey, Queued>,
	/// Counts the frames dropped ahead of the tune-in point or their codec config.
	trimmed: &'a mut u64,
}

impl Track {
	/// A track reading `source` onto a schedule `origin` ahead of the media's timeline, its PID
	/// filled in by the catalog.
	fn new(source: ExportSource, kind: Kind, origin: Duration) -> Self {
		Self {
			key: TrackKey::default(),
			source,
			pending: None,
			subscribed: kio::clock::now(),
			latest: kio::clock::Instant::ZERO,
			restart: 0,
			base: (0, 0, 0),
			steps: 0,
			high: None,
			read: Read::Live,
			pid: 0,
			listed: false,
			cataloged: true,
			parked: VecDeque::new(),
			kind,
			descriptors: Vec::new(),
			clock: DecodeClock::default(),
			declared: None,
			declared_group: None,
			returned: Returned::Settled,
			recovery_gap: None,
			leading_floor: None,
			held: None,
			settle: false,
			keyframe: None,
			record: None,
			timing: Timing::default(),
			buffer: None,
			padded: false,
			pack: None,
			released: None,
			decode_floor: EARLIEST_DTS,
			largest: 0,
			budget: schedule::Budget::default(),
			waiting: schedule::Budget::default(),
			cadence: None,
			origin,
		}
	}

	/// Whether the track ended cleanly, or `None` where it owes the output nothing: a sparse track,
	/// such as SCTE-35, may only ever have had what a joiner is handed too late, and one the catalog
	/// or the track selection dropped may have had no time to start. A failed track keeps waiting
	/// for the catalog to move it.
	fn ended(&self, disabled: &crate::container::auto::Disabled<Name>) -> Option<bool> {
		match self.read {
			_ if disabled.contains(&self.key.name) || !self.continuous() => None,
			Read::Withdrawn | Read::Unselected => None,
			Read::Live | Read::Stale => Some(false),
			Read::Ended => Some(!self.failed()),
		}
	}

	/// Whether its source sends it throughout, rather than now and then as data.
	fn continuous(&self) -> bool {
		self.kind.class() != super::stats::Class::Data || self.buffer.is_some()
	}

	fn failed(&self) -> bool {
		self.read == Read::Ended && self.source.lost()
	}

	/// Whether its frames in the schedule hold as much as the jitter buffer lets a track hold.
	fn over_budget(&self) -> bool {
		self.budget.held() >= jitter::MAX_BYTES
	}

	/// The avcC/hvcC the source reads video under, parsed only when the source replaces it, since
	/// every frame needs it.
	fn record(&mut self, stream_type: StreamType) -> Result<Option<Arc<Record>>> {
		let Some(description) = self.source.description() else {
			return Ok(None);
		};
		// The record parsed last holds its buffer, so nothing else can have the same address.
		let parsed = self.record.as_ref().map(|record| record.description.as_ptr_range());
		if parsed != Some(description.as_ptr_range()) {
			self.record = Some(Arc::new(Record::parse(stream_type, description)?));
		}
		Ok(self.record.clone())
	}

	/// Queue a frame read from the source in the jitter buffer, once its decode time is known.
	///
	/// The decode clock runs here, as frames are read, because the deadline is on decode time:
	/// reordered video arrives in decode order with PTS 0, 120, 40, 80, so a PTS deadline would
	/// strand a B-frame behind its reference or send it first.
	fn queue(&mut self, name: &Name, pending: Pending, jitter: &mut jitter::Buffer<TrackKey, Queued>) -> Result<()> {
		if pending.restart != self.restart {
			// A marker declared a break in the timeline, or it stepped back unmarked
			// ([`Self::steps_back`]), so the decode clock restarts too, and the last keyframe,
			// on the timeline left behind, no longer marks what leads it.
			self.release(name, jitter, true)?;
			self.restart = pending.restart;
			self.decode_floor = EARLIEST_DTS;
			self.clock = DecodeClock::default();
			// The step changes the timeline, not the group's declared reorder bound.
			self.declared = self.declared.take().map(DeclaredClock::restart);
			self.keyframe = None;
			self.leading_floor = None;
			self.returned = Returned::Settled;
		}
		let Kind::Video(stream_type) = self.kind else {
			return self.push(name, pending, None, 0, None, jitter);
		};
		let record = self.record(stream_type)?;
		// The group a return read on in ends here, so whether it was cut is settled first.
		let mut cut = false;
		if pending.frame.keyframe && self.returned != Returned::Settled {
			self.release(name, jitter, true)?;
			cut = std::mem::replace(&mut self.returned, Returned::Settled) == Returned::Cut;
		}
		// A declared endpoint increments both counters; only delivery loss arms recovery, as does
		// a cut, whose skip the frames it dropped were read under.
		let gap = pending.skip.saturating_sub(pending.restart);
		let recover = self.recovery_gap.replace(gap).is_none_or(|previous| previous != gap) || cut;
		if pending.frame.keyframe {
			let ahead = self.held == Some(pending.cut) || cut;
			self.leading_floor = recover.then_some((pending.frame.timestamp, ahead));
		}
		let leading = self
			.leading_floor
			.is_some_and(|(floor, _)| pending.frame.timestamp < floor)
			&& !radl(record.as_deref(), &pending.frame);
		if let Some((_, ahead)) = self.leading_floor
			&& leading
		{
			jitter.lose(&self.key, ahead);
			// It still takes its slot, so the group's other frames decode where they do on an
			// exporter that kept it.
			return match &mut self.declared {
				Some(clock) => {
					clock.push(None, to_ticks(pending.frame.timestamp)?, pending.frame.timestamp)?;
					self.release(name, jitter, false)
				}
				None => Ok(()),
			};
		}
		self.held = Some(pending.cut);
		if pending.frame.keyframe {
			self.timing.describe(stream_type, &self.source, name);
			// A group decodes on its own clock at the depth its rendition declares now. The
			// inferred clock spans groups, so it is only flushed when a declaration replaces it.
			let depth = self.timing.reorder;
			if self.declared.is_some() || depth.is_some() {
				self.release(name, jitter, true)?;
			}
			let prior = self.declared.take();
			self.declared = depth.map(|depth| DeclaredClock::after(prior, depth));
			// The frame was just read, or is the first, held while the source read no further.
			self.declared_group = self.source.group();
		}
		let source = pending.frame.timestamp;
		let pts = to_ticks(source)?;
		let (arrived, bytes) = (pending.arrived, held_bytes(&pending.frame, record.as_deref()));
		let item = (pending, record);
		match &mut self.declared {
			Some(clock) => clock.push(Some(item), pts, source)?,
			None => self.clock.push(item, pts, arrived, bytes),
		}
		self.release(name, jitter, false)
	}

	/// Count a frame that steps the track's timeline back with no marker as a marker of its own,
	/// where a reorder bound proves no valid reordering explains it.
	///
	/// Audio presents in decode order, so any frame below one read before it is out of order.
	/// Video reorders within only the catalog `reorder` its rendition declares, so the frame must
	/// also follow more frames than that in presentation order ([`DeclaredClock::reorders_past`]),
	/// unless it is a keyframe, which presents after every frame of the groups before it. Video
	/// that declares none is left as it is: its decode clock infers reordering from the
	/// timestamps, so nothing tells a step back from a reorder deeper than any it has seen, and a
	/// guess would restart a healthy stream.
	///
	/// The jitter buffer would not see the step: the group's declared clock would refuse the frame
	/// and fail the export, and audio with slack left would decode before the frames ahead of it
	/// on the same clock, which the output's buffers cannot carry. As a marker, the step restarts
	/// the decode clock and opens a new generation, as one the source declared would. A placed
	/// frame's timestamp is its arrival rather than its decode time, so it never steps.
	fn steps_back(&mut self, pending: &mut Pending) {
		if self.kind.placed() {
			return;
		}
		let pts = pending.frame.timestamp;
		let high = (self.high).and_then(|(restart, high)| (restart == pending.restart).then_some(high));
		// A keyframe presents after every frame of the groups before it (its leading pictures
		// present before it but trail it in decode order), which a short group's clock, holding
		// no more than the depth frames, cannot tell. The catalog's depth decides, since a rebind
		// leaves no clock until the keyframe opens one.
		let stepped = high.is_some_and(|high| pts < high)
			&& match self.kind {
				Kind::Video(_) if pending.frame.keyframe => self.timing.reorder.is_some(),
				Kind::Video(_) => (self.declared)
					.as_ref()
					.is_some_and(|clock| to_ticks(pts).is_ok_and(|ticks| clock.reorders_past(ticks))),
				_ => true,
			};
		if stepped {
			tracing::debug!(track = %self.key.name, ?pts, ?high, "unmarked step back; restarting the timeline");
			self.steps += 1;
			pending.restart += 1;
			pending.skip += 1;
		}
		let high = high
			.filter(|_| !stepped)
			.map_or(pts, |high| crate::container::later(high, pts));
		self.high = Some((pending.restart, high));
	}

	/// Read within the jitter window, or hold the first frame until the program tables are built.
	///
	/// Returns the track's own failure, which ended it, apart from the export's errors: the
	/// export decides whether it outlives that ([`Export::survive`]).
	fn fill(
		&mut self,
		name: &Name,
		waiter: &kio::Waiter,
		input: &mut Input<'_>,
	) -> crate::Result<Option<crate::Error>> {
		if self.key.name.is_empty() {
			self.key.name = name.clone();
		}
		if self.pending.is_some() || self.read != Read::Live {
			return Ok(None);
		}
		let is_video = matches!(self.kind, Kind::Video(_));
		// A placed frame is judged at release, against the keyframe's departure ([`Export::leads_video`]).
		let aligned = !is_video && !self.kind.placed();
		let mut lost = None;
		// The source has nothing more to read right now, rather than more held back for room.
		let mut silent = false;
		loop {
			// What the schedule sends makes room, on the timer of the slot that does. A default
			// multiplex at its ceiling holds less over the longest a level's CPB reaches.
			if !input.waiting_for_header
				&& (input.jitter.full(&self.key, waiter)
					|| self.budget.held() + self.waiting.held() >= jitter::MAX_BYTES)
			{
				let _ = self.source.poll_received(waiter);
				break;
			}
			let event = match self.source.poll_event(waiter) {
				// The track failed: it ends like a finished one, and the export decides whether that
				// ends it too ([`Export::survive`]).
				Poll::Ready(Err(err)) if self.source.lost() => {
					self.read = Read::Ended;
					lost = Some(err);
					break;
				}
				event => event?,
			};
			match event {
				Poll::Ready(Some(Event::Frame { frame, arrived })) => {
					self.largest = self.largest.max(frame.payload.len());
					if is_video && frame.keyframe && input.waiting_for_header {
						tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "keyframe", now = ?kio::clock::now(), program = self.key.program, ?arrived);
					}
					let arrived = arrived.max(self.subscribed);
					// The frame settles what its group's end left held, so they are ready as it lands.
					self.latest = self.latest.max(arrived);
					if std::mem::take(&mut self.settle) && !input.waiting_for_header {
						self.release(name, input.jitter, true)?;
					}
					// A track waits for its codec config before the PMT can list it.
					if (input.waiting_for_header || !self.listed) && !self.source.header_ready() {
						*input.trimmed += 1;
						continue;
					}
					// Media is timed: a scale-less track's unscaled key has no time to mux at. Refused
					// here, so every frame the exporter holds has one (see [`nanos`]).
					if frame.timestamp.scale().is_none() {
						return Err(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch).into());
					}
					let mut pending = Pending {
						frame,
						restart: self.base.0 + self.source.markers() + self.steps,
						skip: self.base.1 + self.source.skips() + self.steps,
						cut: self.base.2 + self.source.cuts(),
						arrived,
						read: kio::clock::now(),
						delivered: self.source.take_heard(),
					};
					self.steps_back(&mut pending);
					// A new timeline must reach the reset before tune-in alignment can drop it.
					if let Some(start) = input.video_start
						&& aligned && pending.restart == self.restart
						&& pending.frame.timestamp < start
					{
						*input.trimmed += 1;
						continue;
					}
					if input.waiting_for_header {
						self.pending = Some(pending);
						break;
					}
					self.queue(name, pending, input.jitter)?;
				}
				// A cut settles what the decode clock holds of the group it left short now, not with
				// the next group, which may arrive after those frames were due, or with the stream's end.
				Poll::Ready(Some(Event::Cut { observed })) => {
					self.latest = self.latest.max(observed);
					self.settle = input.waiting_for_header;
					// The source may return to read on in the group it cut, as a departure would.
					if !input.waiting_for_header {
						self.depart(name, input.jitter)?;
					}
				}
				Poll::Ready(Some(Event::GroupEnd)) => self.settle = true,
				Poll::Ready(Some(Event::FrameEnd { .. })) => {}
				Poll::Ready(None) => {
					self.read = Read::Ended;
					break;
				}
				Poll::Pending => {
					if std::mem::take(&mut self.settle) && !input.waiting_for_header {
						self.release(name, input.jitter, true)?;
					}
					silent = true;
					break;
				}
			}
		}
		// A silent source reads no later arrival to settle what its clock holds, so its timer does.
		if silent && !input.waiting_for_header {
			let bound = self.timing.bound();
			while let Poll::Ready(now) = self.clock.poll_overdue(bound, input.jitter.delay(), waiter) {
				self.latest = self.latest.max(now);
				self.release(name, input.jitter, false)?;
			}
		}
		// Nothing more can come in below the frames still held for their DTS. A lost source may
		// still return mid-group.
		if self.read == Read::Ended && !input.waiting_for_header {
			match lost {
				Some(_) => self.depart(name, input.jitter)?,
				None => self.release(name, input.jitter, true)?,
			}
		}
		Ok(lost)
	}

	/// The samples an audio frame of `payload` lasts and their rate, if it may share a PES with
	/// the frames around it: one whole frame of audio whose receiver removes each frame from
	/// its buffer at the frame's own decode time.
	fn samples(&self, payload: &[u8]) -> Option<(u64, u32)> {
		let parse = match &self.kind {
			Kind::Aac { config, .. } => return (config.sample_rate > 0).then_some((1024, config.sample_rate)),
			Kind::Adts { .. } => {
				let header = adts::Header::parse(payload).ok()?;
				return Some((1024 * u64::from(header.blocks), header.sample_rate));
			}
			Kind::Mp2 { .. } => crate::codec::mp2::parse_header,
			Kind::Ac3 => crate::codec::ac3::parse_header,
			Kind::Eac3 => crate::codec::eac3::carried_header,
			_ => return None,
		};
		let header = parse(payload).ok()?;
		(header.len == payload.len() && header.sample_rate > 0 && header.samples > 0)
			.then_some((header.samples, header.sample_rate))
	}

	/// The receiver's buffers for the track's PID, if the T-STD gives it any.
	fn buffer(&self) -> Option<Buffer> {
		match self.kind {
			Kind::Video(_) => self.timing.buffer(self.padded),
			_ => self.buffer,
		}
	}

	/// The bytes a PES of the track has for its frames, and how many frames of `len` bytes, each
	/// `frame` nanoseconds long, that holds: B holds the PES header with the frames (ISO 13818-1
	/// 2.4.2.3), unpadded beside the frames of the PES before it that decode after its slot opens.
	///
	/// An unpadded schedule times a slot's packets only to the slot, and a PES goes out in the
	/// slot its last byte is due by, which opens up to two slots and the drain ahead of its first
	/// frame's decode; a PES filling B whole could only go out within one frame of it. Padded, the
	/// schedule times each packet and sends it in that frame.
	fn fit(&self, len: usize, frame: u128) -> (usize, u128) {
		let behind = match self.padded {
			true => 0,
			false => (2 * PCR_INTERVAL + self.drain()).as_nanos() / frame.max(1),
		};
		let size = self
			.buffer()
			.and_then(|buffer| buffer.size)
			.unwrap_or(0)
			.saturating_sub(PES_PREFIX_LEN + PES_OPTIONAL_LEN)
			.saturating_sub(usize::try_from(behind).unwrap_or(usize::MAX).saturating_mul(len))
			.min(usize::from(u16::MAX) - PES_OPTIONAL_LEN);
		(size, (size / len.max(1)).max(1) as u128)
	}

	/// The most the track asks of a multiplex padded under `delay` with its audio keyed as now, a
	/// PCR riding each slot of its PESs if it is the `clock`. `None` for one whose coming frames
	/// may outgrow those read, or which its decoder buffer may hold back past its first slot.
	fn demand(&self, delay: Duration, clock: bool) -> Option<schedule::Demand> {
		// These code every frame at the stream's bitrate, where AAC and Opus frames swing.
		if !matches!(self.kind, Kind::Mp2 { .. } | Kind::Ac3 | Kind::Eac3) || self.largest == 0 {
			return None;
		}
		let frame = self.cadence.filter(|frame| !frame.is_zero())?;
		let buffer = self.buffer()?;
		let slots = schedule::ahead(Some(&buffer), schedule::slot(delay.as_nanos())) + 1;
		let room = buffer
			.size?
			.checked_sub(PES_PREFIX_LEN + PES_OPTIONAL_LEN)?
			.min(usize::from(u16::MAX) - PES_OPTIONAL_LEN);
		let fit = (room / self.largest).max(1) as u128;
		let spans = ((delay / 2).as_nanos() / frame.as_nanos() + 1).min(fit);
		// Whole PESs of earlier frames may still sit in B as this one starts to arrive.
		let span = (slots + 1) * PCR_INTERVAL.as_nanos();
		let held = span.div_ceil(frame.as_nanos()) + spans;
		if held * self.largest as u128 > room as u128 {
			return None;
		}
		let pcrs = if clock { slots as usize * PCR_FIELD_LEN } else { 0 };
		// A PES is cut at each multiple of the frames B holds, and of those half the delay spans
		// within it ([`Self::pack_start`]), so the last before B's multiple may be shorter.
		let pes = |frames: u128| {
			let bytes = frames as usize * self.largest + PES_PREFIX_LEN + PES_OPTIONAL_LEN + FLAGS_FIELD_LEN + pcrs;
			(bytes.div_ceil(schedule::PAYLOAD) as u128, frames * frame.as_nanos())
		};
		let cycle = (0..fit)
			.step_by(spans as usize)
			.map(|at| pes(spans.min(fit - at)))
			.collect();
		Some(schedule::Demand { slots, cycle })
	}

	/// The PSI repetition slot a PES of the track keeps to, if any. AAC with a program config
	/// element repeats it in the first frame it muxes after the tables, which go out on
	/// [`due`]'s grid; a PES that spanned a boundary of the grid could be muxed after the tables
	/// and still go out ahead of them, where a receiver tuning in at the tables misses it.
	fn psi_slot(&self, timestamp: Timestamp) -> Option<u128> {
		matches!(&self.kind, Kind::Aac { config, .. } if config.program_config.is_some())
			.then(|| slot(timestamp, PSI_INTERVAL))
	}

	/// The PES [`Export::pack`] may cut a frame of `payload` presented at `timestamp` into under
	/// `delay`, if it packs the frame: as many frames as B holds from a place on the media
	/// timeline that is a multiple of them, cut again where they would span more than half the
	/// delay and at each [`Self::psi_slot`].
	fn pack_start(&self, payload: &[u8], timestamp: Timestamp, delay: Duration) -> Option<PesStart> {
		let (samples, rate) = self.samples(payload).filter(|_| !delay.is_zero())?;
		let len = match self.kind {
			Kind::Aac { .. } => adts::MIN_HEADER_LEN + payload.len(),
			_ => payload.len(),
		};
		let place = place(timestamp, samples, rate);
		let frame = 1_000_000_000 * u128::from(samples) / u128::from(rate);
		let behind = place % self.fit(len, frame).1;
		let spans = (delay / 2).as_nanos() / frame.max(1) + 1;
		Some((place - behind % spans, self.psi_slot(timestamp)))
	}

	/// How long a receiver takes to pass one of the track's packets on, so its last packet has
	/// to arrive that long before it decodes. A packet's bytes reach a decoder buffer only once
	/// they have drained through the T-STD buffers ahead of it (ISO 13818-1 2.4.2); without it
	/// a unit whose DTS sits on a PCR slot boundary, as a source's own 25 fps timestamps put
	/// every fifth frame, arrives complete only after it decodes.
	fn drain(&self) -> Duration {
		self.buffer().unwrap_or(Buffer::SYSTEM).drain()
	}

	/// How far ahead of its decode time the track's units may go out under `delay`: as far
	/// as [`schedule::ahead`] lets them, and nothing without a delay or for a placed frame,
	/// whose timestamp is when it goes out.
	fn ahead(&self, delay: Duration) -> Duration {
		// A placed frame goes out at its placement, never ahead of it.
		if delay.is_zero() || self.kind.placed() {
			return Duration::ZERO;
		}
		let slots = schedule::ahead(self.buffer().as_ref(), schedule::slot(delay.as_nanos()));
		PCR_INTERVAL * u32::try_from(slots).unwrap_or(u32::MAX)
	}

	/// Where the jitter buffer orders a frame decoding at `decode` under `delay`: at its release
	/// time, [`Self::ahead`] before its decode time, so it reaches the schedule as the first slot
	/// it may ride is laid, and a slot goes out the delay after the source's clock rather than a
	/// delay later still. Keys run a delay past release times, which no send-ahead exceeds, so a
	/// frame near the start of the timeline is not cut short of its send-ahead. The clock anchors
	/// on the track sent latest against these keys, so every track keeps the whole delay to
	/// arrive in. A send-ahead that grew (a new SPS declaring a larger CPB) releases no frame
	/// before the one ahead of it.
	///
	/// A packed frame can take the first frame's key only while it can still meet it.
	/// Source and export PES boundaries need not coincide. Even the least spare seen
	/// over a second can overstate what the next source PES has left.
	fn release_key(
		&mut self,
		decode: Timestamp,
		jitter: &jitter::Buffer<TrackKey, Queued>,
		pending: &Pending,
	) -> Result<(Timestamp, Option<PesStart>)> {
		let delay = jitter.delay();
		let ahead = self.ahead(delay);
		let release = Duration::try_from(decode)?
			.checked_add(delay.saturating_sub(ahead))
			.context("MPEG-TS decode time past the end of the timeline")?;
		let mut key = Timestamp::try_from(release)?;
		let frame = &pending.frame;
		let start = self.pack_start(&frame.payload, frame.timestamp, delay);
		if let Some((last, previous, shared)) = self.released
			&& decode >= last
		{
			key = if start.is_some()
				&& shared == start
				&& (jitter.replaying()
					|| jitter
						.placement(&self.key, pending.restart, previous.try_into()?)
						.is_none_or(|at| pending.arrived <= at))
			{
				previous
			} else {
				crate::container::later(key, previous)
			};
		}
		self.released = Some((decode, key, start));
		Ok((key, start))
	}

	/// Queue every held video frame whose DTS is settled or that is overdue
	/// ([`DecodeClock::settle`]), or all of them when `flush`.
	///
	/// A held frame is ready no earlier than the frame or observed loss that settled it,
	/// so it is judged as arriving then. Frames held through a silence,
	/// such as a dead publisher's last frames settled only by its replacement's, are late by the
	/// silence: the jitter buffer drops them, where their own arrival would queue them behind a
	/// schedule that has already gone past them. Nothing settles the frames still held when the
	/// track ends, so they keep their own arrival and go out late if they must.
	fn release(&mut self, name: &Name, jitter: &mut jitter::Buffer<TrackKey, Queued>, flush: bool) -> Result<()> {
		if let Some(mut clock) = self.declared.take() {
			// Leading frames fit at or past the earliest DTS the schedule carries, and after the
			// last DTS on this timeline.
			clock.floor(self.decode_floor);
			let released = (|| {
				while let Some((item, dts, pts)) = clock.pop(flush)? {
					let Some((mut pending, record)) = item else {
						continue;
					};
					// A tie the clock moved presents on the tick it moved to: the least microsecond
					// that `to_ticks` reads back as that tick.
					if to_ticks(pending.frame.timestamp)? != pts {
						let micros =
							u64::try_from((u128::from(pts) * 100).div_ceil(9)).map_err(|_| moq_net::TimeOverflow)?;
						pending.frame.timestamp = Timestamp::from_micros(micros)?;
					}
					if self.read == Read::Live {
						pending.arrived = pending.arrived.max(self.latest);
					}
					self.push(name, pending, Some(dts), 0, record, jitter)?;
				}
				Ok::<_, Error>(())
			})();
			self.declared = Some(clock);
			released?;
		}
		let bound = self.timing.bound();
		loop {
			let settle = match flush {
				true => Settle::All,
				false => self.clock.settle(bound, self.latest, jitter.delay(), jitter::MAX_BYTES),
			};
			let Some(((mut pending, record), dts)) = self.clock.pop(bound, settle) else {
				break;
			};
			if !self.returns(&pending, dts)? {
				jitter.lose(&self.key, true);
				continue;
			}
			if self.read == Read::Live {
				bound.release(&mut pending.arrived, &mut pending.read, self.latest);
			}
			// A picture the clock decodes before the floor, the earliest DTS the schedule carries
			// or the next after the PID's previous holder, takes the floor on the wire, while the
			// jitter buffer judges it by its own decode time: a clock counting pictures releases
			// them a picture apart, and judged all at the floor, all but the first would be late.
			let wire = match self.decode_floor {
				Floor::At(floor) => dts.max(floor),
				Floor::Pending => dts,
			};
			self.push(name, pending, Some(wire), (dts - wire).min(0), record, jitter)?;
		}
		Ok(())
	}

	/// Flush what the clocks hold as the source stops or cuts, perhaps mid-group, to return later. The flush
	/// settles the inferred clock's held frames before the rest of the group shows how far it
	/// reorders, so each DTS it gives out is checked from here on ([`Returned`]).
	fn depart(&mut self, name: &Name, jitter: &mut jitter::Buffer<TrackKey, Queued>) -> Result<()> {
		// Only video reads through the inferred clock.
		if matches!(self.kind, Kind::Video(_)) && self.declared.is_none() && self.returned == Returned::Settled {
			self.returned = Returned::Following;
		}
		self.release(name, jitter, true)
	}

	/// Whether a frame the inferred clock gave `dts` goes out, as [`Returned`] decides after a
	/// return mid-group.
	fn returns(&mut self, pending: &Pending, dts: i128) -> Result<bool> {
		Ok(match self.returned {
			Returned::Settled => true,
			Returned::Following if dts <= i128::from(to_ticks(pending.frame.timestamp)?) => true,
			Returned::Following => {
				self.base.1 += 1;
				self.base.2 += 1;
				self.returned = Returned::Cut;
				false
			}
			Returned::Cut => false,
		})
	}

	/// Queue a frame decoding at `dts` (signed 90 kHz ticks), else at its PTS.
	///
	/// A DTS before the timeline's zero, a declared group's leading frames at its start, wraps
	/// into the 33-bit wire field like any other, and is scheduled at its own time, no earlier
	/// than the clock's floor ([`EARLIEST_DTS`]). The jitter buffer judges the frame `early`
	/// ticks before its DTS ([`Self::release`]).
	fn push(
		&mut self,
		name: &Name,
		pending: Pending,
		dts: Option<i128>,
		early: i128,
		record: Option<Arc<Record>>,
		jitter: &mut jitter::Buffer<TrackKey, Queued>,
	) -> Result<()> {
		let frame = &pending.frame;
		let pts = i128::from(to_ticks(frame.timestamp)?);
		if matches!(self.kind, Kind::Video(_)) {
			self.decode_floor = Floor::At(dts.unwrap_or(pts) + 1);
		}
		let dts = dts.filter(|&dts| dts != pts);
		let decode = match dts {
			Some(ticks) => {
				let origin = i128::from(to_ticks(Timestamp::try_from(self.origin)?)?);
				let ticks = u64::try_from(ticks + origin)
					.map_err(|_| malformed!("MPEG-TS DTS before the earliest the schedule carries"))?;
				Timestamp::from_scale(ticks, 90_000)?
			}
			None => on_schedule(frame.timestamp, self.origin)?,
		};
		// Two's complement, so the 33-bit mask wraps a DTS before zero as it would a later one.
		let dts = dts.map(|ticks| ticks as u64);
		if let Some(record) = &record {
			let sets = if frame.keyframe { record.prefix.len() } else { 0 };
			self.timing.load(nanos(decode), frame.payload.len() + sets);
		}
		let (key, pes) = self.release_key(decode, jitter, &pending)?;
		let Pending {
			frame,
			restart,
			arrived,
			read,
			delivered,
			..
		} = pending;
		let video = matches!(self.kind, Kind::Video(_));
		let leading = match self.kind {
			Kind::Video(_) => {
				!frame.keyframe
					&& self.keyframe.is_some_and(|keyframe| frame.timestamp < keyframe)
					&& !radl(record.as_deref(), &frame)
			}
			_ => false,
		};
		if video && frame.keyframe {
			self.keyframe = Some(frame.timestamp);
		}
		// Video, MPEG-1/2 carried whole among it, resumes only at a keyframe, since its other
		// pictures reference earlier ones.
		let sync = frame.keyframe || self.kind.class() != super::stats::Class::Video;
		// Replaying anchors on the first frame, and the tracks arrive together rather than each
		// sent ahead by its send-ahead: judged as arriving that much earlier, as a live source
		// sends it, every track's first frames are on the clock whichever anchors it.
		let ahead = match jitter.replaying() {
			true => (Duration::try_from(decode)? + jitter.delay()).saturating_sub(Duration::try_from(key)?),
			false => Duration::ZERO,
		};
		// Logical clocks can begin at zero. Shift both readings by the same representable amount so
		// their ordering survives even when the full replay lead would precede the clock's origin.
		let ahead = ahead.min(arrived.duration_since(kio::clock::Instant::ZERO));
		let ahead = ahead.min(read.duration_since(kio::clock::Instant::ZERO));
		let read = read.saturating_sub(ahead);
		let key_time: jitter::Decode = key.try_into()?;
		// A timed cue can still reach the decoder after its nominal placement. Use
		// one slot of grace, leaving a slot for transport before the earliest splice.
		let deadline_floor = if matches!(self.kind, Kind::Verbatim { stream_type: 0x86 })
			&& !jitter.delay().is_zero()
			&& let Some(deadline) = jitter.placement(&self.key, restart, key_time)
			&& read > deadline
			&& let Some(lead) = splice_lead(&frame.payload, frame.timestamp)
			&& read - deadline <= PCR_INTERVAL.min(lead.saturating_sub(PCR_INTERVAL))
		{
			Some(read)
		} else {
			None
		};
		let arrival = Arrival {
			arrived: arrived.saturating_sub(ahead),
			read,
			deadline_floor,
			// Judged by its own decode time before zero ([`Self::push`]).
			decode: key_time.add_ticks(early),
			restart,
			sync,
			leading,
			bytes: held_bytes(&frame, record.as_deref()),
			delivered,
			item: Queued {
				frame,
				decode,
				key,
				dts,
				record,
				pes,
				bill: self.source.bill(),
				held: self.budget.hold(0),
			},
		};
		if jitter.push(self.key.clone(), arrival)? == Push::Late {
			tracing::warn!(
				track = %name,
				dropped = jitter.dropped(),
				trimmed = jitter.trimmed(),
				"frame missed its deadline; dropped"
			);
		}
		Ok(())
	}
}

/// What a video rendition declares about its reordering, which bounds its [`DecodeClock`].
#[derive(Default)]
struct Timing {
	/// The rendition as the catalog last declared it.
	config: Option<VideoConfig>,
	/// What [`Self::config`] declares about its timing, at the size its source resolved.
	catalog: CatalogTiming,
	/// The avcC/hvcC [`Self::declared`], [`Self::fields`] and [`Self::hrd`] were read from.
	description: Option<Bytes>,
	declared: Option<Reorder>,
	/// Its SPS codes fields apart, which a depth in frames counts in pairs.
	fields: bool,
	/// The stream's level limits, from the catalog codec.
	level: Option<Level>,
	/// The reorder depth the catalog declares, which clocks each group on its own.
	reorder: Option<usize>,
	/// The HRD its SPS declares.
	hrd: Option<Hrd>,
	/// The pictures read since the SPS declared it.
	load: Load,
}

/// How far the pictures read under an HRD have filled its rate.
#[derive(Default)]
struct Load {
	/// When Rx has passed on the last of them, in nanoseconds on the schedule's timeline.
	free: u128,
	/// When the last decodes.
	decode: Option<u128>,
	/// One could not be passed on by its decode time however far ahead it went.
	over: bool,
}

impl Timing {
	/// Take the rendition's timing from a catalog snapshot, before or after the program
	/// tables are written.
	fn configure(&mut self, config: &VideoConfig, source: &ExportSource, name: &str) -> crate::Result<()> {
		self.config = Some(config.clone());
		self.resolve(source);
		self.level = Some(video_level(config, name));
		self.reorder = crate::container::declared::depth(config)?;
		Ok(())
	}

	/// Bound the reordering by the level at the coded size, which the codec config carries where
	/// the catalog omits it. A source that has yet to read its size, such as one reading on in a
	/// group the last one left, keeps the bound already resolved.
	fn resolve(&mut self, source: &ExportSource) {
		let Some(config) = &self.config else { return };
		self.catalog = match source.video_config(config) {
			Some(config) => CatalogTiming::new(&config),
			None => CatalogTiming {
				level_reorder: self.catalog.level_reorder,
				..CatalogTiming::new(config)
			},
		};
	}

	/// Read the reorder depth from the codec config a keyframe is carried with, which is where an
	/// in-band track first learns its size.
	fn describe(&mut self, stream_type: StreamType, source: &ExportSource, name: &str) {
		self.resolve(source);
		let description = source.description();
		if self.description.as_ref() == description {
			return;
		}
		self.description = description.cloned();
		self.declared = description.and_then(|d| declared_reorder(stream_type, d));
		self.fields = description.is_some_and(|d| declared_fields(stream_type, d));
		self.hrd = description.and_then(|d| declared_hrd(stream_type, d));
		self.load = Load::default();
		tracing::debug!(track = %name, reorder = ?self.bound(), "video reordering declared");
	}

	/// Count a picture of `bytes` decoding at `decode` nanoseconds against the HRD's Rx: its packets
	/// go out no sooner than the HRD's buffer delay, or the picture before it, lets them.
	fn load(&mut self, decode: u128, bytes: usize) {
		let (Some(hrd), Some(level)) = (self.hrd, self.level) else {
			return;
		};
		// A timeline that stepped back starts over.
		let last = self.load.decode.replace(decode).filter(|&last| last <= decode);
		if last.is_none() {
			self.load.free = 0;
		}
		// The slot it is released in opens up to two slots ahead of that.
		let ahead = fill(hrd.cpb_size, hrd.bit_rate).as_nanos() + 2 * PCR_INTERVAL.as_nanos();
		let start = decode.min(last.unwrap_or(decode)).saturating_sub(ahead);
		// Its PES header and stuffing are left out, so this never overstates what it sends.
		let packets = bytes.div_ceil(schedule::PAYLOAD).max(1) as u128;
		let passed = packets * TsPacket::SIZE as u128 * 8 * 1_000_000_000 / u128::from(level.rx(hrd.bit_rate).max(1));
		self.load.free = self.load.free.max(start) + passed;
		if self.load.free > decode && !std::mem::replace(&mut self.load.over, true) {
			tracing::debug!(bit_rate = hrd.bit_rate, "the HRD's rate cannot drain the video");
		}
	}

	/// The HRD a padded output keeps to: none whose rate cannot drain the stream, as its pictures
	/// overrun it ([`Self::load`]) or it passes on less than two packets a slot, the clock's and
	/// one more. A padded output spaces every packet at Rx, so it would never catch up.
	fn drained(&self) -> Option<Hrd> {
		let level = self.level?;
		(self.hrd).filter(|hrd| !self.load.over && level.rx(hrd.bit_rate) >= MIN_MUX_RATE)
	}

	/// The receiver's buffers (H.222.0 2.14.3.1, 2.17.2): EB is the HRD's CPB, else the
	/// level's; the transport buffer drains at Rx, scaled from the HRD's BitRate or else the
	/// level's; and MB passes payload on into EB at the level's Rbx whatever the HRD declares.
	/// EB reaches the HRD's buffer delay ahead, else what the level's CPB holds at its top rate.
	/// A `padded` output keeps to the HRD only while it drains ([`Self::drained`]).
	fn buffer(&self, padded: bool) -> Option<Buffer> {
		let level = self.level?;
		let hrd = match padded {
			true => self.drained(),
			false => self.hrd,
		};
		let (bit_rate, cpb) = match hrd {
			Some(hrd) => (hrd.bit_rate, hrd.cpb_size),
			None => (level.bit_rate, level.cpb),
		};
		Some(Buffer {
			rate: level.rx(bit_rate),
			leak: Some(level.leak),
			size: Some(usize::try_from(cpb / 8).unwrap_or(usize::MAX)),
			transport: 512,
			reach: match hrd {
				Some(hrd) => fill(hrd.cpb_size, hrd.bit_rate),
				None => fill(level.cpb, level.leak),
			},
		})
	}

	/// How long the CPB of the HRD a padded output keeps to takes to fill at its rate: how far
	/// ahead of its decode time the source may send a picture, so the export has to as well.
	fn buffer_delay(&self) -> Option<Duration> {
		self.drained().map(|hrd| fill(hrd.cpb_size, hrd.bit_rate))
	}

	/// How the decode clock bounds the reordering, from the SPS and the catalog
	/// ([`Reorder::bound`]), so two exporters agree on it from their first keyframe whatever
	/// reordering each has seen.
	fn bound(&self) -> crate::container::decode::Bound {
		Reorder::bound(self.declared, self.fields, self.catalog)
	}
}

#[derive(Clone, PartialEq)]
enum Kind {
	/// Video carries its TS stream type (H.264 = 0x1B, H.265 = 0x24).
	Video(StreamType),
	/// AAC, framed as ADTS. A `channel_config` of 0 defers the layout to a program config
	/// element, which leads the first raw data block after each PAT/PMT, so a receiver that tunes
	/// in at the tables can decode from there. `repeat` marks that the next frame carries it.
	Aac { config: aac::InBand, repeat: bool },
	/// Description-less AAC carries its ADTS framing in each frame, so frames pass through as
	/// they are. The catalog's profile, rate, and channels are kept only so [`Export::rebind`]
	/// refuses a rendition announced differently, as it does for [`Kind::Aac`]'s config.
	Adts {
		profile: u8,
		sample_rate: u32,
		channels: u32,
	},
	/// Opus (private stream_type 0x06). Each frame is one Opus packet, prefixed with
	/// the Opus-in-TS access-unit control header and announced with the 'Opus'
	/// registration plus DVB extension descriptor. `channel_config_code` is a plain
	/// code that descriptor can name, never a count clamped into range.
	Opus { channel_config_code: u8 },
	/// MP2, carried verbatim. The sample rate picks the stream type on the way
	/// out (0x03 vs 0x04).
	Mp2 { sample_rate: u32 },
	/// AC-3 (ATSC stream_type 0x81, or DVB private data 0x06 with its descriptor), carried verbatim.
	Ac3,
	/// E-AC-3 (ATSC stream_type 0x87, or DVB private data 0x06 with its descriptor), carried
	/// verbatim.
	Eac3,
	/// An undecoded elementary stream carried as private sections (SCTE-35, ...),
	/// re-announced in the PMT with its recorded `stream_type`.
	Verbatim { stream_type: u8 },
	/// An undecoded elementary stream whose frames are whole PES packets, written unchanged
	/// and sent at their timestamp, the source's placement ([`catalog::PesPacket`]).
	PesPacket { stream_type: u8 },
}

impl Kind {
	/// The `stream_type` the PMT announces it as.
	fn stream_type(&self) -> u8 {
		match self {
			Kind::Video(stream_type) => *stream_type as u8,
			Kind::Aac { .. } | Kind::Adts { .. } => StreamType::AdtsAac as u8,
			// Opus rides private-data PES; the registration + extension descriptors tell the
			// demuxer it's Opus.
			Kind::Opus { .. } => 0x06,
			// Half-rate MPEG-2 BC audio (< 32 kHz) re-announces as 0x04; the full rates are
			// MPEG-1 (0x03). The catalog sample rate came from the frame header, so the mapping
			// is faithful.
			Kind::Mp2 { sample_rate } if *sample_rate < 32000 => StreamType::Mpeg2HalvedSampleRateAudio as u8,
			Kind::Mp2 { .. } => StreamType::Mpeg1Audio as u8,
			Kind::Ac3 => StreamType::DolbyDigitalUpToSixChannelAudio as u8,
			Kind::Eac3 => StreamType::DolbyDigitalPlusUpTo16ChannelAudioForAtsc as u8,
			Kind::Verbatim { stream_type, .. } | Kind::PesPacket { stream_type } => *stream_type,
		}
	}

	/// The PMT ES descriptors announcing it when import captured none: the ATSC Dolby
	/// registration, so a fresh (non-TS) AC-3/E-AC-3 track is announced the way the import
	/// path expects, and Opus's registration and channel configuration.
	fn descriptors(&self) -> Vec<catalog::Descriptor> {
		match self {
			Kind::Ac3 => vec![registration(b"AC-3")],
			Kind::Eac3 => vec![registration(b"EAC3")],
			Kind::Opus { channel_config_code } => opus_descriptors(*channel_config_code),
			_ => Vec::new(),
		}
	}

	/// Its timestamp is arrival on the program clock, rather than a decode deadline.
	fn placed(&self) -> bool {
		matches!(self, Self::PesPacket { .. } | Self::Verbatim { .. })
	}

	/// The track suffix [`Import`](super::Import) gives a PID carrying this kind, so a stream's
	/// row is named alike at both edges.
	fn suffix(&self) -> &'static str {
		match self {
			Kind::Video(StreamType::H265) => ".hev1",
			Kind::Video(_) => ".avc3",
			Kind::Aac { .. } | Kind::Adts { .. } => ".aac",
			Kind::Opus { .. } => ".opus",
			Kind::Mp2 { .. } => ".mp2",
			Kind::Ac3 => ".ac3",
			Kind::Eac3 => ".eac3",
			Kind::Verbatim { .. } | Kind::PesPacket { .. } => ".ts",
		}
	}

	/// The classification [`Import`](super::Import) would give this PID, so a row is graded
	/// alike at both edges.
	fn class(&self) -> super::stats::Class {
		match self {
			// MPEG-1/2 video rides whole, but paces the program as decoded video does.
			Kind::Video(_)
			| Kind::PesPacket {
				stream_type: 0x01 | 0x02,
			} => super::stats::Class::Video,
			Kind::Aac { .. } | Kind::Adts { .. } | Kind::Opus { .. } | Kind::Mp2 { .. } | Kind::Ac3 | Kind::Eac3 => {
				super::stats::Class::Audio
			}
			Kind::Verbatim { .. } | Kind::PesPacket { .. } => super::stats::Class::Data,
		}
	}
}

/// The program tables: the PAT, fixed for the program's life but for its network entry and the
/// PID it names for the PMT, and the PMT, which lists the streams on the air. The schedule lays
/// them as they stand when each copy begins to go out ([`Schedule::set_psi`]), so a change is one
/// update of this state, and a revision overtaken before any copy of it began takes no version.
struct Psi {
	/// The source's `transport_stream_id`, so the rebuilt PAT stays consistent with the carried SI.
	transport_stream_id: u16,
	/// What the PMT says now.
	pmt: psi::Pmt,
	/// PID the PMT rides on: the source's original (preserved from the service
	/// record) or the synthesized [`PMT_PID`] for a media-only source.
	pmt_pid: u16,
	/// The PID the catalog moved the PMT to, which it takes once no copy of the tables is on its
	/// way ([`Export::follow_pmt`]).
	moving: Option<u16>,
	/// The PIDs the PMT rode before, which no stream takes: a receiver may still read them as
	/// the PMT's.
	left: Vec<u16>,
	/// The PMT the last tables handed to the schedule listed: the streams the next copy adds.
	led: Option<psi::Pmt>,
	/// The tables last set on the schedule, and the PIDs they flag a break on.
	stated: Option<(Laid, Vec<u16>)>,
	/// The tables of the last copy to begin going out, whose version the next change follows.
	laid: Option<Laid>,
	/// The tables of each copy begun and not yet finished, oldest first.
	sending: VecDeque<Laid>,
	/// The last tables returned.
	out: Option<Laid>,
}

/// Program tables as a copy of them goes out: the PMT and the PAT, each at its version.
#[derive(Clone)]
struct Laid {
	version: VersionNumber,
	pmt: psi::Pmt,
	/// The PID the PAT names for the PMT, which the PMT rides.
	pmt_pid: u16,
	/// Whether the PAT lists the network entry, pointing at the NIT the export carries.
	network: bool,
	pat_version: VersionNumber,
	pat: Bytes,
}

impl Psi {
	/// The PID the PMT names for the clock.
	fn pcr_pid(&self) -> Option<u16> {
		self.pmt.pcr_pid.map(|pid| pid.as_u16())
	}

	/// The PID the clock rides alone, which no stream may take.
	fn own_clock(&self) -> Option<u16> {
		self.pcr_pid()
			.filter(|&pcr| self.pmt.streams.iter().all(|es| es.pid.as_u16() != pcr))
	}

	/// The tables as they stand, listing the network entry when `network`. Each table that
	/// differs from the last laid goes out at the version after that one's own, `first` (the PMT's
	/// and the PAT's) before any has: the PAT changes only with its network entry or PMT PID.
	fn current(&self, network: bool, first: (VersionNumber, VersionNumber)) -> Result<Laid> {
		let next = |mut version: VersionNumber| {
			version.increment();
			version
		};
		let (version, pat_version, pat) = match &self.laid {
			Some(laid) => {
				let version = match laid.pmt == self.pmt {
					true => laid.version,
					false => next(laid.version),
				};
				match laid.network == network && laid.pmt_pid == self.pmt_pid {
					true => (version, laid.pat_version, Some(laid.pat.clone())),
					false => (version, next(laid.pat_version), None),
				}
			}
			None => (first.0, first.1, None),
		};
		let pat = match pat {
			Some(pat) => pat,
			None => encode_pat(
				self.transport_stream_id,
				self.pmt.program_number,
				self.pmt_pid,
				network,
				pat_version,
			)?,
		};
		Ok(Laid {
			version,
			pmt: self.pmt.clone(),
			pmt_pid: self.pmt_pid,
			network,
			pat_version,
			pat,
		})
	}
}

/// The DVB NIT's PID (ETSI EN 300 468 5.1.3), the network PID the PAT's program 0 names.
const NIT_PID: u16 = 0x0010;
/// The `table_id` of the NIT describing the delivering network.
const NIT_ACTUAL: u8 = 0x40;

/// The PAT for the exported program at `version`, listing the network PID as program 0 first when
/// the export carries the NIT (ISO/IEC 13818-1 2.4.4.3), which a receiver otherwise cannot find.
fn encode_pat(
	transport_stream_id: u16,
	program_number: u16,
	pmt_pid: u16,
	network: bool,
	version: VersionNumber,
) -> Result<Bytes> {
	let network = network.then(|| ProgramAssociation {
		program_num: 0,
		program_map_pid: Pid::new(NIT_PID).expect("a valid PID"),
	});
	let program = ProgramAssociation {
		program_num: program_number,
		program_map_pid: Pid::new(pmt_pid)?,
	};
	psi::encode_pat(&Pat {
		transport_stream_id,
		version_number: version,
		table: network.into_iter().chain([program]).collect(),
	})
}

/// Per-frame PES descriptor (everything but the payload bytes).
struct PesUnit {
	pid: u16,
	is_video: bool,
	keyframe: bool,
	timestamp: Timestamp,
	/// Authored decode timestamp for a reordered (B-frame) video frame, in continuous
	/// (unwrapped) 90 kHz ticks (wrapped to the wire field in `write_pes`). `Some` only when
	/// it differs from the PTS; the PES then carries both PTS and DTS.
	dts: Option<u64>,
	/// Explicit PES stream_id (Opus); `None` derives it from `is_video`.
	stream_id: Option<u8>,
}

/// Consecutive audio frames muxed into one PES still to go out ([`Export::pack`]).
struct Pack {
	/// The first frame's PES fields: its PTS times the frames after it too.
	unit: PesUnit,
	/// When the first frame decodes, the PES's deadline.
	decode: Timestamp,
	/// The PES its frames share ([`Track::pack_start`]).
	start: Option<PesStart>,
	/// The frames' elementary stream bytes.
	payload: Vec<u8>,
	/// Each frame's decode nanoseconds and bytes, which leave the decoder buffer as it decodes.
	frames: Vec<(u128, usize)>,
	/// What each frame's payload counts once the PES goes out.
	charges: Vec<schedule::Charge>,
	/// The frames' samples so far, and their sample rate.
	samples: u64,
	rate: u32,
}

impl Pack {
	/// When the frame after the last presents, in microseconds, if the frames run on without
	/// a gap.
	fn end(&self) -> u128 {
		nanos(self.unit.timestamp) / 1_000 + u128::from(self.samples) * 1_000_000 / u128::from(self.rate)
	}
}

/// One SI entry's subscription: resolves the snapshot track named by the catalog,
/// reduces complete groups into the current section set and repeats it on its cadence.
/// Clock tables hold one future snapshot on the media grid, leaving later groups on the
/// subscription rather than collecting revisions ahead of the media.
struct SiTrack {
	source: crate::Source,
	/// The catalog's track name for this entry, so a catalog update that repoints
	/// the entry at a different track (a restarted publisher) is detected and the
	/// subscription rebuilt rather than left repeating the old track's sections.
	track: String,
	interval: Option<Duration>,
	clock: bool,
	state: SiState,
	/// The reduced newest *complete* group: what emission re-transmits.
	active: super::si::Snapshot,
	/// A group still being read; only a complete snapshot may become active or staged,
	/// so a torn half-received snapshot is never emitted.
	pending: Option<(moq_net::group::Consumer, super::si::Snapshot, Timestamp)>,
	/// One complete clock revision waiting for its stamped position.
	future: Option<SiRevision>,
	/// Furthest media position already muxed, so a late revision waits for the next slot.
	position: Option<Timestamp>,
	/// A promoted snapshot changed `active` and has not hit the wire yet: emit on
	/// the revision floor ([`SI_REVISION_INTERVAL`]) instead of waiting out the
	/// repetition interval. For a clock table (TDT/TOT) the cadence is the content,
	/// so holding a revision to the interval delivers the time seconds late and can
	/// re-assert an already-sent value (#2934).
	dirty: bool,
	/// Media timestamp of the last emission ([`Export::mux`]).
	last_emit: Option<Timestamp>,
	/// The same budget the media sources use, asked of the SI track's publisher, and
	/// capped by that publisher's max age. A snapshot table needs only its newest group,
	/// which never goes stale. A clock table (TDT/TOT) needs every revision to stay on
	/// the subscription until media reaches its stamped slot ([`Self::advance`]), so the
	/// TS importer's SI tracks declare their catalog's media max age ([`super::si::track_info`]).
	max_age: Duration,
}

/// A complete clock snapshot and its placement, kept separate from the last emitted value.
struct SiRevision {
	snapshot: super::si::Snapshot,
	timestamp: Timestamp,
	/// Media already muxed when this snapshot completed. A late value cannot occupy that slot.
	after: Option<Timestamp>,
}

/// The SI subscription's lifecycle, mirroring `ExportSource`'s but reading raw
/// snapshot groups instead of timestamp-paced container frames.
enum SiState {
	/// Waiting for the catalog broadcast to resolve; the track (by name) is
	/// subscribed once it does.
	Requesting(crate::Binding, String),
	/// Waiting for the subscription to resolve.
	Subscribing(kio::Pending<moq_net::track::Subscribing>),
	/// The resolved subscription, reading snapshot groups. Boxed: a reader is far larger
	/// than the other states.
	Active {
		track: Box<moq_net::track::Ordered>,
		_priority: crate::source::Priority,
	},
	/// The track ended or failed; retain the last complete snapshot on its cadence.
	Done,
}

impl SiTrack {
	fn new(source: &crate::Source, (table_id, entry): (u8, &catalog::SiEntry), max_age: Duration) -> Self {
		// An entry read from the inline catalog form has its sections in hand and
		// no track to subscribe to: it starts (and stays) where an ended track ends
		// up, re-emitting a fixed snapshot on its interval.
		let (state, active) = if entry.sections.is_empty() {
			(
				SiState::Requesting(source.request_catalog(), entry.track.clone()),
				Default::default(),
			)
		} else {
			(SiState::Done, Self::inline(entry))
		};
		Self {
			source: source.clone(),
			track: entry.track.clone(),
			interval: entry.interval,
			clock: is_clock_table(table_id),
			state,
			// Inline sections are a snapshot that has not hit the wire yet, which a
			// clock table only sends as a revision.
			dirty: !active.is_empty(),
			active,
			pending: None,
			future: None,
			position: None,
			last_emit: None,
			max_age,
		}
	}

	/// How often an ordinary table repeats, on the media timeline and on the schedule's grid. A
	/// declared interval is its limit, and a copy goes out within its period, so a period of half
	/// of it keeps two copies inside the limit.
	fn cadence(interval: Option<Duration>) -> Duration {
		interval.map_or(PSI_INTERVAL, |limit| limit / 2)
	}

	/// The snapshot an inline-form entry's sections reduce to.
	fn inline(entry: &catalog::SiEntry) -> super::si::Snapshot {
		let mut snapshot = super::si::Snapshot::default();
		for section in &entry.sections {
			snapshot.apply(section);
		}
		snapshot
	}

	/// Read ordinary SI into `active`, or stage one clock revision. Never returns
	/// an error: SI is auxiliary, so a failed or ended track logs and keeps the last
	/// snapshot rather than killing the mux.
	fn poll(&mut self, waiter: &kio::Waiter) {
		if self.future.is_some() {
			return;
		}
		if matches!(self.state, SiState::Requesting(..)) {
			// Scope the borrow of `self.state` so the transitions below can assign it.
			let resolved = {
				let SiState::Requesting(pending, name) = &self.state else {
					unreachable!("just matched Requesting");
				};
				match pending.poll_broadcast(waiter) {
					Poll::Ready(Ok(broadcast)) => Ok((broadcast, name.clone())),
					Poll::Ready(Err(err)) => Err(err),
					Poll::Pending => return,
				}
			};
			self.state = match resolved {
				Ok((broadcast, name)) => match broadcast.track(&name) {
					Ok(track) => SiState::Subscribing(track.subscribe(self.source.subscription(
						moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
							moq_net::track::Start::Live {
								min: None,
								max: Some(self.max_age),
							},
						)]),
					))),
					Err(err) => {
						tracing::warn!(%err, track = %name, "SI track unavailable; carrying the last snapshot");
						SiState::Done
					}
				},
				Err(err) => {
					tracing::warn!(%err, "SI broadcast unavailable; carrying the last snapshot");
					SiState::Done
				}
			};
		}

		if matches!(self.state, SiState::Subscribing(_)) {
			let resolved = {
				let SiState::Subscribing(pending) = &self.state else {
					unreachable!("just matched Subscribing");
				};
				match pending.poll_ok(waiter) {
					Poll::Ready(result) => result.and_then(|track| {
						let priority = self.source.control(track.control())?;
						Ok((track, priority))
					}),
					Poll::Pending => return,
				}
			};
			self.state = match resolved {
				Ok((track, priority)) => SiState::Active {
					track: Box::new(track.ordered()),
					_priority: priority,
				},
				Err(err) => {
					tracing::warn!(%err, "SI subscription failed; carrying the last snapshot");
					SiState::Done
				}
			};
		}

		let mut ended = false;
		if let SiState::Active { track, .. } = &mut self.state {
			while !self.clock || self.pending.is_none() {
				// Ordinary SI uses the latest snapshot. A clock revision must stay in
				// order until media reaches its stamp, including an incomplete group.
				match track.poll_next_group(waiter) {
					// SI carries the last snapshot over a group given up on.
					Poll::Ready(Ok(Some(group))) => {
						self.pending = Some((group, Default::default(), Timestamp::ZERO));
					}
					Poll::Ready(Ok(None)) => {
						ended = true;
						break;
					}
					Poll::Ready(Err(err)) => {
						tracing::warn!(%err, "SI track failed; carrying the last snapshot");
						ended = true;
						break;
					}
					Poll::Pending => break,
				}
			}
		}
		if ended {
			self.state = SiState::Done;
		}

		// Read the pending group to its end, then promote it wholesale: emitting a
		// half-received snapshot would re-introduce the torn state the group
		// boundary exists to prevent.
		while let Some((group, snapshot, timestamp)) = &mut self.pending {
			let (promote, drop_pending) = match group.poll_read_frame(waiter) {
				Poll::Ready(Ok(Some(frame))) => {
					snapshot.apply(&frame.payload);
					// A scale-less track's frames carry no time, so its revision stays at zero.
					if frame.timestamp.scale().is_some() {
						*timestamp = crate::container::later(*timestamp, frame.timestamp);
					}
					(false, false)
				}
				Poll::Ready(Ok(None)) => (true, false),
				Poll::Ready(Err(err)) => {
					tracing::warn!(%err, "SI group failed; carrying the last snapshot");
					(false, true)
				}
				Poll::Pending => break,
			};
			if promote {
				let (_, snapshot, timestamp) = self.pending.take().unwrap();
				if self.clock {
					self.future = Some(SiRevision {
						snapshot,
						timestamp,
						after: self.position,
					});
					break;
				}
				// A repeated group (the same section set re-published) is not a change:
				// treating it as one would turn the source's snapshot cadence into extra
				// wire repetitions.
				self.dirty |= snapshot != self.active;
				self.active = snapshot;
			} else if drop_pending {
				self.pending = None;
			}
		}
	}

	/// Promote clock revisions whose grid slot media has reached. Reading stops at one
	/// future snapshot, so replay preserves revisions without an exporter-owned queue.
	fn advance(&mut self, timestamp: Timestamp) {
		if !self.clock {
			return;
		}
		let interval = SI_REVISION_INTERVAL.min(self.interval.unwrap_or(PSI_INTERVAL));
		loop {
			self.poll(&kio::Waiter::noop());
			let Some(revision) = &self.future else { break };
			if !interval.is_zero() {
				let stamped = nanos(revision.timestamp).div_ceil(interval.as_nanos());
				let at = revision
					.after
					.map_or(stamped, |after| stamped.max(slot(after, interval) + 1));
				if slot(timestamp, interval) < at {
					break;
				}
			} else if timestamp < revision.timestamp {
				break;
			}
			let SiRevision { snapshot, .. } = self.future.take().unwrap();
			self.dirty |= snapshot != self.active;
			self.active = snapshot;
		}
		self.position = Some(
			self.position
				.map_or(timestamp, |position| crate::container::later(position, timestamp)),
		);
	}

	/// Take a due snapshot, keeping revisions and repeats on their respective cadence. Ordinary
	/// tables repeat on the media timeline as PAT and PMT do, which the schedule's grid fills in
	/// between on the wire ([`Self::cadence`]); clock values never repeat unchanged.
	fn emit(&mut self, timestamp: Timestamp) -> Option<Vec<Bytes>> {
		self.advance(timestamp);
		let interval = self.interval.unwrap_or(PSI_INTERVAL);
		let floor = SI_REVISION_INTERVAL.min(interval);
		let revision = self.dirty
			&& if self.clock {
				due(timestamp, self.last_emit, floor)
			} else {
				si_due(timestamp, self.last_emit, floor)
			};
		let repeat = !self.clock && due(timestamp, self.last_emit, Self::cadence(self.interval));
		if self.active.is_empty() || !(revision || repeat) {
			return None;
		}
		self.dirty = false;
		// A zero interval can emit on a reordered PTS. Keep the anchor ahead of it,
		// or raising the interval later could credit that reorder span as elapsed time.
		self.last_emit = Some(
			self.last_emit
				.map_or(timestamp, |last| crate::container::later(last, timestamp)),
		);
		Some(self.active.sections().cloned().collect())
	}
}

impl<S: Stream> Program<S>
where
	S::Ext: catalog::Catalog,
{
	/// The SI waiting for the next unit queued, which holds its budget from here on.
	fn take_tables(&mut self) -> Vec<u8> {
		for held in self.tables_held.drain(..) {
			self.schedule.bill(held);
		}
		std::mem::take(&mut self.tables)
	}

	/// Whether no frame may join the schedule until some of it goes out: a track holds its whole
	/// budget there.
	fn full(&self) -> bool {
		self.tracks.values().any(Track::over_budget) && !self.schedule.is_empty()
	}

	/// The largest frame track `name` has read.
	fn largest(&self, name: &Name) -> u64 {
		self.tracks.get(name).map_or(0, |track| track.largest as u64)
	}

	/// Lead the tables with `rate`, which the schedule pads to once they go out, and pack each
	/// track's PESs for it ([`Track::fit`]). Returns whether it changed.
	fn lead_rate(&mut self, rate: Option<u64>) -> bool {
		for track in self.tracks.values_mut() {
			track.padded = rate.is_some();
		}
		std::mem::replace(&mut self.led_rate, rate) != rate
	}

	/// Whether every slot of a multiplex padded to its rate has room for the audio as it is keyed
	/// now, sent no further ahead. Only audio alone can tell: other media is not as regular.
	fn fits_without_lead(&self) -> bool {
		let (Some(rate), Some(psi)) = (self.mux_rate, &self.psi) else {
			return false;
		};
		// The schedule counts only the SI its grid repeats ([`Export::mux`]).
		if (self.si.values()).any(|si| si.clock || SiTrack::cadence(si.interval).is_zero()) {
			return false;
		}
		let clock = psi.pcr_pid();
		// The clock rides a lone track's packets, where one of several may have none to carry it.
		let clocked = self.tracks.len() == 1 && self.tracks.values().all(|track| clock == Some(track.pid));
		let demands: Option<Vec<_>> = (self.tracks.values())
			.map(|track| track.demand(self.delay, clocked))
			.collect();
		demands.is_some_and(|demands| self.schedule.fits(rate, &demands, clocked))
	}

	/// How long a video track's HRD needs its pictures sent ahead, if that is past the delay.
	fn short_of(&self, track: &Track) -> Option<Duration> {
		let needs = track.timing.buffer_delay()?;
		(schedule::slot(needs.as_nanos()) > schedule::slot(self.delay.as_nanos())).then_some(needs)
	}

	/// Leave an output already going out unpadded so when a rate arrives that its video cannot
	/// be padded to at this delay, rather than end it. Returns whether it did.
	fn decline_rate(&mut self) -> bool {
		if self.mux_rate.is_none() || self.led_rate.is_some() || self.psi.is_none() {
			return false;
		}
		let Some((track, needs)) = self
			.tracks
			.values()
			.find_map(|track| Some((track, self.short_of(track)?)))
		else {
			return false;
		};
		tracing::warn!(
			pid = track.pid,
			rate = self.mux_rate,
			delay = ?self.delay,
			?needs,
			"the delay is shorter than the video's HRD buffers, so the output is not padded to its multiplex rate; raise the delay"
		);
		self.mux_rate = None;
		self.audio_floor = None;
		true
	}

	/// A time on the schedule's clock as a media timestamp: its origin back, the media's zero
	/// for a time before it.
	fn media(&self, clock: Timestamp) -> Timestamp {
		// No smaller than the clock, so it stamps as the clock did.
		stamp(nanos(clock).saturating_sub(self.schedule.origin().as_nanos())).unwrap_or(clock)
	}

	/// Run at `delay`, before the tables are built. Tracks already subscribed at another start over.
	fn resize(&mut self, delay: Duration) {
		if self.delay == delay {
			return;
		}
		self.delay = delay;
		self.schedule = Schedule::new(delay);
		self.schedule.set_rate(self.led_rate);
		self.tracks.clear();
		self.si.clear();
	}

	fn new(mut source: crate::Source, catalog: S, delay: Duration) -> Self {
		source.isolate();
		// The jitter buffer drops what a join trims or what arrives late, so only what goes out counts.
		source.bill();
		let identity = source.broadcast().info().identity.clone();
		Self {
			id: 0,
			expected: Vec::new(),
			expected_changed: false,
			source,
			catalog: Some(catalog),
			cataloged: false,
			filters: Vec::new(),
			feed: Feed::Live(None),
			identity,
			version: VersionNumber::default(),
			pat_version: VersionNumber::default(),
			flagged: None,
			tables: Vec::new(),
			tables_held: Vec::new(),
			psi_due: false,
			revised: false,
			delay,
			generation: 0,
			names: Names::default(),
			tracks: HashMap::new(),
			counters: FxHashMap::default(),
			program_descriptors: Vec::new(),
			program: None,
			si: BTreeMap::new(),
			last_pts: None,
			video_pts: None,
			last_output: None,
			si_flushed: false,
			psi: None,
			last_psi: None,
			epoch: 0,
			emitted_epoch: 0,
			pcr_discontinuity: false,
			schedule: Schedule::new(delay),
			slot_timer: None,
			replay: false,
			queue: VecDeque::new(),
			laying: None,
			liveness: Default::default(),
			rotation: Default::default(),
			video_start: None,
			video_out: None,
			trimmed: 0,
			disabled: Default::default(),
			empty: None,
			mux_rate: None,
			mux_rate_override: None,
			max_mux_rate: DEFAULT_MAX_MUX_RATE,
			max_mux_rate_warned: false,
			joins_unpadded: false,
			led_rate: None,
			audio_floor: None,
			handoff: RateHandoff::Settled,
		}
	}
}
impl<S: Stream> Export<S>
where
	S::Ext: catalog::Catalog,
{
	/// Export `source` as MPEG-TS, driving track subscriptions from `catalog`.
	///
	/// The caller chooses the catalog format and rendition selection on any [`Stream`].
	/// The stream remains owned until the export is dropped or follows another broadcast;
	/// concrete catalog consumers release their subscription and decoder when they end.
	///
	/// Mux each frame `delay` after its release time, like an SRT receiver's TSBPD: its
	/// decode time less its send-ahead.
	///
	/// The send-ahead comes out of the same budget. A frame may go out up to the delay
	/// ahead of its decode time, as far as its PID's decoder buffer holds and as early as the
	/// receiver's buffers admit, so a heavy passage rides the slots before it. Its release
	/// time is that far before its decode time, so it is muxed just as the first slot it may
	/// ride is laid, and each slot goes out the delay after its own time on the source's
	/// clock rather than a delay later still.
	///
	/// The clock is acquired before anything goes out: frames are held until every expected
	/// track has delivered (two delays at most, or the longer of two delays and 2 s while video
	/// whose decode clock counts pictures still holds its first frame) and a track starts a new
	/// group, or for a
	/// delay at most once all have. The track sent latest against its release time sets the clock,
	/// so a joiner runs at the delay from its first output and every frame has the whole delay
	/// to arrive in. A source that sends its video its send-ahead
	/// early, as a TS mux does, is trailed by the delay; one that sends every track at its
	/// decode time, by the delay and the video's send-ahead. The output then keeps the
	/// source's pace and muxes every track in `(release time, PID)` order whatever the
	/// arrival skew between them. Late frames drop, except that a timed SCTE-35 cue with an
	/// upcoming splice can go out up to one PCR interval late. A video track that dropped a
	/// frame resumes at its next keyframe. A source whose clock runs
	/// further off ours than 13818-1 lets the PCR follow fails the export once it has used half
	/// the delay, where a brief network stall only drops what it made late. A feed more than
	/// 0.1 % off real time, as an importer starved of CPU or a path narrower than the media
	/// drained oldest first, is no clock: once it leaves the frames the delay behind, what it made
	/// late drops and the clock re-acquires a delay behind them, as after a pause, once per
	/// timeline, which a pause does not renew: the export fails if they fall that far behind
	/// again once a new upstream group arrived, even after the rate settled between, or once a
	/// track's frames have missed every deadline for ten minutes, as video whose group never
	/// ends. Track subscriptions use the delay as their max age, plus one PCR interval for
	/// sections with a nonzero delay. A live export joins at the edge, and a replay reaches back
	/// the whole delay. The export skips a stalled group once it falls its
	/// subscription's max age behind the newest content (see
	/// [`Consumer`](crate::container::Consumer)), so a stall shorter than the delay loses nothing,
	/// while a group whose tail never arrives makes the start of the next one late.
	///
	/// With a multiplex rate, a frame that cannot arrive by its decode time fails the export,
	/// as does video whose HRD declares a buffer delay past the delay.
	///
	/// A zero `delay` sends each frame by its decode time, holding frames only behind video that
	/// declares no timing while its decode clock holds its pictures for reordering.
	pub fn new(source: crate::Source, catalog: S, delay: Duration) -> Self {
		let program = Program::new(source, catalog, delay);
		Self {
			program,
			auto: false,
			anchored: false,
			jitter: jitter::Buffer::new(delay),
			held: None,
			pending: None,
			next_program: 1,
			active_program: 0,
			follow_until: None,
			follow_timer: None,
			caught_up: None,
			spread: None,
		}
	}

	/// Size the delay from the source instead of the one passed to [`new`](Self::new): 1 s past the
	/// largest `delay + jitter` the catalog declares among the renditions muxed, counting at most a
	/// minute of it.
	///
	/// A source that hands over its media in bursts, such as HLS segments, declares their span as
	/// `jitter`, which a shorter fixed delay would drop as late. The delay follows the catalog until
	/// the program tables are built and stays fixed from there, across a
	/// [followed](Self::follow) broadcast too.
	pub fn with_auto_delay(mut self) -> Self {
		self.auto = true;
		self.resize(MARGIN);
		self
	}

	/// Run `delay` behind the source, before any frame reached the jitter buffer.
	fn resize(&mut self, delay: Duration) {
		self.program.resize(delay);
		if self.jitter.delay() != delay {
			self.jitter = self.jitter.resized(delay);
		}
	}

	/// Size an [auto delay](Self::with_auto_delay) from what `catalog` declares, or take the one
	/// another program already fixed.
	fn size(&mut self, catalog: &Catalog<S::Ext>) {
		if !self.auto || self.program.psi.is_some() {
			return;
		}
		if self.anchored {
			return self.program.resize(self.jitter.delay());
		}
		let video = (catalog.video.renditions.values()).map(|config| (config.delay, config.jitter));
		let audio = (catalog.audio.renditions.values()).map(|config| (config.delay, config.jitter));
		let delay = crate::container::auto::delay(MARGIN, video.chain(audio));
		if delay != self.jitter.delay() {
			tracing::info!(?delay, "sized the TS export delay from the catalog");
		}
		self.resize(delay);
	}

	/// Subscribe only to elementary streams matching any of `filters`, plus all program SI.
	///
	/// An empty list keeps everything. Otherwise the first catalog of each program must
	/// match at least one elementary stream. Later updates may remove all matches and
	/// add new ones. The output is unpadded unless [`Self::with_mux_rate`] sets a rate.
	pub fn with_tracks(mut self, filters: impl IntoIterator<Item = TrackFilter>) -> Self {
		self.program.filters = filters.into_iter().collect();
		self
	}

	/// Pad the output with null packets to `rate` bits per second, whatever the
	/// catalog records. Without this or a track selection the catalog's `mpegts.muxRate`
	/// decides, a packet a slot faster for the export's own clock and framing. The output is
	/// unpadded until the catalog records one, which a TS import does two seconds into a
	/// constant-rate source, and for as long as the delay is too short to send audio ahead at it.
	///
	/// This explicit rate takes precedence over the catalog padding ceiling. Use zero for unpadded output. Returns an error for a nonzero rate at or below one PCR
	/// packet per slot (60,160 b/s) or above 1 Gb/s. A rate under two packets per slot (120,320 b/s)
	/// pads to that, room for the clock and one more.
	pub fn with_mux_rate(mut self, rate: u64) -> crate::Result<Self> {
		ensure_supported!(
			rate == 0 || (schedule::PACKET + 1..=MAX_MUX_RATE).contains(&rate),
			"MPEG-TS multiplex rate {rate} b/s must be 0 (unpadded) or {}..={MAX_MUX_RATE} b/s",
			schedule::PACKET + 1
		);
		self.program.mux_rate_override = Some(rate);
		let rate = (rate != 0).then_some(rate.max(MIN_MUX_RATE));
		self.program.mux_rate = rate;
		self.program.lead_rate(rate);
		self.program.schedule.set_rate(rate);
		Ok(self)
	}

	/// Limit catalog-driven padding to `rate` bits per second. The default is the
	/// approximately 213.7 Mb/s payload ceiling of a DVB-ASI 270 Mb/s link
	/// (CENELEC EN 50083-9 Annex B / ETSI TR 101 891).
	/// Use zero to disable catalog-driven padding. An explicit [`with_mux_rate`](Self::with_mux_rate)
	/// override takes precedence.
	pub fn with_max_mux_rate(mut self, rate: u64) -> Self {
		self.program.max_mux_rate = rate.min(MAX_MUX_RATE);
		self
	}

	/// Read each track from the oldest group the delay still reaches instead of the live
	/// edge, and anchor the clock on the first frame instead of acquiring it, for a test that
	/// writes a broadcast whole before exporting it.
	#[cfg(test)]
	pub(super) fn with_replay(mut self) -> Self {
		self.program.replay = true;
		self.jitter = jitter::Buffer::new(self.program.delay).replay();
		self
	}

	/// Get the next muxed frame.
	///
	/// With a [delay](Self::new), each PCR slot is spread across its interval, seven
	/// packets at a time. Write each [`Frame`]'s `payload` on arrival. Its timestamp is
	/// its first packet's media time, zero for one before the media's zero (pace on
	/// [`Self::clock`], which keeps counting through those), and `keyframe` marks the
	/// first run of a slot that carries a video keyframe. Overdue runs retain their own timestamps. With no
	/// delay or no adjacent slot, a slot goes out whole.
	/// Returns `None` when the broadcast ends. `duration` is always `None`: the
	/// muxer has no use for it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Frame>>> {
		let poll = self.poll_frame(waiter);
		if poll.is_pending() {
			self.caught_up = Some(kio::clock::now());
		} else if matches!(poll, Poll::Ready(Ok(Some(_))))
			&& let Feed::Live(Some(loss)) = &mut self.program.feed
		{
			// Playing buffered output does not spend the follow window.
			loss.since = kio::clock::now();
		}
		poll
	}

	fn poll_frame(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Frame>>> {
		if self.spread.is_some() {
			return self.poll_output(waiter);
		}
		if self.pending.is_some() {
			self.stop_old(waiter)?;
		}
		if let Err(err) = self.prepare(waiter) {
			self.leave(err)?;
		}
		if self.pending.is_some() {
			loop {
				if let Err(err) = self.with_pending(|next| next.prepare(waiter)) {
					self.reject_pending(err)?;
					break;
				}
				self.stop_old(waiter)?;
				self.with_pending(|next| next.await_held());
				let ready = match self.jitter.poll_pending(waiter) {
					Poll::Ready(Ok(ready)) => ready,
					Poll::Ready(Err(err)) => {
						self.reject_pending(err.into())?;
						break;
					}
					Poll::Pending if !self.waiting_for_video(self.selected()) => {
						let Some(ready) = self.jitter.resume_pending() else {
							break;
						};
						ready
					}
					Poll::Pending => break,
				};
				let (leading, waiting) = self.with_pending(|next| -> Result<_> {
					let leading = next.leading(&ready)?;
					let waiting = !leading && next.waiting_for_video(&next.program);
					if !leading && !waiting {
						// A future queued video start can still be cut. Own its Ready
						// before selecting the program, and recheck held audio against it.
						for held in next.jitter.take_pending() {
							if held.generation != ready.generation || next.leading(&held)? {
								next.jitter.discard(&held);
							} else {
								next.jitter.hold_pending(held);
							}
						}
					}
					Ok((leading, waiting))
				})?;
				if leading {
					self.jitter.discard(&ready);
					continue;
				}
				if waiting {
					self.jitter.hold_pending(ready);
					continue;
				}
				for (name, track) in &mut self.program.tracks {
					track.release(name, &mut self.jitter, true)?;
				}
				tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "commit-program", now = ?kio::clock::now(), old = self.program.id, new = ready.track.program, generation = ready.generation, pts = ?ready.item.frame.timestamp, key = ?ready.item.key, decode = ?ready.item.decode);
				self.jitter.commit(ready)?;
				break;
			}
		}

		// Once every source has ended, the tail goes out late if it must: the end of the
		// stream is not a missed deadline.
		self.program.schedule.set_ended(
			!self.program.tracks.is_empty()
				&& self
					.program
					.tracks
					.values_mut()
					.all(|track| track.read != Read::Live || track.source.poll_received(waiter).is_ready()),
		);

		// 4. Mux each frame the jitter buffer lets go (the first carries the buffered
		// PAT/PMT), then lay out every grid slot whose time has come ([`Self::lay_due`]).
		// A shed makes room in each source's jitter window, so read them again.
		if self.program.queue.is_empty() {
			self.skip_clock_hole();
			if self.shed()
				&& let Err(err) = self.fill(waiter)
			{
				self.leave(err)?;
			}
		}
		loop {
			if let Some(out) = ready!(self.poll_output(waiter)?) {
				return Poll::Ready(Ok(Some(out)));
			}
			self.settle()?;
			// Nothing more joins the schedule while a track holds its whole budget. Its slots go out on
			// their timer, or where only a frame settles them, as without a delay, one by one here:
			// that track reads none until some do. What still comes for them goes out late.
			if self.program.full() {
				if self.slot_due().is_some() {
					break;
				}
				if let Some((_, known)) = self.program.schedule.upcoming(false) {
					self.lay(Some(known))?;
				}
				if !self.program.queue.is_empty() {
					continue;
				}
			}
			let ready = match self.held.take() {
				Some(ready) => ready,
				None => match self.hold_for_video().poll_next(waiter) {
					Poll::Ready(ready) => ready?,
					Poll::Pending => break,
				},
			};
			let switching = self.pending.as_ref().is_some_and(|next| ready.track.program == next.id);
			if switching {
				let leading = self.with_pending(|next| next.leading(&ready))?;
				if leading {
					self.jitter.discard(&ready);
					continue;
				}
			}
			if switching && (!self.program.schedule.is_empty() || self.packing()) {
				self.lay(None)?;
				self.held = Some(ready);
				continue;
			}
			if switching {
				self.adopt(&ready)?;
			}
			if ready.generation > self.program.generation {
				if !self.program.schedule.is_empty() || self.packing() {
					// A boundary ends valid media rather than reneging it.
					// Return that tail under the old generation before adopting the new one.
					self.lay(None)?;
					self.held = Some(ready);
					continue;
				}
				self.rewind();
				self.program.generation = ready.generation;
			}
			debug_assert!(
				ready.generation >= self.program.generation,
				"the jitter buffer released an older generation after a newer one"
			);
			if ready.track.program != self.program.id {
				return Poll::Ready(Err(malformed!("a queued frame outlived its publisher program").into()));
			}
			let name = ready.track.name.clone();
			let kind = self.program.tracks.get(&name).context("missing track")?.kind.clone();
			if self.leads_video(&kind, &ready.item) {
				self.jitter.discard(&ready);
			} else {
				let decode = nanos(ready.item.decode);
				if !self.lay_before(nanos(ready.item.key))? {
					self.held = Some(ready);
					continue;
				}
				let mut item = ready.item;
				let bytes = ready.bytes.max(jitter::MAX_BYTES / MAX_QUEUED);
				let listed = self.list(&name)?;
				let track = self.program.tracks.get_mut(&name).context("missing track")?;
				if listed {
					item.held = track.budget.hold(bytes);
					self.mux(&name, item)?;
				} else {
					item.held = track.waiting.hold(bytes);
					track.parked.push_back(item);
				}
				if self.program.delay.is_zero() {
					// Without a clock to lay slots on, a frame settles every slot before its own: a
					// later frame decodes no earlier, so it can be due no earlier than this, less the
					// longest drain of any track.
					let drain = self.max_drain();
					let known = schedule::slot(decode.saturating_sub(drain.as_nanos()));
					self.lay(Some(known))?;
				}
			}
			if self.program.queue.is_empty() && !self.jitter.is_committed() {
				// Releasing a due frame opens room in its source. Read it before parking:
				// a zero-delay slot may need another frame to prove the slot is complete.
				let track = self.program.tracks.get_mut(&name).expect("the released frame's track");
				let live = track.read == Read::Live;
				let filled = track.fill(
					&name,
					waiter,
					&mut Input {
						waiting_for_header: false,
						video_start: self.program.video_out.and(self.program.video_start),
						jitter: &mut self.jitter,
						trimmed: &mut self.program.trimmed,
					},
				);
				let ended = live && track.read != Read::Live;
				if let Err(err) = filled.and_then(|lost| lost.map_or(Ok(()), |err| self.survive(&name, err, waiter))) {
					self.leave(err)?;
				}
				self.raise_audio_floor()?;
				if ended || matches!(self.program.feed, Feed::Retired(_)) {
					self.program.schedule.set_ended(
						self.program
							.tracks
							.values_mut()
							.all(|track| track.read != Read::Live || track.source.poll_received(waiter).is_ready()),
					);
				}
			}
		}
		// A PES's frames leave the jitter buffer together, under its first frame's key
		// ([`Track::release_key`]), so with none due its pack is whole, and without slots
		// running on an empty schedule nothing else would send it on before it is due.
		if self.program.schedule.is_empty() {
			self.flush_packs(|_, _| true)?;
		} else if !self.clock_running()
			&& let Some(index) = self.program.schedule.skip()
		{
			// Nor would a clock skipping to a unit due after it.
			let lead = schedule::slot(self.budget().as_nanos());
			self.flush_packs(|_, due| due <= index + lead)?;
		}
		self.lay_due(waiter)?;
		self.settle()?;
		if let Some(out) = ready!(self.poll_output(waiter)?) {
			return Poll::Ready(Ok(Some(out)));
		}

		// 5. Once every track has drained, nothing more can ride the slots still open, so
		// they go out: at their times on the clock, or at once without one. That's
		// independent of the catalog: a retained track finishes while the broadcast stays
		// live, and holding its tail until the catalog closed would strand it indefinitely.
		// A program that lost its last stream still owes its final PMT and clock slots.
		let settled = (self.program.psi.is_some() || !self.program.tracks.is_empty())
			&& self.program.tracks.values().all(|t| t.read != Read::Live)
			&& self.jitter.is_empty()
			&& self.held.is_none();
		// A replacement can be parked behind an old track's final slot. Flush that slot once
		// every source has ended so `settle` can retire the old PID and unpark the replacement.
		// Parked frames still keep the program alive below, so this cannot emit SI or EOF early.
		if settled {
			if self.slot_due().is_none() {
				self.lay(None)?;
			}
			if let Some(out) = ready!(self.poll_output(waiter)?) {
				return Poll::Ready(Ok(Some(out)));
			}
		}
		let drained = settled && self.program.tracks.values().all(|t| t.parked.is_empty());
		if drained {
			if !self.program.schedule.is_empty() {
				return Poll::Pending;
			}
			// SI emission rides media frames, so a snapshot that arrived behind the
			// last one gets one trailing flush before the stream ends.
			if !matches!(self.program.feed, Feed::Live(_)) && !self.program.si_flushed {
				self.program.si_flushed = true;
				if let Some(out) = self.write_si_tail()? {
					return Poll::Ready(Ok(Some(out)));
				}
			}
		}

		if !self.jitter.is_committed()
			&& let Poll::Ready(key) = self.jitter.poll_starved(waiter, |key| {
				let track = (self.program.tracks.get(&key.name)).filter(|track| track.key == *key)?;
				let ended = track.ended(&self.program.disabled)?;
				Some(ended && self.program.id == 0)
			}) {
			return Poll::Ready(Err(self.empty(&key.name)));
		}

		let pending_ended = !self.jitter.is_committed()
			&& self.pending.as_ref().is_some_and(|pending| {
				let finished = !matches!(pending.feed, Feed::Live(_))
					&& (pending.tracks.is_empty() || pending.tracks.values().all(|track| track.read != Read::Live));
				finished && self.jitter.pending_empty()
			});
		if pending_ended
			&& (drained || self.program.tracks.is_empty())
			&& self.program.schedule.is_empty()
			&& self.program.queue.is_empty()
		{
			return Poll::Ready(Ok(None));
		}

		// End of stream once the catalog is closed too: nothing more can appear.
		if self.pending.is_none()
			&& !matches!(self.program.feed, Feed::Live(_))
			&& (drained || self.program.tracks.is_empty())
		{
			return Poll::Ready(match &mut self.program.feed {
				Feed::Retired(left) => left.take().map_or(Ok(None), Err),
				Feed::Live(_) | Feed::Ended => self.end(),
			});
		}

		Poll::Pending
	}

	/// The end of the stream, or the failure of the first track that wrote nothing of what it read.
	///
	/// A program that replaced another may join too late for its only start, which says nothing of
	/// the delay, so only a lasting loss fails it ([`jitter::Engine::poll_starved`]).
	fn end(&self) -> crate::Result<Option<Frame>> {
		let starved = (self.program.tracks.iter())
			.filter(|_| self.program.id == 0)
			.filter(|(_, track)| track.ended(&self.program.disabled).is_some() && self.jitter.starved(&track.key))
			.min_by_key(|(_, track)| track.pid)
			.map(|(name, _)| name);
		match self.program.empty.as_ref().or(starved) {
			Some(name) => Err(self.empty(name)),
			None => Ok(None),
		}
	}

	fn empty(&self, track: &Name) -> crate::Error {
		crate::Error::EmptyTrack {
			track: track.to_string(),
			delay: self.program.delay,
		}
	}

	/// Write the next run, keeping the current slot on its own clock until it has gone out.
	fn poll_output(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Frame>>> {
		if self.spread.is_none() {
			self.relay()?;
			let Some((frame, tally)) = self.program.queue.pop_front() else {
				return Poll::Ready(Ok(None));
			};
			let index = tally.index;
			let following = self
				.program
				.queue
				.front()
				.map(|(_, tally)| (tally.index, tally.pace))
				.or_else(|| {
					self.slot_settled()
						.map(|(known, _)| (known - 1, self.program.schedule.pace()))
				});
			let now = kio::clock::now();
			let (start, next) = match self.slot_at(index).filter(|at| *at <= now) {
				Some(at) => {
					let start = self.output_at(index, tally.pace).unwrap_or(at);
					let next = following
						.filter(|&(next, pace)| next == index + 1 && pace == tally.pace)
						.and_then(|(next, pace)| self.output_at(next, pace).zip(slot_clock(next, pace).ok()));
					(start, next)
				}
				// A forced drain can lay a slot before it would have run on the clock.
				None => (now, None),
			};
			self.spread = Some((Spread::paced(frame, start, next), tally));
		}

		let (spread, tally) = self.spread.as_mut().expect("a slot to write");
		let opening = spread.sent() == 0;
		let run = ready!(spread.poll_take(&mut self.program.slot_timer, waiter, false));
		if opening {
			if self.program.emitted_epoch != self.program.epoch {
				self.program.liveness.discontinuity();
				self.program.emitted_epoch = self.program.epoch;
			}
			self.program.liveness.written_pcr(tally.pcr);
		}
		let sent = spread.sent() / TsPacket::SIZE;
		while tally.charges.front().is_some_and(|(through, _)| *through <= sent) {
			let (_, charges) = tally.charges.pop_front().expect("a completed unit");
			for charge in charges {
				charge.bill.deliver(charge.bytes);
			}
		}
		self.program.last_output = Some(run.timestamp);
		let run = Frame {
			timestamp: self.program.media(run.timestamp),
			..run
		};
		if spread.deadline().is_some() {
			return Poll::Ready(Ok(Some(run)));
		}

		let (_, tally) = self.spread.take().expect("the finished slot");
		if let Some(tables) = tally.tables
			&& let Some(psi) = &mut self.program.psi
		{
			psi.out = Some(tables);
		}
		for pid in tally.units {
			self.program.liveness.delivered(pid, 1);
		}
		Poll::Ready(Ok(Some(run)))
	}

	/// The trailing SI frame for end of stream. Ordinary tables repeat once; clock
	/// values keep their stamped placement and never re-assert an already emitted time.
	fn write_si_tail(&mut self) -> Result<Option<Frame>> {
		if self.program.psi.is_none() {
			return Ok(None);
		}
		let media = crate::container::later(
			self.program.video_pts.unwrap_or(Timestamp::ZERO),
			self.program.last_pts.unwrap_or(Timestamp::ZERO),
		);
		let pending: Vec<(u16, Vec<Bytes>)> = self
			.program
			.si
			.iter_mut()
			.filter_map(|((pid, _), si)| {
				let sections = if si.clock {
					si.emit(media)?
				} else if !si.active.is_empty() {
					si.active.sections().cloned().collect()
				} else {
					return None;
				};
				Some((*pid, sections))
			})
			.collect();
		if pending.is_empty() {
			return Ok(None);
		}
		let mut out = Vec::new();
		for (pid, sections) in pending {
			for section in &sections {
				self.write_section(&mut out, pid, section)?;
			}
		}
		self.number(&mut out);
		Ok(Some(Frame {
			timestamp: self
				.program
				.last_output
				.map_or(Timestamp::ZERO, |clock| self.program.media(clock)),
			decode: None,
			duration: None,
			payload: Bytes::from(out),
			keyframe: false,
		}))
	}

	fn with_pending<R>(&mut self, run: impl FnOnce(&mut Self) -> R) -> R {
		let mut pending = self.pending.take().expect("a selected program");
		std::mem::swap(&mut self.program, pending.as_mut());
		let result = run(self);
		std::mem::swap(&mut self.program, pending.as_mut());
		self.pending = Some(pending);
		result
	}

	fn leading(&mut self, ready: &jitter::Ready<TrackKey, Queued>) -> Result<bool> {
		let kind = self
			.program
			.tracks
			.get(&ready.track.name)
			.context("missing incoming track")?
			.kind
			.clone();
		Ok(self.leads_video(&kind, &ready.item))
	}

	fn selected(&self) -> &Program<S> {
		self.pending.as_deref().unwrap_or(&self.program)
	}

	fn prepare(&mut self, waiter: &kio::Waiter) -> crate::Result<bool> {
		if matches!(self.program.feed, Feed::Retired(_))
			|| (self.program.id == self.active_program && self.jitter.is_committed())
		{
			return Ok(true);
		}
		// 1. Drain catalog updates, discovering the track layout.
		let loss = match &mut self.program.feed {
			Feed::Live(loss) => loss.take(),
			_ => None,
		};
		// Only the newest of the snapshots already queued matters.
		let mut newest = None;
		while matches!(self.program.feed, Feed::Live(_))
			&& let Some(catalog) = self.program.catalog.as_mut()
		{
			match catalog.poll_next(waiter)? {
				Poll::Ready(Some(snapshot)) => {
					if self.program.filters.is_empty() || self.program.cataloged {
						newest = Some(snapshot.value);
					} else {
						// Check a selection against the first snapshot before a queued revision
						// can supersede it.
						self.update_catalog(snapshot.value)?;
					}
					self.program.cataloged = true;
				}
				Poll::Ready(None) => {
					self.program.feed = Feed::Ended;
					break;
				}
				Poll::Pending => break,
			}
		}
		if let Some(snapshot) = newest {
			self.update_catalog(snapshot)?;
		}

		// The source edit and the ladder it rebuilds can arrive in separate snapshots.
		// An intermediate snapshot still naming the failed source settles nothing.
		if let Some(mut loss) = loss
			&& !self.program.tracks.values().any(|track| track.read == Read::Live)
		{
			loss.tracks.retain(|(name, _)| {
				self.program
					.tracks
					.get(name)
					.is_some_and(|track| track.cataloged && track.failed())
			});
			if !loss.tracks.is_empty() {
				if matches!(self.program.feed, Feed::Live(_)) && waiter.poll_future(loss.timer.as_mut()).is_pending() {
					self.program.feed = Feed::Live(Some(loss));
				} else if let Some((_, err)) = loss.tracks.pop() {
					return Err(err);
				}
			}
		}

		// 1b. Drive the SI subscriptions. Ordinary SI updates its active set; clock
		// revisions wait for their stamped media position in `mux`.
		//
		// Deliberately not part of the first-frame gate below: nothing in SI is
		// something a TS stream cannot begin without (the PAT/PMT are built locally,
		// and receivers acquire the service layer mid-stream by design), whereas
		// gating on it would let a catalog entry that never delivers (a stale
		// announce naming a dead track) hold the programme dark. An entry that
		// resolves late simply starts emitting on its cadence from then on, at most
		// one subscription round-trip behind the media.
		for si in self.program.si.values_mut() {
			si.poll(waiter);
		}

		self.expect_tracks();

		if let RateHandoff::WaitingForSpare { next_epoch, .. } = self.program.handoff
			&& self
				.program_engine()
				.is_some_and(|engine| engine.margin_epoch() >= next_epoch)
		{
			self.advance_audio_lead(false)?;
		}

		// 2. Read each source within its jitter window, or before the program tables
		// are built, hold one per track.
		self.fill(waiter)?;

		// 3. Build the program tables once the layout is resolved and every
		// track's codec config is ready. The tables aren't emitted here: PSI has
		// no media time of its own, so `mux` prepends them to the first frame's
		// packets instead, letting the leading PAT/PMT inherit a real timestamp.
		if self.program.psi.is_none() {
			if self.program.tracks.is_empty() {
				return Ok(false);
			}
			if !self.header_ready() || !self.video_ready() {
				// Hold all output (tables and audio alike) until codec configs resolve
				// and, when the program has a video rendition, its first keyframe is
				// buffered: the stream must begin on that keyframe so the in-band
				// parameter sets lead it. An audio-only program has nothing to wait for.
				return Ok(false);
			}
			self.build_psi()?;
			// Anchor tune-in to the first video keyframe and drop any non-video frame
			// already buffered ahead of it (see `video_start`).
			self.program.video_start = self.first_video_pts();
			if let Some(start) = self.program.video_start {
				for track in self.program.tracks.values_mut() {
					if !matches!(track.kind, Kind::Video(_))
						&& !track.kind.placed()
						&& track.pending.as_ref().is_some_and(|p| p.frame.timestamp < start)
					{
						track.pending = None;
						self.program.trimmed += 1;
					}
				}
			}
			if self.program.id != self.active_program && !self.jitter.has_pending() && !self.jitter.is_committed() {
				tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "prepared", now = ?kio::clock::now(), program = self.program.id, old = self.active_program, tracks = self.program.tracks.len(), video_start = ?self.program.video_start);
				self.jitter.start(
					self.program.tracks.values().map(|track| track.key.clone()),
					self.program.expected.clone(),
				);
				self.program.expected_changed = false;
			}

			// Hand the held frames to the jitter buffer in arrival order, so the
			// earliest anchors its clock, then read on.
			let mut held: Vec<(kio::clock::Instant, Name)> = self
				.program
				.tracks
				.iter()
				.filter_map(|(name, t)| t.pending.as_ref().map(|p| (p.arrived, name.clone())))
				.collect();
			held.sort();
			for (_, name) in held {
				let track = self.program.tracks.get_mut(&name).unwrap();
				let pending = track.pending.take().unwrap();
				track.queue(&name, pending, &mut self.jitter)?;
			}
			self.fill(waiter)?;
		}

		Ok(true)
	}

	/// The program playing failed with `err`. Only a publisher that left is survivable: its
	/// input stops at once, as a follow that runs out stops it, but what it already buffered
	/// goes out on schedule. Without a replacement, the export then reports `err`. A
	/// [`Follower`](super::Follower) carries on into the same identity returning meanwhile
	/// ([`Self::departed`]), whose tracks read on from where they stopped while that output
	/// plays out, and otherwise waits for a return only after the old output has ended.
	///
	/// The program keeps its catalog, whose format the follower subscribes a return with.
	fn leave(&mut self, err: crate::Error) -> crate::Result<()> {
		if !super::follower::left(&err) {
			return Err(err);
		}
		tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "left", now = ?kio::clock::now(), program = self.program.id, committed = self.jitter.is_committed(), %err);
		let left = self.pending.is_none().then_some(err);
		self.follow_timer = None;
		self.follow_until = None;
		self.retire(left)
	}

	fn stop_old(&mut self, waiter: &kio::Waiter) -> crate::Result<()> {
		if matches!(self.program.feed, Feed::Retired(_)) {
			return Ok(());
		}

		let expired = self.follow_until.is_some_and(|until| kio::clock::now() >= until);
		if !expired {
			if let Some(until) = self.follow_until {
				let timer = self
					.follow_timer
					.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(until)));
				if timer.deadline() != until {
					timer.as_mut().reset(until);
				}
				let _ = waiter.poll_future(timer.as_mut());
			}
			return Ok(());
		}
		tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "follow-expired", now = ?kio::clock::now(), program = self.program.id, committed = self.jitter.is_committed());
		self.follow_timer = None;
		self.follow_until = None;
		self.program.catalog = None;
		self.retire(None)
	}

	/// Stop the program's input, reporting `left` once what it already buffered has gone out,
	/// unless a committed replacement's switch drops it.
	fn retire(&mut self, left: Option<crate::Error>) -> crate::Result<()> {
		self.program.feed = Feed::Retired(left);
		for (name, track) in &mut self.program.tracks {
			if track.read == Read::Live {
				if !self.jitter.is_committed() {
					track.depart(name, &mut self.jitter)?;
				}
				track.source.stop();
				track.read = Read::Ended;
			}
		}
		for si in self.program.si.values_mut() {
			si.state = SiState::Done;
		}
		Ok(())
	}

	fn adopt(&mut self, ready: &jitter::Ready<TrackKey, Queued>) -> crate::Result<()> {
		let Some(pending) = self.pending.as_ref() else {
			return Ok(());
		};
		if ready.track.program != pending.id {
			return Ok(());
		}
		let mut next = self.pending.take().expect("checked above");
		tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "adopt", now = ?kio::clock::now(), old = self.program.id, new = next.id, generation = ready.generation, old_pts = ?self.program.last_pts, new_pts = ?ready.item.frame.timestamp, new_key = ?ready.item.key);
		let out = self
			.program
			.psi
			.as_ref()
			.and_then(|psi| psi.out.as_ref())
			.map(|laid| (laid.version, laid.pat_version));
		(next.version, next.pat_version) = out.unwrap_or((self.program.version, self.program.pat_version));
		next.epoch = self.program.epoch;
		next.emitted_epoch = self.program.emitted_epoch;
		// The clock of the last frame returned, until the adopted program returns its own.
		next.last_output = self.program.last_output;
		if out.is_some() {
			next.version.increment();
			next.pat_version.increment();
			next.epoch += 1;
			next.flagged = Some(HashSet::new());
			next.pcr_discontinuity = true;
		}
		// Tables were prepared under the incoming layout, but no packet has left it yet.
		next.psi = None;
		self.active_program = next.id;
		self.jitter.adopted();
		self.program = *next;
		self.program.generation = ready.generation;
		self.follow_until = None;
		self.follow_timer = None;
		self.build_psi()?;
		Ok(())
	}

	/// Read each source within its jitter window.
	///
	/// Before the program tables are built, each track holds its first frame instead,
	/// and slices that arrive before their codec config resolves are dropped: a receiver
	/// joining mid-GOP can't use them, and parking them would stop us polling for the
	/// keyframe that carries the parameter sets. [`ExportSource`] has already transformed
	/// Annex-B input into length-prefixed form and resolved the avcC/hvcC.
	fn fill(&mut self, waiter: &kio::Waiter) -> crate::Result<()> {
		self.hold_for_video();
		// A live holder may read its tail after the replacement has fixed its first DTS.
		// Only a stopped holder has a final floor. Once the replacement queues a frame,
		// its own clock governs the rest of the group and every group after it.
		let tracks = &mut self.program.tracks;
		if self.program.psi.is_some() && tracks.values().any(|track| !track.listed && track.released.is_none()) {
			let held: HashMap<_, _> = tracks
				.values()
				.filter(|track| track.listed)
				.map(|track| {
					let floor = match track.read {
						Read::Live => Floor::Pending,
						_ => track.decode_floor,
					};
					(track.pid, floor)
				})
				.collect();
			for track in tracks.values_mut().filter(|track| !track.listed) {
				if track.released.is_none()
					&& let Some(&floor) = held.get(&track.pid)
				{
					track.decode_floor = floor;
				}
			}
		}
		let mut input = Input {
			waiting_for_header: self.program.psi.is_none(),
			video_start: self.program.video_out.and(self.program.video_start),
			jitter: &mut self.jitter,
			trimmed: &mut self.program.trimmed,
		};
		let mut lost = Vec::new();
		for (name, track) in &mut self.program.tracks {
			if let Some(err) = track.fill(name, waiter, &mut input)? {
				lost.push((name.clone(), err));
			}
		}
		self.raise_audio_floor()?;
		lost.into_iter()
			.try_for_each(|(name, err)| self.survive(&name, err, waiter))
	}

	/// Raise the multiplex to the [`AudioFloor`] the frames read so far need, before any of them
	/// is laid: every read calls this.
	///
	/// A faster multiplex only shortens how far ahead audio goes ([`audio_reach`]), so unlike a
	/// rate the catalog revises, it needs no handoff: it takes over from the next slot, and no
	/// copy of the tables still queued puts a slower one back ([`schedule::Schedule::raise_rate`]).
	fn raise_audio_floor(&mut self) -> Result<()> {
		let Some(floor) = &self.program.audio_floor else {
			return Ok(());
		};
		let rate = floor.rate(|name| self.program.largest(name));
		if self.program.mux_rate_override.is_none() && rate > self.program.max_mux_rate {
			if !self.program.max_mux_rate_warned {
				tracing::warn!(
					rate,
					max = self.program.max_mux_rate,
					"catalog MPEG-TS padding exceeds export ceiling; exporting unpadded"
				);
				self.program.max_mux_rate_warned = true;
			}
			self.program.mux_rate = None;
			self.program.audio_floor = None;
			return Ok(());
		}
		if self.program.mux_rate.is_some_and(|current| current >= rate) {
			return Ok(());
		}
		self.program.mux_rate = Some(rate);
		let led = self.program.led_rate.map(|led| led.max(rate));
		if self.program.lead_rate(led) {
			self.hold_audio_buffers();
		}
		self.program.schedule.raise_rate(rate);
		self.advance_audio_lead(false)
	}

	/// Whether the export outlives the failure of track `name`, which [`Track::fill`] ended.
	///
	/// While another track still reads, only that rendition ends: a publisher that loses a
	/// source, such as a microphone, may list a replacement, which joins like any new rendition.
	/// The last reader can end before the catalog withdrawing it arrives on its own stream.
	fn survive(&mut self, name: &Name, err: crate::Error, waiter: &kio::Waiter) -> crate::Result<()> {
		self.program.expected.retain(|key| key.name != *name);
		self.program.expected_changed = true;
		self.expect_tracks();
		if !self.program.tracks[name].cataloged {
			return Ok(());
		}
		if !self.program.tracks.values().any(|track| track.read == Read::Live) {
			let Feed::Live(loss) = &mut self.program.feed else {
				return Err(err);
			};
			// A static catalog may never publish again. Give the update the playout
			// budget, with one output slot for an unpaced export.
			let pending = loss.get_or_insert_with(|| Loss {
				tracks: Vec::new(),
				since: kio::clock::now(),
				timer: Box::pin(kio::clock::sleep(self.program.delay.max(PCR_INTERVAL))),
			});
			if waiter.poll_future(pending.timer.as_mut()).is_ready() {
				return Err(err);
			}
			pending.tracks.push((name.clone(), err));
			return Ok(());
		}
		tracing::warn!(track = %name, %err, "rendition failed; the export keeps its other media");
		Ok(())
	}

	fn expect_tracks(&mut self) {
		if !self.program.expected_changed {
			return;
		}
		if self.program.id == self.active_program {
			self.jitter.expect(self.program.expected.clone());
		} else if self.jitter.has_pending() || self.jitter.is_committed() {
			self.jitter.expect_pending(
				self.program.tracks.values().map(|track| track.key.clone()),
				self.program.expected.clone(),
			);
		} else {
			return;
		}
		self.program.expected_changed = false;
	}

	fn update_catalog(&mut self, mut catalog: Catalog<S::Ext>) -> Result<()> {
		let mut mpegts = catalog.ext.mpegts_mut().map(std::mem::take).unwrap_or_default();
		mpegts.validate_catalog(&catalog, self.program.source.path())?;
		let Program {
			disabled,
			tracks,
			names,
			..
		} = &mut self.program;
		disabled.update(&catalog, |name| tracks.contains_key(name), |name| names.intern(name));
		self.program.source.retain_selectable(&mut catalog);
		let excluded = if self.program.filters.is_empty() {
			HashSet::new()
		} else {
			let excluded = select::retain(&self.program.filters, &mut catalog, &mut mpegts);
			let matched = !catalog.video.renditions.is_empty()
				|| !catalog.audio.renditions.is_empty()
				|| !mpegts.tracks.is_empty();
			ensure_supported!(
				matched || self.program.cataloged || self.program.psi.is_some(),
				"TS track selection matched no elementary stream in the first catalog"
			);
			// The source rate describes the entire multiplex.
			mpegts.mux_rate = None;
			excluded
		};
		self.size(&catalog);
		self.program.rotation.check(&catalog.video, "MPEG-TS");
		let catalog_rate = mpegts.mux_rate.unwrap_or_default();
		self.program.program_descriptors = mpegts.program_descriptors.clone();
		self.program.program = mpegts.program.clone();
		// The desired track set: media renditions plus the verbatim streams.
		let mut listed: BTreeSet<&str> = BTreeSet::new();
		listed.extend(catalog.video.renditions.keys().map(String::as_str));
		listed.extend(catalog.audio.renditions.keys().map(String::as_str));
		for (name, track) in mpegts.tracks.iter() {
			if track.verbatim.is_some() || track.pes_packet.is_some() {
				listed.insert(name);
			}
		}
		let active: BTreeSet<Name> = (listed.into_iter())
			.map(|name| self.program.names.intern(name))
			.collect();

		// Audio goes out at most half the delay ahead (`audio_reach`).
		self.program.audio_floor =
			(self.program.mux_rate_override.is_none() && catalog_rate != 0 && self.program.delay < 2 * PCR_INTERVAL)
				.then(|| AudioFloor::new(padded(catalog_rate), &catalog, &mut self.program.names));
		let mux_rate = match (self.program.mux_rate_override, &self.program.audio_floor) {
			(Some(rate), _) => (rate != 0).then_some(rate.max(MIN_MUX_RATE)),
			(None, Some(floor)) => Some(floor.rate(|name| self.program.largest(name))),
			(None, None) => (catalog_rate != 0).then_some(catalog_rate).map(padded),
		};
		let mux_rate =
			mux_rate.filter(|rate| self.program.mux_rate_override.is_some() || *rate <= self.program.max_mux_rate);
		if mux_rate.is_none() && catalog_rate != 0 && self.program.mux_rate_override.is_none() {
			if !self.program.max_mux_rate_warned {
				tracing::warn!(
					rate = catalog_rate,
					max = self.program.max_mux_rate,
					"catalog MPEG-TS padding exceeds export ceiling; exporting unpadded"
				);
				self.program.max_mux_rate_warned = true;
			}
			self.program.audio_floor = None;
		} else if mux_rate.is_some() {
			self.program.max_mux_rate_warned = false;
		}
		let rate_changed = self.program.mux_rate != mux_rate;
		self.program.mux_rate = mux_rate;
		// Before any audio takes the rate up, which the video would then fail.
		if rate_changed {
			self.program.decline_rate();
		}
		if self.program.psi.is_none() && !self.program.joins_unpadded {
			self.program.lead_rate(self.program.mux_rate);
			self.program.schedule.set_rate(self.program.mux_rate);
		}

		// Reconcile the SI subscriptions with the catalog's map. Entries may appear
		// after the PAT/PMT is built (a table acquired late): they ride standalone
		// PIDs outside the program, so unlike the elementary tracks below they are
		// not part of the latched layout.
		let schedule = &mut self.program.schedule;
		self.program.si.retain(|key, _| {
			let kept = mpegts.si.get(&key.0).is_some_and(|t| t.contains_key(&key.1));
			if !kept {
				schedule.forget_si(*key);
			}
			kept
		});
		for pid in mpegts.si.keys() {
			ensure!(*pid != self.pmt_pid(), "mpegts.si PID {pid} collides with the PMT");
		}
		for (pid, tables) in mpegts.si.iter() {
			for (table_id, entry) in tables.iter() {
				match self.program.si.get_mut(&(*pid, *table_id)) {
					// A repointed entry (same key, new track) rebuilds the subscription:
					// the old track is a restarted or replaced publisher's leftover, and
					// staying attached would repeat its stale sections forever. The last
					// snapshot carries across so emission never goes dark mid-swap.
					Some(existing) if existing.track != entry.track => {
						let mut replacement =
							SiTrack::new(&self.program.source, (*table_id, entry), self.program.delay);
						// An inline entry already holds its snapshot; only a track entry
						// has nothing to emit until its first group lands.
						if replacement.active.is_empty() {
							replacement.active = std::mem::take(&mut existing.active);
							replacement.dirty = existing.dirty;
						} else {
							replacement.dirty = replacement.active != existing.active;
						}
						replacement.last_emit = existing.last_emit;
						replacement.position = existing.position;
						if existing.interval != entry.interval {
							self.program
								.schedule
								.retime_si((*pid, *table_id), SiTrack::cadence(entry.interval));
						}
						*existing = replacement;
					}
					Some(existing) => {
						if existing.interval != entry.interval {
							existing.interval = entry.interval;
							self.program
								.schedule
								.retime_si((*pid, *table_id), SiTrack::cadence(entry.interval));
						}
						// Inline sections arrive with the catalog itself, so a revised
						// table shows up here rather than on a track.
						if !entry.sections.is_empty() {
							let snapshot = SiTrack::inline(entry);
							if existing.active != snapshot {
								existing.active = snapshot;
								existing.dirty = true;
							}
						}
					}
					None => {
						self.program.si.insert(
							(*pid, *table_id),
							SiTrack::new(&self.program.source, (*table_id, entry), self.program.delay),
						);
					}
				}
			}
		}

		// A returning rendition may have moved. Check its announced configuration
		// before resubscribing could replace the old target and hide that move.
		self.rebind(&catalog)?;
		if self.program.psi.is_some() {
			self.resubscribe(&catalog, &mpegts)?;
			// A listed track keeps its PID, kind and descriptors, which its packets went out
			// under, even when the catalog moves it to another track: a stream the source
			// revises comes under a new name. The timing is not fixed: a `jitter` or
			// `framerate` the publisher declares after the tables still sizes the decode clock.
			for (name, config) in catalog.video.renditions.iter() {
				let program = &mut self.program;
				let track = program.names.get(name).and_then(|name| program.tracks.get_mut(name));
				if let Some(track) = track.filter(|track| track.listed) {
					track.timing.configure(config, &track.source, name)?;
				}
			}
			// A listed track drains to its own end. Once withdrawn, either a finish or a
			// drop ends it cleanly. One the PMT does not list yet is read no further,
			// so only its buffered media goes out. A name that returns before that is
			// gone is the same stream, so it is read on.
			for (name, track) in self.program.tracks.iter_mut() {
				track.cataloged = active.contains(name);
				match track.read {
					// A language or PID can stop matching while its source keeps publishing.
					// Drop demand now and let only already buffered frames drain.
					// Either may be selected or listed again and read on mid-group ([`Track::depart`]).
					Read::Live | Read::Stale | Read::Withdrawn if !track.cataloged && excluded.contains(&**name) => {
						track.depart(name, &mut self.jitter)?;
						track.source.stop();
						track.read = Read::Unselected;
					}
					Read::Withdrawn if track.cataloged => track.read = Read::Live,
					Read::Live if !track.cataloged && !track.listed => {
						track.depart(name, &mut self.jitter)?;
						track.read = Read::Withdrawn;
					}
					_ => {}
				}
			}
			self.revise()?;
			self.move_pmt(&mpegts)?;
		}

		// Assign a PID to every desired track the PMT does not list yet: prefer the original
		// recorded in the `mpegts` section, then fill the rest from FIRST_ES_PID. The importer
		// fills PIDs, descriptors, and stream_ids across several catalog publishes, so this runs
		// every snapshot until the PMT lists the track, which is *refreshed*, not latched from
		// the first (partial) snapshot. A recorded PID may take over one a stream the catalog
		// dropped still drains on ([`Self::list`]); any other PID the PMT lists is taken.
		let mut taken = HashSet::from([0x0000, 0x1FFF]);
		taken.extend(self.pmt_pids());
		// The clock's own PID is taken, unless it waits for the track on it to list (a retag's
		// replacement, [`Self::revise`]): that track alone may keep it.
		let clock = self.program.psi.as_ref().and_then(|psi| psi.own_clock());
		let holder = clock.and_then(|pid| {
			(self.program.tracks.iter())
				.find(|(_, track)| track.cataloged && !track.listed && !track.failed() && track.pid == pid)
				.map(|(name, _)| name.clone())
		});
		let reserved =
			|name: &Name, pid: u16| holder.as_ref().is_some_and(|holder| holder != name) && Some(pid) == clock;
		if holder.is_none() {
			taken.extend(clock);
		}
		taken.extend(
			self.program
				.tracks
				.values()
				.filter(|t| t.listed && t.cataloged)
				.map(|t| t.pid),
		);
		let mut joining: Vec<&Name> = active
			.iter()
			.filter(|name| {
				self.program
					.tracks
					.get(*name)
					.is_none_or(|track| !track.listed && !track.failed())
			})
			.collect();
		// By name, so the PIDs don't depend on the order the catalog listed them in.
		joining.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
		let mut pids: BTreeMap<Name, u16> = BTreeMap::new();
		for &name in &joining {
			if let Some(pid) = mpegts.recorded(&catalog, name).map(|t| t.pid)
				&& !taken.contains(&pid)
				&& !reserved(name, pid)
			{
				taken.insert(pid);
				pids.insert(name.clone(), pid);
			}
		}
		taken.extend(
			self.program
				.tracks
				.values()
				.filter(|track| track.listed && !track.cataloged)
				.map(|track| track.pid),
		);
		for &pid in mpegts.si.keys() {
			ensure!(taken.insert(pid), "mpegts.si PID {pid} collides with a program PID");
		}
		for &name in &joining {
			if !pids.contains_key(name) {
				let pid = (FIRST_ES_PID..0x1fff)
					.find(|pid| !taken.contains(pid) && !reserved(name, *pid))
					.context("TS export has no unused PID for an elementary stream")?;
				taken.insert(pid);
				pids.insert(name.clone(), pid);
			}
		}

		// Reuse each joining track's source (and any pending frame) by name; refresh its PID,
		// kind, and descriptors from this snapshot, and start over on one the catalog moved to
		// another track. Before the tables, drop tracks no longer present; after them, a track
		// the catalog dropped stays until what it holds is gone ([`Self::settle`]).
		let mut old: HashMap<Name, Track> = self
			.program
			.tracks
			.extract_if(|name, _| pids.contains_key(name))
			.collect();
		if self.program.psi.is_none() {
			self.program
				.tracks
				.retain(|name, track| active.contains(name) && track.failed());
		}
		for (name, config) in catalog.video.renditions.iter() {
			let Some((name, &pid)) = self.program.names.get(name).and_then(|name| pids.get_key_value(name)) else {
				continue;
			};
			let kind = video_kind(config, name)?;
			let reused = old
				.remove(name)
				.filter(|track| track.source.reads(&self.program.source, name, config));
			let mut track = match reused {
				Some(track) => track,
				None => {
					match ExportSource::for_video(&self.program.source, name, config, subscribed(self.program.delay))?
						.map(|s| at_edge(skipping(s, self.program.delay), self.program.replay))
					{
						Some(source) => Track::new(source, kind.clone(), self.program.schedule.origin()),
						None => continue,
					}
				}
			};
			track.kind = kind;
			track.timing.configure(config, &track.source, name)?;
			self.refresh(name, track, pid, track_descriptors(&mpegts, &catalog, name));
		}
		for (name, config) in catalog.audio.renditions.iter() {
			let Some((name, &pid)) = self.program.names.get(name).and_then(|name| pids.get_key_value(name)) else {
				continue;
			};
			let kind = audio_kind(config, name)?;
			let reused = old
				.remove(name)
				.filter(|track| track.source.reads(&self.program.source, name, config));
			let mut track = match reused {
				Some(track) => track,
				None => {
					match ExportSource::for_audio(&self.program.source, name, config, subscribed(self.program.delay))?
						.map(|s| at_edge(skipping(s, self.program.delay), self.program.replay))
					{
						Some(source) => Track::new(source, kind.clone(), self.program.schedule.origin()),
						None => continue,
					}
				}
			};
			let descriptors = track_descriptors(&mpegts, &catalog, name);
			let mut buffer = match kind {
				Kind::Ac3 | Kind::Eac3 if dvb_dolby(&descriptors) => DVB_DOLBY_BUFFER,
				_ => audio_buffer(config, &kind),
			};
			// Refresh the receiver model without forgetting how far ahead we keyed the track.
			if let Some(previous) = track.buffer {
				buffer.reach = previous.reach;
			}
			track.buffer = Some(buffer);
			track.kind = kind;
			self.refresh(name, track, pid, descriptors);
		}
		for (name, entry) in mpegts.tracks.iter() {
			let Some((name, &pid)) = self.program.names.get(name).and_then(|name| pids.get_key_value(name)) else {
				continue;
			};
			let kind = match (&entry.verbatim, &entry.pes_packet) {
				(Some(verbatim), _) => Kind::Verbatim {
					stream_type: verbatim.stream_type,
				},
				(None, Some(pes)) => Kind::PesPacket {
					stream_type: pes.stream_type,
				},
				(None, None) => continue,
			};
			let mut track = match old.remove(name) {
				Some(track) => track,
				None => Track::new(
					stream_edge(
						stream_source(&self.program.source, name, &kind, self.program.delay)?,
						&kind,
						self.program.replay,
					),
					kind.clone(),
					self.program.schedule.origin(),
				),
			};
			track.buffer = verbatim_buffer(&kind, &entry.descriptors);
			track.kind = kind;
			self.refresh(name, track, pid, entry.descriptors.clone());
		}
		self.advance_audio_lead(rate_changed)?;
		// The clock anchors on whichever track a source sends latest against its decode time
		// (audio just in time while video runs most of a second ahead), so it waits to hear
		// from each continuous one: audio, video, and the passthrough streams the schedule
		// models (teletext). Not from sparse ones such as SCTE-35, subtitles or ID3,
		// which would hold every join for the full bound.
		let continuous = self
			.program
			.tracks
			.iter()
			.filter(|(_, track)| track.read == Read::Live)
			.filter(|(_, track)| track.continuous());
		self.program.expected = continuous.map(|(_, track)| track.key.clone()).collect();
		self.program.expected_changed = true;
		let Program { names, tracks, .. } = &mut self.program;
		names.retain(|name| active.contains(name) || tracks.contains_key(name));
		Ok(())
	}

	/// A replacement acquires its own clock beside the one playing.
	fn program_engine(&self) -> Option<&jitter::Engine<TrackKey, Queued>> {
		if self.program.id == self.active_program {
			Some(&self.jitter)
		} else {
			self.jitter.replacement_engine()
		}
	}

	fn advance_audio_lead(&mut self, rate_changed: bool) -> Result<()> {
		let engine = self.program_engine().filter(|_| self.program.psi.is_some());
		let epoch = engine.map_or(0, |engine| engine.margin_epoch());
		let short = engine
			.and_then(|engine| engine.lasting_margin())
			.filter(|&margin| margin < 0.0);
		let spare = engine.and_then(|engine| engine.spare_seen()).map(|seen| {
			Duration::try_from_secs_f64(seen)
				.unwrap_or_default()
				.saturating_sub(PCR_INTERVAL)
		});
		let program = &mut self.program;
		let window = schedule::slot(program.delay.as_nanos());
		let (retry, stalled_windows, warned) = match program.handoff {
			RateHandoff::WaitingForSpare {
				next_epoch,
				stalled_windows,
				warned,
			} => (epoch >= next_epoch, stalled_windows, warned && !rate_changed),
			_ => (false, 0, false),
		};
		// A replacement of an unpadded output has shown no spare before its first frame goes out,
		// so it starts unpadded too if its rate needs audio sent further ahead.
		let starting = program.joins_unpadded && program.tracks.values().all(|track| track.released.is_none());
		let mut newest = None;
		let mut waiting = false;
		let mut without_lead = false;
		let mut grew = false;
		for (name, track) in &mut program.tracks {
			track.padded = program.led_rate.is_some();
			let Some(buffer) = track
				.buffer
				.as_mut()
				.filter(|_| track.kind.class() == super::stats::Class::Audio)
			else {
				continue;
			};
			let wanted = audio_reach(buffer, program.mux_rate, program.delay);
			let slots = |reach| schedule::ahead(Some(&Buffer { reach, ..*buffer }), window);
			if starting {
				let unpadded = audio_reach(buffer, program.led_rate, program.delay);
				waiting |= slots(wanted) > slots(unpadded);
				buffer.reach = unpadded;
				continue;
			}
			let Some((decode, ..)) = track.released else {
				buffer.reach = wanted;
				continue;
			};
			if !rate_changed && !retry {
				continue;
			}
			let carried = slots(audio_reach(buffer, program.led_rate, program.delay).min(buffer.reach));
			let target = slots(wanted);
			if target <= carried {
				buffer.reach = wanted;
				continue;
			}
			if let Some(margin) = short.filter(|_| rate_changed) {
				tracing::warn!(
					track = %name,
					rate = program.mux_rate,
					delay = ?program.delay,
					short_ms = (-margin * 1e3).round(),
					"the delay is shorter than the source sends audio ahead, so the output is not padded to its multiplex rate; raise the delay"
				);
			}
			let before = slots(buffer.reach);
			let reach = match (spare, program.handoff) {
				(Some(_), RateHandoff::WaitingForSpare { .. }) if !retry => buffer.reach.min(wanted),
				(Some(spare), _) => wanted.min(buffer.reach.saturating_add(spare)),
				_ => wanted,
			};
			let after = slots(reach);
			grew |= after > before;
			waiting |= after < target;
			without_lead |= after == carried;
			buffer.reach = reach;
			newest = newest.max(Some(nanos(decode)));
		}
		if starting {
			program.handoff = match waiting {
				true => RateHandoff::WaitingForSpare {
					next_epoch: epoch + 1,
					stalled_windows: 0,
					warned: false,
				},
				false => RateHandoff::Settled,
			};
			return Ok(());
		}
		if !rate_changed && !retry {
			return Ok(());
		}
		// A window already underway includes old keys. Only the following whole
		// window measures the spare left after moving the keys.
		let stalled_windows = if grew {
			0
		} else {
			stalled_windows.saturating_add(u8::from(retry))
		};
		// Two windows without progress can straddle a stall. Settle for partial
		// lead only if every affected track has gained a usable slot, or needs none.
		let stalled = waiting && stalled_windows >= 2;
		let blocked = stalled && without_lead && !program.fits_without_lead();
		if blocked && !warned {
			tracing::warn!(
				rate = program.mux_rate,
				delay = ?program.delay,
				"the source leaves too little of the delay to send audio further ahead, which its multiplex rate may need, so the output is not padded yet; set --mux-rate or raise --delay to avoid the wait"
			);
		}
		program.handoff = if blocked || (waiting && !stalled) {
			let next_epoch = match program.handoff {
				RateHandoff::WaitingForSpare { next_epoch, .. } if !retry => next_epoch,
				_ => epoch + if grew { 2 } else { 1 },
			};
			RateHandoff::WaitingForSpare {
				next_epoch,
				stalled_windows,
				warned: warned || blocked,
			}
		} else if let Some(decode) = newest {
			RateHandoff::Draining {
				from: schedule::slot(decode) + 1,
			}
		} else {
			program.revised |= program.led_rate != program.mux_rate;
			RateHandoff::Settled
		};
		Ok(())
	}

	/// Keep `track` under `name` with this snapshot's PID and descriptors.
	fn refresh(&mut self, name: &Name, mut track: Track, pid: u16, descriptors: Vec<catalog::Descriptor>) {
		track.key = TrackKey::new(self.program.id, name);
		track.pid = pid;
		track.descriptors = descriptors;
		self.program.tracks.insert(name.clone(), track);
	}

	/// Point each stale track this snapshot lists at the returned broadcast.
	///
	/// The PIDs and PMT stay as announced. A track the returned catalog does not list stays
	/// stale, silent on its PID. The same identity carries the same content, so each track reads
	/// on right after the last frame it read ([`ExportSource::resuming`]): nothing is replayed,
	/// and a frame that comes too late drops as any other does. A track that read nothing starts
	/// at the live edge instead, its playhead jumping from wherever the old subscription stopped,
	/// so its first frame counts as a skip: late frames drop, and a leap ahead opens a new
	/// generation.
	fn resubscribe(&mut self, catalog: &Catalog<S::Ext>, mpegts: &catalog::Mpegts) -> Result<()> {
		let delay = self.program.delay;
		let replay = self.program.replay;
		for (name, track) in self.program.tracks.iter_mut() {
			if !matches!(track.read, Read::Stale | Read::Unselected) {
				continue;
			}
			let mut resume = track.source.resume();
			// A flush settled the group's decode clock before its reordering was known, so the
			// rest of the group may not fit it: read on from the next group instead.
			let cut = track.declared.as_ref().is_some_and(DeclaredClock::forced)
				&& track.declared_group.is_some_and(|group| resume.past_group(group));
			let resumed = |source: ExportSource| match resume.read() {
				true => source.resuming(&resume),
				false => at_edge(source, replay),
			};
			let source = if let Some(config) = catalog.video.renditions.get(&**name) {
				ExportSource::for_video(&self.program.source, name, config, subscribed(delay))?
					.map(|s| resumed(skipping(s, delay)))
			} else if let Some(config) = catalog.audio.renditions.get(&**name) {
				ExportSource::for_audio(&self.program.source, name, config, subscribed(delay))?
					.map(|s| resumed(skipping(s, delay)))
			} else if mpegts
				.tracks
				.get(&**name)
				.is_some_and(|t| t.verbatim.is_some() || t.pes_packet.is_some())
			{
				let source = stream_source(&self.program.source, name, &track.kind, delay)?;
				Some(match resume.read() {
					true => source.resuming(&resume),
					false => stream_edge(source, &track.kind, replay),
				})
			} else {
				None
			};
			let Some(source) = source else {
				continue;
			};
			// A new subscription at the edge counts as cutting whatever group the old one was
			// reading, as does reading on past the rest of it; one that reads on counts its own.
			let jumped = u64::from(!resume.read() || cut);
			track.base.0 += track.source.markers();
			track.base.1 += track.source.skips() + jumped;
			track.base.2 += track.source.cuts() + jumped;
			track.source = source;
			track.subscribed = kio::clock::now();
			track.read = Read::Live;
		}
		Ok(())
	}

	/// Move a listed rendition when the catalog points it at another track or broadcast.
	/// A failed source may also be repointed, so a failed rendition can join again as
	/// soon as a catalog snapshot points it at a new source.
	///
	/// The PID, PMT and lane stay as announced, and so does the kind the track's frames are
	/// framed under as they go out, so the new track must have the same kind: an AAC track keeps
	/// its configuration. Video parameter sets ride with each frame and may change. The new
	/// source continues the old one ([`ExportSource::continuing`]), and the frames the old one
	/// left held for their DTS go out first.
	fn rebind(&mut self, catalog: &Catalog<S::Ext>) -> Result<()> {
		let delay = self.program.delay;
		for (name, track) in self
			.program
			.tracks
			.iter_mut()
			.filter(|(_, track)| track.listed || track.failed())
		{
			let (source, kind) = if let Some(config) = catalog.video.renditions.get(&**name) {
				if track.source.reads(&self.program.source, name, config) {
					continue;
				}
				let source = ExportSource::for_video(&self.program.source, name, config, subscribed(delay))?
					.map(|s| skipping(s, delay));
				(source, video_kind(config, name)?)
			} else if let Some(config) = catalog.audio.renditions.get(&**name) {
				if track.source.reads(&self.program.source, name, config) {
					continue;
				}
				let source = ExportSource::for_audio(&self.program.source, name, config, subscribed(delay))?
					.map(|s| skipping(s, delay));
				(source, audio_kind(config, name)?)
			} else {
				continue;
			};
			let Some(source) = source else {
				continue;
			};
			let same = match (&kind, &track.kind) {
				(Kind::Aac { config, .. }, Kind::Aac { config: old, .. }) => config == old,
				(kind, old) => kind == old,
			};
			ensure_supported!(
				!track.listed || same,
				"TS track layout changed after PAT/PMT was emitted: '{name}' moved to a track announced differently"
			);
			track.release(name, &mut self.jitter, true)?;
			track.clock = DecodeClock::default();
			track.declared = None;
			track.source = source.continuing(&track.source);
			track.read = Read::Live;
			track.subscribed = kio::clock::now();
		}
		Ok(())
	}

	/// How many frames were dropped for missing their deadline.
	#[cfg(test)]
	pub(super) fn dropped(&self) -> u64 {
		self.jitter.dropped()
	}

	/// Whether the release clock heard of an upstream gap.
	#[cfg(test)]
	pub(super) fn gapped(&self) -> bool {
		self.jitter.gapped()
	}

	/// Snapshot the access units each elementary stream has written, how long each has been
	/// quiet on the PCR the output carries, and how the release clock is keeping up with the
	/// source.
	///
	/// A track stalled upstream stops advancing its row while the PSI and the other PIDs
	/// keep flowing, which nothing graded on the output bytes alone can see. The rows are
	/// empty until the program tables are built. Cheap enough to poll per frame.
	pub fn stats(&self) -> super::stats::Export {
		let mut stats = super::stats::Export {
			release: super::stats::Release::of(&self.jitter),
			..Default::default()
		};
		stats.release.trimmed += self.program.trimmed;
		stats.release.gaps = self
			.program
			.tracks
			.values()
			.map(|track| {
				let skips = track.base.1 + track.source.skips();
				skips - (track.base.0 + track.source.markers())
			})
			.sum();
		if self.program.psi.is_none() {
			return stats;
		}
		for track in self.program.tracks.values().filter(|track| track.listed) {
			let (units, quiet) = self.program.liveness.stream(track.pid);
			let row = super::stats::Stream {
				track: track.kind.suffix().to_string(),
				class: track.kind.class(),
				units,
				quiet,
				..Default::default()
			};
			stats.streams.insert(track.pid, row);
		}
		stats
	}

	/// How many access units are waiting in the jitter buffer or a decode clock.
	#[cfg(test)]
	pub(super) fn buffered(&self) -> usize {
		self.jitter.len()
			+ self
				.program
				.tracks
				.values()
				.map(|track| track.clock.len())
				.sum::<usize>()
	}

	/// How many tracks the export carries, listed or not.
	#[cfg(test)]
	pub(super) fn tracks(&self) -> usize {
		self.program.tracks.len()
	}

	/// `pid`'s access units and how long it has been quiet, as [`Self::stats`] reads them.
	#[cfg(test)]
	pub(super) fn liveness(&self, pid: u16) -> (u64, Option<Duration>) {
		self.program.liveness.stream(pid)
	}

	/// The track the PMT lists on `pid`.
	#[cfg(test)]
	pub(super) fn listed_on(&self, pid: u16) -> Option<&str> {
		self.program
			.tracks
			.iter()
			.find(|(_, track)| track.listed && track.pid == pid)
			.map(|(name, _)| &**name)
	}

	/// Take the next frame due out of the jitter buffer and hold it, as a generation boundary
	/// holds the new generation's first frame behind the old one's tail. Returns its PID.
	#[cfg(test)]
	pub(super) fn hold_next(&mut self) -> Option<u16> {
		let Poll::Ready(Ok(ready)) = self.jitter.poll_next(&kio::Waiter::noop()) else {
			return None;
		};
		let pid = self.program.tracks.get(&ready.track.name)?.pid;
		self.held = Some(ready);
		Some(pid)
	}

	/// Whether the schedule holds units still to go out.
	#[cfg(test)]
	pub(super) fn queued(&self) -> bool {
		self.program.schedule.queued()
	}

	#[cfg(test)]
	pub(super) fn holding_replacement(&self) -> bool {
		self.held
			.as_ref()
			.is_some_and(|ready| self.pending.as_ref().is_some_and(|next| ready.track.program == next.id))
	}

	/// When the next read can make progress.
	#[cfg(test)]
	pub(super) fn next_due(&self) -> Option<kio::clock::Instant> {
		self.next_deadline(false)
	}

	/// Whether any runs of the current slot still need to go out.
	pub(super) fn spreading(&self) -> bool {
		self.spread.is_some()
	}

	#[cfg(test)]
	pub(super) fn next_deadline(&self, clock_only: bool) -> Option<kio::clock::Instant> {
		if let Some((spread, _)) = &self.spread {
			return spread.deadline();
		}
		let finished =
			!self.program.tracks.is_empty() && self.program.tracks.values().all(|track| track.read != Read::Live);
		let slot = self
			.slot_due()
			.filter(|_| clock_only || self.program.schedule.queued() || self.packing() || finished)
			.map(|(_, at)| at);
		self.jitter.next_deadline().into_iter().chain(slot).min()
	}

	/// The program clock at the most recently returned output frame's first packet, for pacing
	/// output: the frame's timestamp, but on a timeline running ahead of the media's, so it keeps
	/// counting through the packets that go out before the media's zero, where the timestamp
	/// stays at zero. Only differences within one [`discontinuity`](Self::discontinuity) count.
	pub fn clock(&self) -> Option<Timestamp> {
		self.program.last_output
	}

	/// The discontinuity counter of the most recently returned output frame.
	/// Compare across reads and re-anchor pacing when it changes. Renditions have
	/// independent source counters; this counter describes the emitted program.
	pub fn discontinuity(&self) -> u64 {
		self.program.emitted_epoch
	}

	pub(super) fn source(&self) -> &crate::Source {
		&self.selected().source
	}

	/// The identity of the broadcast being exported, `None` for one not resolved through an
	/// origin.
	pub(super) fn identity(&self) -> Option<&moq_net::Identity> {
		self.selected().identity.as_ref()
	}

	/// Carry on into `broadcast`, using the caller's replacement `catalog` stream.
	///
	/// The same stream (an equal identity) continues: the program and
	/// its PSI carry on, and its catalog resubscribes each track as it lists it, so a gap is a
	/// skip like any other. A track it adds or drops revises the PMT, as any catalog update
	/// does.
	///
	/// Another identity, or a broadcast without one, opens a fresh jitter generation.
	/// [`Follower`](super::Follower) keeps feeding the old program until the new clock and
	/// first media are usable, bounded by its follow window. Then what the old program
	/// already released goes out before the new PMT, and what it still buffers is dropped,
	/// so the new program keeps its own delay. The new PMT has advanced table versions,
	/// every PID's first packet flags the break, and each stream starts on a keyframe. No
	/// timestamps are aligned.
	pub fn follow(mut self, broadcast: moq_net::broadcast::Consumer, catalog: S) -> Result<Self, crate::Error> {
		self.followed(&broadcast, catalog, Duration::ZERO)?;
		Ok(self)
	}

	/// Time already spent awaiting a catalog withdrawal counts toward the follow.
	pub(super) fn lost_at(&self) -> Option<kio::clock::Instant> {
		match &self.program.feed {
			Feed::Live(Some(loss)) => Some(loss.since),
			_ => None,
		}
	}

	/// Why the publisher of the program playing left, while what it buffered still goes out
	/// before the export reports it ([`Self::leave`]).
	pub(super) fn departed(&self) -> Option<&crate::Error> {
		match &self.program.feed {
			Feed::Retired(left) if self.pending.is_none() => left.as_ref(),
			Feed::Live(_) | Feed::Ended | Feed::Retired(_) => None,
		}
	}

	/// Leave the identity carried on into while what it buffered went out, which went before
	/// serving its catalog: as if its publisher left with `err` ([`Self::leave`]).
	pub(super) fn depart(&mut self, err: crate::Error) -> crate::Result<()> {
		self.leave(err)
	}

	/// Whether the catalog this export last subscribed has delivered a snapshot.
	pub(super) fn cataloged(&self) -> bool {
		self.selected().cataloged
	}

	/// [`Self::follow`], once `broadcast`'s catalog is subscribed.
	pub(super) fn followed(
		&mut self,
		broadcast: &moq_net::broadcast::Consumer,
		catalog: S,
		follow: Duration,
	) -> Result<(), crate::Error> {
		tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "follow", now = ?kio::clock::now(), program = self.program.id, pending = ?self.pending.as_ref().map(|pending| pending.id), old_identity = ?self.program.identity, new_identity = ?broadcast.info().identity, ?follow);
		if self.pending.is_some()
			&& self.program.identity.is_some()
			&& broadcast.info().identity == self.program.identity
		{
			self.cancel_pending();
			self.program.source.priority(0)?;
			self.follow_until = None;
			self.follow_timer = None;
		}
		let same = self.selected().identity.is_some() && broadcast.info().identity == self.selected().identity;
		if !same {
			self.cancel_pending();
			let next = self.replacement(self.program.source.switched(broadcast), catalog);
			self.pending = Some(Box::new(next));
			self.follow_until
				.get_or_insert_with(|| kio::clock::now().saturating_add(follow));
			return Ok(());
		}
		if let Some(pending) = self.pending.take() {
			pending.source.pin(broadcast);
			if pending.psi.is_none() {
				if self
					.held
					.as_ref()
					.is_some_and(|ready| ready.track.program == pending.id)
				{
					self.held = None;
				}
				self.jitter.cancel();
				let next = self.replacement(pending.source, catalog);
				self.pending = Some(Box::new(next));
			} else {
				self.pending = Some(pending);
				if let Err(err) = self.with_pending(|next| next.resume(catalog)) {
					self.reject_pending(err)?;
				}
			}
			return Ok(());
		}
		self.program.source.pin(broadcast);
		if self.program.psi.is_none() {
			self.program = self.replacement(self.program.source.clone(), catalog);
			self.active_program = self.program.id;
			self.held = None;
			self.jitter = jitter::Buffer::new(self.program.delay);
			#[cfg(test)]
			if self.program.replay {
				self.jitter = jitter::Buffer::new(self.program.delay).replay();
			}
			return Ok(());
		}
		self.resume(catalog)
	}

	/// Restore the old publisher if the replacement leaves or its independent clock fails.
	fn reject_pending(&mut self, err: crate::Error) -> crate::Result<()> {
		if self.jitter.is_committed()
			|| matches!(self.program.feed, Feed::Retired(_))
			|| !(self.jitter.pending_failed() || super::follower::left(&err))
		{
			return Err(err);
		}
		tracing::warn!(%err, "replacement failed before it went out, keeping the old program");
		self.cancel_pending();
		self.program.source.priority(0)?;
		self.follow_until = None;
		self.follow_timer = None;
		Ok(())
	}

	fn cancel_pending(&mut self) {
		if let Some(previous) = self.pending.take() {
			if self
				.held
				.as_ref()
				.is_some_and(|ready| ready.track.program == previous.id)
			{
				self.held = None;
			}
			self.jitter.cancel();
		}
	}

	fn replacement(&mut self, source: crate::Source, catalog: S) -> Program<S> {
		let mut next = Program::new(source, catalog, self.program.delay);
		next.id = self.next_program;
		self.next_program += 1;
		next.replay = self.program.replay;
		next.filters = self.program.filters.clone();
		next.mux_rate_override = self.program.mux_rate_override;
		next.max_mux_rate = self.program.max_mux_rate;
		next.joins_unpadded = match self.program.psi {
			Some(_) => self.program.led_rate.is_none(),
			None => self.program.joins_unpadded,
		};
		next
	}

	fn resume(&mut self, catalog: S) -> Result<(), crate::Error> {
		self.program.catalog = Some(catalog);
		self.program.cataloged = false;
		self.program.feed = Feed::Live(None);
		self.program.si_flushed = false;
		for si in self.program.si.values_mut() {
			si.track.clear();
		}
		for (name, track) in &mut self.program.tracks {
			track.depart(name, &mut self.jitter)?;
			track.read = Read::Stale;
		}
		Ok(())
	}

	/// Whether a video track can still start the program, including one whose last
	/// keyframe is buffered after its source ended.
	fn waiting_for_video(&self, program: &Program<S>) -> bool {
		program.video_start.is_some()
			&& program.video_out.is_none()
			&& program.tracks.values().any(|track| {
				matches!(track.kind, Kind::Video(_))
					&& (track.read == Read::Live || track.pending.is_some() || self.jitter.holds(&track.key))
			})
	}

	/// Whether a frame of `kind` released now presents ahead of the video keyframe the stream
	/// begins on (`video_start`), and so is dropped. A video track whose start group
	/// went stale before it went out starts at its next keyframe instead
	/// ([`jitter::Buffer`]), so until video goes out the start is the earliest frame a video
	/// track holds, in the jitter buffer or, before it has released any there, its decode clock
	/// ([`DecodeClock::front`]). With none held, a video track still reading can start on a later
	/// keyframe, so everything leads it. Once none can start, the other tracks can go out. Video
	/// goes out further ahead of its decode time than the other tracks, so what they release
	/// before it presents ahead of it too.
	///
	/// A placed frame has no presentation to compare: it goes out at its placement, so it is
	/// dropped only when that comes before the keyframe departs. Both are release times a
	/// delay before their jitter buffer keys, so it compares keys, and keeps whatever goes
	/// out beside or after the keyframe even when its PTS is earlier.
	fn leads_video(&mut self, kind: &Kind, queued: &Queued) -> bool {
		let Some(start) = self.program.video_start else {
			return false;
		};
		if matches!(kind, Kind::Video(_)) {
			if self.program.video_out.is_none() {
				self.program.video_out = Some(queued.key);
				self.program.video_start = Some(crate::container::later(start, queued.frame.timestamp));
			}
			return false;
		}
		let placed = kind.placed();
		if let Some(departed) = self.program.video_out {
			return match placed {
				true => queued.key < departed,
				false => queued.frame.timestamp < start,
			};
		}
		let next = self
			.program
			.tracks
			.values()
			.filter(|track| matches!(track.kind, Kind::Video(_)))
			.filter_map(|track| match self.jitter.peek(&track.key) {
				Some(next) => Some(match placed {
					true => next.key,
					false => crate::container::later(next.frame.timestamp, start),
				}),
				// The decode clock still holds the frame video starts on until enough follow it
				// to author its DTS. It presents where it does, so what follows it is kept. A
				// placed frame has no key to compare until it leaves the clock.
				None if !placed => track
					.clock
					.front()
					.map(|(pending, _)| crate::container::later(pending.frame.timestamp, start)),
				None => None,
			})
			.reduce(crate::container::earlier);
		let at = match placed {
			true => queued.key,
			false => queued.frame.timestamp,
		};
		if let Some(next) = next {
			return at < next;
		}
		if self.waiting_for_video(&self.program) {
			return true;
		}
		// The program starts with audio. Video can join later as an ordinary rendition.
		self.program.video_start = None;
		false
	}

	/// At zero delay, hold every other frame in the jitter buffer behind the video a decode clock
	/// counting pictures ([`Bound::Pictures`]) still holds, until that video's DTS reaches it
	/// ([`jitter::Engine::hold_behind`]). Without a clock, muxing a frame lays every slot up to its
	/// decode time, so a frame muxed meanwhile would carry the PCR past the held video's DTS,
	/// delivering it late. Such video holds the rest from its first keyframe on, across the gap
	/// between a group whose end settled its clock and the next. Several such clocks wait on each
	/// other alike, so a shallow one does not carry the PCR past a deeper one's first picture.
	/// Video that stalls holds the rest back only until what is queued behind it on some track
	/// spans [`MAX_REORDER_SPAN`] of media time, the longest any decode clock holds a frame; then
	/// everything queued goes in decode order across the tracks. A shorter burst read while the
	/// video and everything else pause waits for the video to resume. The active program keeps its
	/// hold while a replacement is prepared, and a committed switch keeps arrival order, as the old
	/// program is no longer read.
	fn hold_for_video(&mut self) -> &mut jitter::Buffer<TrackKey, Queued> {
		self.await_held();
		// The hold is the active engine's: a replacement being prepared leaves it to the program
		// still feeding it ([`Self::with_pending`]).
		if self.program.id != self.active_program {
			return &mut self.jitter;
		}
		let keys = match self.program.delay.is_zero() && !self.jitter.is_committed() {
			true => (self.program.tracks.values())
				.filter(|track| {
					matches!(track.kind, Kind::Video(_))
						&& track.read == Read::Live
						// A group on the clock its catalog `reorder` declares has every DTS known
						// as it is read, so nothing waits behind it.
						&& track.declared.is_none()
						&& matches!(track.timing.bound(), Bound::Pictures(_))
						// Started on this timeline, so a clean group end that settled its clock
						// still holds the rest behind the next keyframe's DTS.
						&& (track.clock.front().is_some() || track.keyframe.is_some())
				})
				.map(|track| track.key.clone())
				.collect(),
			false => Vec::new(),
		};
		self.jitter.hold_behind(keys, MAX_REORDER_SPAN);
		&mut self.jitter
	}

	/// At any delay, an acquisition of this program's engine waits, up to [`MAX_REORDER_SPAN`], for
	/// video whose decode clock counts pictures and still holds its first frame
	/// ([`jitter::Engine::await_held`]): that hold can outlast two delays. Called after each read and
	/// before the engine is polled, the active program's on the active engine and a replacement's on
	/// its own, so neither anchors on the other's clocks.
	fn await_held(&mut self) {
		let held = (self.program.tracks.values())
			.filter(|track| {
				matches!(track.kind, Kind::Video(_))
					&& track.read == Read::Live
					&& track.declared.is_none()
					&& track.clock.holds_first(track.timing.bound())
			})
			.map(|track| track.key.clone())
			.collect();
		match self.program.id == self.active_program {
			true => self.jitter.await_held(held, MAX_REORDER_SPAN),
			false => self.jitter.await_pending_held(held, MAX_REORDER_SPAN),
		}
	}

	/// Discard what has not gone out and restart the program clock. Every rendition
	/// joins the new generation: no track is fenced across a declared marker, since a
	/// latency skip on one track says nothing about another's timeline. Only a PID losing part
	/// of a unit skips a continuity count.
	fn rewind(&mut self) {
		self.program.epoch += 1;
		// The output queue is drained before rewinding. If the grid stopped inside a unit,
		// its missing tail must be visible to the receiver even on a non-clock PID.
		for pid in self.program.schedule.interrupted().collect::<HashSet<_>>() {
			if let Some(next) = self.program.counters.get_mut(&pid) {
				*next = (*next + 1) & ContinuityCounter::MAX;
			}
		}
		self.program.schedule.clear();
		// The keys a drain waited on are gone. A wait for spare still has to prove it.
		if let RateHandoff::Draining { .. } = self.program.handoff {
			self.program.handoff = RateHandoff::Settled;
		}
		// A break flag queued on a PID that has not gone out yet was just dropped with it.
		if let Some(flagged) = &mut self.program.flagged {
			flagged.clear();
		}
		self.program.queue.clear();
		self.program.laying = None;
		self.program.video_pts = None;
		self.program.last_pts = None;
		self.program.last_psi = None;
		for si in self.program.si.values_mut() {
			si.last_emit = None;
			si.position = None;
			if let Some(revision) = &mut si.future {
				revision.after = None;
			}
		}
		self.program.video_start = None;
		self.program.pcr_discontinuity = true;
		self.program.tables.clear();
		self.program.tables_held.clear();
		if let Some(psi) = &mut self.program.psi {
			psi.sending.clear();
			psi.laid = psi.out.clone();
			psi.led = psi.out.as_ref().map(|laid| laid.pmt.clone());
		}
		for track in self.program.tracks.values_mut() {
			track.pack = None;
			track.parked.clear();
		}
	}

	/// Header is ready when a track, and every track still reading, has resolved its codec
	/// config through its [`ExportSource`] (from the catalog `description`, or built by the
	/// transform). A track that ended before its config holds nothing back.
	fn header_ready(&self) -> bool {
		let tracks = &self.program.tracks;
		tracks.values().any(|t| t.source.header_ready())
			&& tracks.values().all(|t| t.read != Read::Live || t.source.header_ready())
	}

	/// Every video track has buffered its first frame (the keyframe) or finished.
	/// The tables wait for this so the tune-in point (`video_start`) can be
	/// read from the keyframe before any audio is emitted ahead of it. A program
	/// with no video track is trivially ready.
	fn video_ready(&self) -> bool {
		self.program
			.tracks
			.values()
			.filter(|t| matches!(t.kind, Kind::Video(_)))
			.all(|t| t.pending.is_some() || t.read != Read::Live)
	}

	/// The smallest timestamp among the video tracks' buffered frames: the first
	/// video keyframe, since pre-keyframe video frames are dropped before the tables
	/// are built. `None` when no video track has a buffered frame (audio-only program).
	fn first_video_pts(&self) -> Option<Timestamp> {
		self.program
			.tracks
			.values()
			.filter(|t| matches!(t.kind, Kind::Video(_)))
			.filter_map(|t| t.pending.as_ref().map(|p| p.frame.timestamp))
			.reduce(crate::container::earlier)
	}

	/// Whether `pid`'s next packet is its first since a switch to another identity, so it has
	/// to flag the break. The PCR PID's first packet always opens a slot with its PCR, flagged
	/// on its own ([`Self::lay`]).
	fn breaks(&mut self, pid: u16) -> bool {
		let owes = self.owes_break(pid);
		if owes && let Some(flagged) = &mut self.program.flagged {
			flagged.insert(pid);
		}
		owes
	}

	/// Whether `pid`'s next packet has to flag the break ([`Self::breaks`]), without spending it.
	fn owes_break(&self, pid: u16) -> bool {
		let pcr = self.program.psi.as_ref().and_then(Psi::pcr_pid);
		self.program.flagged.as_ref().is_some_and(|flagged| {
			Some(pid) != pcr && !self.program.counters.contains_key(&pid) && !flagged.contains(&pid)
		})
	}

	/// PID the PMT rides on: the source's original (preserved in the service record),
	/// or the synthesized [`PMT_PID`] for a media-only source.
	/// Once the tables are built they move only behind a PAT naming the new PID
	/// ([`Self::move_pmt`]).
	fn pmt_pid(&self) -> u16 {
		if let Some(psi) = &self.program.psi {
			return psi.pmt_pid;
		}
		self.program.program.as_ref().map(|s| s.pmt_pid).unwrap_or(PMT_PID)
	}

	/// The PIDs no stream takes for the PMT's sake: the one it rides, the one it is moving to,
	/// and the ones it rode before.
	fn pmt_pids(&self) -> Vec<u16> {
		let mut pids = vec![self.pmt_pid()];
		if let Some(psi) = &self.program.psi {
			pids.extend(psi.moving);
			pids.extend(&psi.left);
		}
		pids
	}

	/// Follow a catalog that moves the PMT to another PID: the PAT of the next tables names it,
	/// at the PAT's next version ([`Psi::current`]). A move onto a PID a stream the catalog
	/// dropped still drains on waits for it ([`Self::follow_pmt`]); one onto a PID the catalog
	/// gives a stream or SI, the clock's own PID, or no PID at all is refused, as is a catalog
	/// that gives the PID to a stream while the move waits. A catalog that records no PID keeps
	/// the PMT where it is.
	fn move_pmt(&mut self, mpegts: &catalog::Mpegts) -> Result<()> {
		let Some(pid) = self.program.program.as_ref().map(|s| s.pmt_pid) else {
			// The catalog no longer asks for a move, so drop one that is still waiting.
			if let Some(psi) = self.program.psi.as_mut() {
				psi.moving = None;
			}
			return Ok(());
		};
		let Some(psi) = self.program.psi.as_mut() else {
			return Ok(());
		};
		if pid == psi.pmt_pid {
			psi.moving = None;
			return Ok(());
		}
		let psi = &*psi;
		let taken = psi.own_clock() == Some(pid)
			|| mpegts.si.contains_key(&pid)
			|| self
				.program
				.tracks
				.values()
				.any(|track| track.cataloged && (track.listed || !track.failed()) && track.pid == pid);
		ensure_supported!(
			!taken,
			"TS export cannot move the PMT from PID {:#06x} to {pid:#06x}, which another stream rides",
			psi.pmt_pid
		);
		self.program.psi.as_mut().expect("checked above").moving = Some(pid);
		self.follow_pmt()
	}

	/// Move the PMT to the PID the catalog moved it to once no copy of the tables is on its way,
	/// so each copy goes out whole on the PID its PAT names, and no stream is left on the PID,
	/// and lead the next frame with them. Every copy not yet begun takes the move.
	fn follow_pmt(&mut self) -> Result<()> {
		let Some(psi) = self.program.psi.as_mut() else {
			return Ok(());
		};
		let Some(pid) = psi.moving else {
			return Ok(());
		};
		if !psi.sending.is_empty()
			|| self
				.program
				.tracks
				.values()
				.any(|track| (track.listed || !track.failed()) && track.pid == pid)
		{
			return Ok(());
		}
		psi.moving = None;
		let old = std::mem::replace(&mut psi.pmt_pid, pid);
		psi.left.retain(|&left| left != pid);
		psi.left.push(old);
		tracing::debug!(from = old, to = pid, "moving the PMT");
		self.program.schedule.set_tables(pid);
		self.program.schedule.forget(old);
		self.program.revised = true;
		self.restate()
	}

	/// Build the PAT/PMT once every track's PID and codec is known.
	fn build_psi(&mut self) -> Result<()> {
		self.anchored = true;
		// A track that ended before its codec config never carries a frame, so the PMT leaves it out.
		for track in self.program.tracks.values_mut() {
			track.listed = !track.failed() && (track.read == Read::Live || track.source.header_ready());
		}
		let pcr_pid = self.pick_clock()?;
		let pmt = self.program_map(pcr_pid)?;

		// Preserve the source's program identity so the rebuilt PAT stays consistent with the
		// carried SI; synthesize a minimal identity otherwise.
		let pmt_pid = self.pmt_pid();
		let transport_stream_id = self
			.program
			.program
			.as_ref()
			.map(|s| s.transport_stream_id)
			.unwrap_or(1);

		self.program.schedule.set_tables(pmt_pid);
		self.program.schedule.set_clock(pcr_pid);
		// A reader of the first tables has no program clock yet. Tables that take over from
		// an earlier program's flag a break in the clock it already reads instead.
		if !self.program.pcr_discontinuity {
			self.program.schedule.open();
		}
		for track in self.program.tracks.values().filter(|track| track.listed) {
			self.program.liveness.register(track.pid);
		}
		self.program.psi = Some(Psi {
			transport_stream_id,
			pmt,
			pmt_pid,
			moving: None,
			left: Vec::new(),
			led: None,
			stated: None,
			laid: None,
			sending: VecDeque::new(),
			out: None,
		});
		self.program.psi_due = true;
		Ok(())
	}

	/// Whether the catalog carries a NIT on its PID, which the PAT then points a receiver at.
	fn carries_nit(&self) -> bool {
		self.program.si.contains_key(&(NIT_PID, NIT_ACTUAL))
	}

	/// The PID to carry the clock: the first video track's, else the first audio track's, else
	/// one used by nothing else, since sparse data cannot carry the clock's cadence.
	fn pick_clock(&self) -> Result<u16> {
		let mut tracks: Vec<&Track> = self.program.tracks.values().filter(|t| t.listed).collect();
		tracks.sort_by_key(|t| t.pid);
		tracks
			.iter()
			.find(|t| matches!(t.kind, Kind::Video(_)))
			.or_else(|| {
				tracks.iter().find(|t| {
					matches!(
						t.kind,
						Kind::Aac { .. }
							| Kind::Adts { .. } | Kind::Opus { .. }
							| Kind::Mp2 { .. } | Kind::Ac3
							| Kind::Eac3
					)
				})
			})
			.map(|t| t.pid)
			.or_else(|| {
				let pmt_pids = self.pmt_pids();
				(FIRST_ES_PID..0x1fff).find(|pid| {
					!pmt_pids.contains(pid)
						&& self.program.tracks.values().all(|track| track.pid != *pid)
						&& self.program.si.keys().all(|(si, _)| si != pid)
				})
			})
			.context("TS export has no unused PID for the PCR")
	}

	/// The PMT listing every listed track in PID order, with the clock on `pcr_pid`.
	fn program_map(&self, pcr_pid: u16) -> Result<psi::Pmt> {
		let mut tracks: Vec<&Track> = self.program.tracks.values().filter(|t| t.listed).collect();
		tracks.sort_by_key(|t| t.pid);

		let streams = tracks
			.iter()
			.map(|t| {
				// Prefer the descriptors captured verbatim on import.
				let descriptors = match t.descriptors.is_empty() {
					true => t.kind.descriptors(),
					false => t.descriptors.clone(),
				};
				// Dolby audio imported from DVB keeps its DVB descriptor, which names it as
				// private data rather than under the ATSC stream types.
				let stream_type = match t.kind {
					Kind::Ac3 | Kind::Eac3 if dvb_dolby(&descriptors) => 0x06,
					_ => t.kind.stream_type(),
				};
				Ok(super::psi::Es {
					stream_type,
					pid: Pid::new(t.pid)?,
					descriptors,
				})
			})
			.collect::<Result<Vec<_>>>()?;

		// Re-emit the captured program-level descriptors. With none (a non-TS source),
		// derive the SCTE-35 'CUEI' registration when a 0x86 verbatim stream is present.
		let program_info = if !self.program.program_descriptors.is_empty() {
			self.program.program_descriptors.clone()
		} else if tracks.iter().any(|t| {
			// Only derive CUEI for section-framed 0x86 (SCTE-35); a whole-PES 0x86
			// (e.g. DTS audio) must not advertise SCTE-35 section signaling.
			matches!(&t.kind, Kind::Verbatim { stream_type: 0x86 })
		}) {
			vec![registration(b"CUEI")]
		} else {
			Vec::new()
		};

		// A revision stays on the program the PAT went out naming.
		let program_number = match &self.program.psi {
			Some(psi) => psi.pmt.program_number,
			None => self
				.program
				.program
				.as_ref()
				.map(|s| s.program_number)
				.filter(|&id| id != 0)
				.unwrap_or(1),
		};
		Ok(super::psi::Pmt {
			program_number,
			pcr_pid: Some(Pid::new(pcr_pid)?),
			program_info,
			streams,
		})
	}

	/// Rebuild the PMT from the listed tracks, leading the next frame muxed when it changed. The
	/// clock stays on its PID unless the stream carrying it retired with no track the catalog
	/// lists taking the PID over: a rendition the source reopens (a language retag) can retire
	/// before the one replacing it lists with its first frame.
	fn revise(&mut self) -> Result<()> {
		let Some(psi) = self.program.psi.as_ref() else {
			return Ok(());
		};
		let current = psi.pcr_pid().context("PMT without a clock")?;
		let kept = (psi.own_clock() == Some(current)
			&& (self.program.filters.is_empty() || !psi.pmt.streams.is_empty()))
			|| self
				.program
				.tracks
				.values()
				.any(|track| track.pid == current && (track.listed || (track.cataloged && !track.failed())));
		let pcr_pid = match kept {
			true => current,
			false => self.pick_clock()?,
		};
		let pmt = self.program_map(pcr_pid)?;
		let psi = self.program.psi.as_mut().expect("checked above");
		if pmt != psi.pmt {
			let empty = !self.program.filters.is_empty() && pmt.streams.is_empty() && !psi.pmt.streams.is_empty();
			psi.pmt = pmt;
			self.program.revised = true;
			self.restate()?;
			// No next elementary stream can lead this revision. Send it at the next
			// clock slot, behind any copy already in flight.
			if empty {
				self.program.schedule.clock_only()?;
			}
		}
		Ok(())
	}

	/// List `name` in the PMT ahead of its first frame: `false` while it waits for its PID,
	/// which a stream the catalog dropped still holds, or behind frames that did. That stream is
	/// no longer read, so only what it already holds drains ahead of this one ([`Self::settle`]).
	fn list(&mut self, name: &Name) -> Result<bool> {
		let track = self.program.tracks.get(name).context("missing track")?;
		if !track.parked.is_empty() {
			return Ok(false);
		}
		if track.listed {
			return Ok(true);
		}
		let pid = track.pid;
		if let Some((holder, track)) = self
			.program
			.tracks
			.iter_mut()
			.find(|(other, track)| track.listed && track.pid == pid && *other != name)
		{
			if track.read == Read::Live {
				track.release(holder, &mut self.jitter, true)?;
			}
			// Replaced, so neither a return of its name nor a same-identity return reads it on.
			track.read = Read::Ended;
			return Ok(false);
		}
		self.program.tracks.get_mut(name).expect("checked above").listed = true;
		self.program.liveness.register(pid);
		self.revise()?;
		Ok(true)
	}

	/// Retire PIDs after failed or withdrawn tracks drain, and list the tracks waiting
	/// for those PIDs ([`Self::list`]). Their parked frames join the schedule while it has room.
	fn settle(&mut self) -> Result<()> {
		// Nothing is muxed behind slots still to be laid.
		if self.program.psi.is_none() || self.program.laying.is_some() {
			return Ok(());
		}
		let gone: Vec<Name> = self
			.program
			.tracks
			.iter()
			.filter(|(_, track)| {
				// A track the same identity's return has yet to resubscribe stays, silent on its PID.
				(!track.cataloged || (track.listed && track.failed()))
					&& matches!(track.read, Read::Ended | Read::Withdrawn | Read::Unselected)
					&& track.pack.is_none()
					&& track.parked.is_empty()
					&& !self.jitter.holds(&track.key)
					&& self.held.as_ref().is_none_or(|held| held.track != track.key)
					&& !(track.listed && self.program.schedule.holds(track.pid))
			})
			.map(|(name, _)| name.clone())
			.collect();
		let mut changed = false;
		for name in gone {
			let track = self.program.tracks.get_mut(&name).expect("collected above");
			if self.program.id == 0 && track.ended(&self.program.disabled).is_some() && self.jitter.starved(&track.key)
			{
				self.program.empty.get_or_insert_with(|| name.clone());
			}
			self.jitter.forget(&TrackKey::new(self.program.id, &name));
			if std::mem::take(&mut track.listed) {
				self.program.liveness.retire(track.pid);
				self.program.schedule.forget(track.pid);
				changed = true;
			}
			// Keep a failed catalog entry so a snapshot naming the same source does not
			// subscribe to it again. A repoint or a return can still open another source.
			if !track.cataloged {
				self.program.tracks.remove(&name);
			}
		}
		// A freed PID goes to the track that has waited for it longest; the rest wait their turn.
		let mut waiting: Vec<(Timestamp, &Name, u16)> = self
			.program
			.tracks
			.iter()
			.filter_map(|(name, track)| Some((track.parked.front()?.key, name, track.pid)))
			.collect();
		waiting.sort_by(|a, b| {
			(a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)).then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
		});
		let mut claimed: Vec<u16> = self
			.program
			.tracks
			.values()
			.filter(|t| t.listed)
			.map(|t| t.pid)
			.collect();
		let waiting: Vec<(Name, u16)> = (waiting.into_iter())
			.map(|(_, name, pid)| (name.clone(), pid))
			.collect();
		for (name, pid) in &waiting {
			if !claimed.contains(pid) {
				claimed.push(*pid);
				self.program.tracks.get_mut(name).expect("collected above").listed = true;
				self.program.liveness.register(*pid);
				changed = true;
			}
		}
		if changed {
			self.revise()?;
			// A move may have waited for a stream that just retired.
			self.follow_pmt()?;
		}
		for (name, _) in waiting {
			while !self.program.full() {
				let track = self.program.tracks.get_mut(&name).expect("collected above");
				if !track.listed {
					break;
				}
				let Some(mut queued) = track.parked.pop_front() else {
					break;
				};
				queued.held = queued.held.join(&track.budget);
				self.mux(&name, queued)?;
			}
		}
		Ok(())
	}

	/// The buffers the schedule holds `track`'s PID to: audio reaches as far ahead as the rate the
	/// tables last carried lets it, which is what the schedule pads to, while the frames are keyed
	/// for a rate still waiting on them ([`Program::handoff`]).
	fn scheduled(&self, track: &Track) -> Option<Buffer> {
		let mut buffer = track.buffer()?;
		if track.kind.class() == super::stats::Class::Audio {
			buffer.reach = audio_reach(&buffer, self.program.led_rate, self.program.delay).min(buffer.reach);
		}
		Some(buffer)
	}

	/// Hold each listed audio track's PID to the buffer the rate the tables lead with gives it.
	fn hold_audio_buffers(&mut self) {
		let buffers: Vec<_> = self
			.program
			.tracks
			.values()
			// A track waiting for its PID takes its buffer there when it lists ([`Self::push_unit`]).
			.filter(|track| track.listed && track.kind.class() == super::stats::Class::Audio)
			.filter_map(|track| Some((track.pid, self.scheduled(track)?)))
			.collect();
		for (pid, buffer) in buffers {
			self.program.schedule.set_buffer(pid, buffer);
		}
	}

	/// Hand the program tables to the schedule ahead of the next unit if they are due.
	fn lead_tables(&mut self, by: u128, buffer: Option<Buffer>) -> Result<()> {
		if !std::mem::take(&mut self.program.psi_due) {
			return Ok(());
		}
		let rate = match self.program.handoff {
			RateHandoff::WaitingForSpare { .. } => self.program.led_rate,
			RateHandoff::Draining { from } if self.program.schedule.tables_slot(by, buffer.as_ref()) < from => {
				self.program.led_rate
			}
			_ => {
				self.program.handoff = RateHandoff::Settled;
				self.program.mux_rate
			}
		};
		if self.program.lead_rate(rate) {
			self.hold_audio_buffers();
		}
		// A rewind may have dropped the copy a move waited for.
		self.follow_pmt()?;
		self.restate()?;
		let psi = self.program.psi.as_mut().context("PSI not built")?;
		let added: Vec<u16> = psi
			.pmt
			.streams
			.iter()
			.filter(|es| psi.led.as_ref().is_none_or(|pmt| !pmt.streams.contains(es)))
			.map(|es| es.pid.as_u16())
			.collect();
		psi.led = Some(psi.pmt.clone());
		self.program.schedule.lead(super::schedule::Tables { rate, added });
		Ok(())
	}

	/// Set the program tables as they stand on the schedule, which every copy of them still to
	/// begin lays. A NIT acquired or lost after the tables went out revises the PAT's network
	/// entry, at the PAT's next version. The first copy after a switch to another
	/// identity flags the break on each table PID that owes one ([`Self::breaks`]).
	fn restate(&mut self) -> Result<()> {
		let network = self.carries_nit();
		let psi = self.program.psi.as_ref().context("PSI not built")?;
		let tables = psi.current(network, (self.program.version, self.program.pat_version))?;
		let pmt_pid = psi.pmt_pid;
		let clock = psi.pcr_pid().context("PMT without a clock")?;
		let section = super::psi::encode_pmt(&tables.pmt, tables.version)?;
		let breaks: Vec<u16> = [Pid::PAT, pmt_pid]
			.into_iter()
			.filter(|&pid| self.owes_break(pid))
			.collect();
		let encode = |flag: &dyn Fn(u16) -> bool| -> Result<Vec<u8>> {
			let mut packets = Vec::new();
			section_packets(&mut packets, Pid::PAT, &tables.pat, flag(Pid::PAT))?;
			section_packets(&mut packets, pmt_pid, &section, flag(pmt_pid))?;
			Ok(packets)
		};
		let packets = encode(&|_| false)?;
		let flagged = match breaks.is_empty() {
			true => None,
			false => Some(encode(&|pid| breaks.contains(&pid))?),
		};
		self.program.schedule.set_psi(super::schedule::Psi {
			packets,
			flagged,
			clock,
		});
		self.program.psi.as_mut().expect("checked above").stated = Some((tables, breaks));
		Ok(())
	}

	/// Packetize one media frame and queue it on the [`Schedule`], re-emitting PAT/PMT
	/// before video keyframes (and periodically) so receivers can tune in mid-stream.
	fn mux(&mut self, name: &Name, queued: Queued) -> Result<()> {
		let Queued {
			frame,
			decode,
			dts,
			record,
			pes,
			bill,
			held,
			..
		} = queued;
		self.program.last_pts = Some(frame.timestamp);
		let charge = schedule::Charge {
			bill,
			bytes: frame.payload.len() as u64,
			held,
		};
		let track = self.program.tracks.get(name).context("missing track")?;
		let kind = &track.kind;
		let is_video = matches!(kind, Kind::Video(_));
		if is_video {
			self.program.video_pts = Some(frame.timestamp);
		}
		// Refresh PSI at keyframes, MPEG-1/2 video's carried whole among them, or after the
		// interval lapses, and lead with a revision.
		let tune_in = frame.keyframe && kind.class() == super::stats::Class::Video;
		let cadence = tune_in || due(frame.timestamp, self.program.last_psi, PSI_INTERVAL);
		// A keyframe may lead its tables well before its decode time.
		if !self.program.psi_due
			&& let RateHandoff::Draining { from } = self.program.handoff
		{
			let by = if kind.placed() {
				scheduled_nanos(frame.timestamp, self.program.schedule.origin())
			} else {
				nanos(decode).saturating_sub(track.drain().as_nanos())
			};
			self.program.revised |= self.program.schedule.tables_slot(by, track.buffer().as_ref()) >= from;
		}
		let psi = std::mem::take(&mut self.program.revised) || cadence;
		if psi {
			// A receiver tunes in at the tables, so each AAC PID's next frame repeats its program
			// config element. Its older frames go on ahead of the tables, so that frame starts a
			// PES rather than following raw blocks that lack the element.
			self.flush_packs(
				|track, _| matches!(&track.kind, Kind::Aac { config, .. } if config.program_config.is_some()),
			)?;
			for track in self.program.tracks.values_mut() {
				if let Kind::Aac { repeat, .. } = &mut track.kind {
					*repeat = true;
				}
			}
		}
		let track = self.program.tracks.get_mut(name).context("missing track")?;
		let pid = track.pid;
		let kind = track.kind.clone();
		if let Kind::Aac { repeat, .. } = &mut track.kind {
			*repeat = false;
		}
		let keyframe = frame.keyframe;
		let pce = matches!(kind, Kind::Aac { repeat: true, .. });
		let es_payload = es_payload(&kind, record.as_deref(), &frame, pce)?;

		let mut out = Vec::with_capacity(TsPacket::SIZE);

		if cadence {
			served(&mut self.program.last_psi, frame.timestamp);
		}

		// Clock revisions wait for their stamped position on the revision grid, independent
		// of arrival or join time. Ordinary SI keeps its revision floor and absolute repeat
		// cadence. Clock values never repeat unchanged: that would re-assert an old time.
		let pending: Vec<(schedule::SiKey, Option<Duration>, Vec<Bytes>)> = self
			.program
			.si
			.iter_mut()
			.filter_map(|(key, si)| si.emit(frame.timestamp).map(|sections| (*key, si.interval, sections)))
			.collect();
		for (key, interval, sections) in pending {
			let pid = key.0;
			self.program.schedule.set_buffer(pid, Buffer::SYSTEM);
			let mut packets = Vec::new();
			for section in &sections {
				if self.write_section(&mut out, pid, section)? {
					section_packets(&mut packets, pid, section, false)?;
				}
			}
			// A zero interval rides every frame, which no grid period between them adds to.
			let period = SiTrack::cadence(interval);
			if self.program.si[&key].clock || period.is_zero() {
				self.program.schedule.forget_si(key);
			} else {
				self.program
					.schedule
					.set_si(key, super::schedule::Si { packets, period });
			}
		}
		// The SI holds the budget of the track it leads for as long as it is queued, which may be
		// apart from the frame, and counts as none of its payload.
		let mut si = None;
		if !out.is_empty() {
			let track = self.program.tracks.get(name).context("missing track")?;
			si = Some(schedule::Charge {
				bill: Default::default(),
				bytes: 0,
				held: track.budget.hold(out.len()),
			});
		}
		// A reader drops SI it cannot place on the program clock, so while the opening's PCR
		// interval may still be ahead of the unit this frame goes in, the schedule holds the SI
		// for it rather than the media it would lead.
		if self.program.schedule.clocking() {
			self.program.schedule.push_clocked(std::mem::take(&mut out), si.take());
		}

		// The tables lead the unit that carries this frame, behind whatever went before it.
		if kind.placed() {
			self.program.psi_due |= psi;
			self.program.tables_held.extend(si);
			return self.place(name, (&frame, charge), out);
		}
		match es_payload {
			None => unreachable!("only a placed track carries no elementary payload"),
			Some(es_payload) => {
				let unit = PesUnit {
					pid,
					is_video,
					keyframe,
					timestamp: frame.timestamp,
					dts,
					stream_id: stream_id(&kind),
				};
				// Only a delay leaves the frames time to wait for the ones after them.
				let track = self.program.tracks.get_mut(name).context("missing track")?;
				let samples = track.samples(&es_payload);
				track.cadence =
					samples.map(|(samples, rate)| Duration::from_nanos(1_000_000_000 * samples / u64::from(rate)));
				if let Some((samples, rate)) = samples.filter(|_| !self.program.delay.is_zero()) {
					return self.pack(
						name,
						unit,
						decode,
						(psi, out, si),
						(es_payload, charge),
						(samples, rate, pes),
					);
				}
				self.flush(name)?;
				self.program.tables_held.extend(si);
				self.program.psi_due |= psi;
				self.write_pes(&mut out, &unit, &es_payload)?;
			}
		}
		self.program.schedule.bill(charge);
		self.push_unit(name, pid, decode, out, keyframe, Vec::new())
	}

	/// Queue a whole PES or section unchanged on `name`'s PID behind `tables`, its
	/// first byte going out at the frame's timestamp, the source's placement, and no earlier.
	///
	/// A PID the T-STD models holds the PES's bytes in its decoder buffer until they decode,
	/// timed by the PTS in its header. For DVB Dolby audio that times only the first access
	/// unit that begins in it, so each one after counts on from there and leaves at its own time.
	/// The bytes ahead of the first end a frame an earlier PES began; they leave with it,
	/// which only overstates what the buffer holds. A PES without a PTS holds nothing there.
	/// The frame's `charge` counts once the unit goes out, unless it was dropped as malformed.
	fn place(&mut self, name: &Name, (frame, charge): (&Frame, schedule::Charge), tables: Vec<u8>) -> Result<()> {
		let track = self.program.tracks.get(name).context("missing track")?;
		let pes = match track.kind {
			Kind::PesPacket { stream_type } => Some(
				PesPacket::parse(&frame.payload, stream_type)
					.map_err(|err| malformed!("MPEG-TS track '{name}' carries a malformed PES packet: {err}"))?,
			),
			Kind::Verbatim { .. } => None,
			_ => unreachable!("a placed track"),
		};
		let pid = track.pid;
		let origin = self.program.schedule.origin();
		let place = scheduled_nanos(frame.timestamp, origin);
		let at = to_ticks(frame.timestamp)?;
		if track.kind.class() == super::stats::Class::Video
			&& let Some(pts) = pes.as_ref().and_then(|pes| pes.pts)
		{
			// A whole PES's frame timestamp is its transport placement.
			let ticks = u64::try_from(unwrap_pts(pts, at)).map_err(|_| malformed!("video PTS out of range"))?;
			self.program.video_pts = Some(Timestamp::from_scale(ticks, 90_000)?);
		}
		// Its first access unit decodes at the DTS, which a reordered picture carries ahead of its PTS.
		let decode = pes
			.as_ref()
			.and_then(|pes| pes.dts.or(pes.pts))
			.map(|ticks| unwrap_pts(ticks, at) * 1_000_000_000 / 90_000 + origin.as_nanos());
		let dolby = Dolby::described(&track.descriptors)
			.filter(|_| matches!(track.kind, Kind::PesPacket { stream_type: 0x06 }));
		let frames = match (&pes, decode, dolby) {
			(Some(pes), Some(decode), Some(codec)) => dolby_removals(codec, &frame.payload[pes.payload..], decode),
			_ => Vec::new(),
		};
		let buffer = track.buffer();
		let mut out = self.program.take_tables();
		out.extend_from_slice(&tables);
		let prefix = match pes {
			Some(_) => {
				self.write_pes_packet(&mut out, pid, &frame.payload)?;
				self.program.schedule.bill(charge);
				0
			}
			None => {
				if self.write_section(&mut out, pid, &frame.payload)? {
					self.program.schedule.bill(charge);
				}
				1
			}
		};
		if let Some(buffer) = buffer {
			self.program.schedule.set_buffer(pid, buffer);
		}
		self.lead_tables(place, buffer)?;
		self.program.schedule.push_placed(
			pid,
			(place, decode.unwrap_or(place)),
			prefix,
			out,
			frame.keyframe,
			frames,
		)?;
		Ok(())
	}

	/// Mux an audio frame into `name`'s PES, sending the PES on first if the frame cannot join
	/// it, and leave the program tables due (`psi`) and the SI muxed ahead of it to ride the
	/// next unit queued. A PES carries
	/// frames while they run on from its PTS without a gap and fit the PID's decoder buffer
	/// whole with its header, so it arrives by its first frame's decode time as one frame
	/// would, and they span at most half the delay: its frames leave the jitter buffer with
	/// its first ([`Track::release_key`]), so each keeps at least that much of the delay to
	/// arrive in.
	///
	/// A PES carries only frames that left the jitter buffer together ([`Track::pack_start`]),
	/// so it is whole however often the exporter is polled, and exporters of the broadcast that
	/// joined at different frames still cut the same PESs from the first that starts one, like
	/// [`due`].
	fn pack(
		&mut self,
		name: &Name,
		unit: PesUnit,
		decode: Timestamp,
		(psi, tables, si): (bool, Vec<u8>, Option<schedule::Charge>),
		(payload, charge): (Vec<u8>, schedule::Charge),
		(samples, rate, start): (u64, u32, Option<PesStart>),
	) -> Result<()> {
		let budget = self.budget().as_nanos();
		let track = self.program.tracks.get(name).context("missing track")?;
		let frame = 1_000_000_000 * u128::from(samples) / u128::from(rate);
		let (size, fit) = track.fit(payload.len(), frame);
		let place = place(unit.timestamp, samples, rate);
		// A PTS is a whole 90 kHz tick, so the frames run on within one of where they end.
		let joins = start.is_some()
			&& track.pack.as_ref().is_some_and(|pack| {
				pack.start == start
					&& pack.rate == rate
					&& pack.payload.len() + payload.len() <= size
					&& nanos(decode).saturating_sub(nanos(pack.decode)) <= budget
					&& pack.end().abs_diff(nanos(unit.timestamp) / 1_000) <= 12
			});
		if !joins {
			self.flush(name)?;
		}
		self.program.psi_due |= psi;
		self.program.tables.extend_from_slice(&tables);
		self.program.tables_held.extend(si);
		let track = self.program.tracks.get_mut(name).context("missing track")?;
		let pack = track.pack.get_or_insert(Pack {
			unit,
			decode,
			start,
			payload: Vec::new(),
			frames: Vec::new(),
			charges: Vec::new(),
			samples: 0,
			rate,
		});
		pack.frames.push((nanos(decode), payload.len()));
		pack.charges.push(charge);
		pack.payload.extend_from_slice(&payload);
		pack.samples += samples;
		// The next frame starts a PES of its own anyway.
		if (place + 1).is_multiple_of(fit) {
			self.flush(name)?;
		}
		Ok(())
	}

	/// Send `name`'s packed frames on as one PES.
	fn flush(&mut self, name: &Name) -> Result<()> {
		let Some(pack) = self.program.tracks.get_mut(name).and_then(|track| track.pack.take()) else {
			return Ok(());
		};
		let Pack {
			unit,
			decode,
			payload,
			frames,
			charges,
			..
		} = pack;
		let mut out = Vec::new();
		self.write_pes(&mut out, &unit, &payload)?;
		for charge in charges {
			self.program.schedule.bill(charge);
		}
		self.push_unit(name, unit.pid, decode, out, unit.keyframe, frames)
	}

	/// Send on, in decode order, the packed frames of each track for which `done` holds, given
	/// the track and the slot its first frame is due in.
	fn flush_packs(&mut self, done: impl Fn(&Track, u128) -> bool) -> Result<()> {
		let mut due: Vec<(Timestamp, Name)> = self
			.program
			.tracks
			.iter()
			.filter_map(|(name, track)| {
				let pack = track.pack.as_ref()?;
				let by = nanos(pack.decode).saturating_sub(track.drain().as_nanos());
				done(track, schedule::slot(by)).then(|| (pack.decode, name.clone()))
			})
			.collect();
		due.sort_by(|a, b| (a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)).then_with(|| a.1.cmp(&b.1)));
		for (_, name) in due {
			self.flush(&name)?;
		}
		Ok(())
	}

	/// Queue one unit of `name`'s packets on `pid`, decoding at `decode`, on the [`Schedule`],
	/// behind the tables still waiting: with `frames`, each packed frame's decode nanoseconds
	/// and bytes.
	fn push_unit(
		&mut self,
		name: &Name,
		pid: u16,
		decode: Timestamp,
		out: Vec<u8>,
		keyframe: bool,
		frames: Vec<(u128, usize)>,
	) -> Result<()> {
		let mut tables = self.program.take_tables();
		let out = match tables.is_empty() {
			true => out,
			false => {
				tables.extend_from_slice(&out);
				tables
			}
		};
		// A picture may declare its HRD only after the rate arrived.
		if self.program.decline_rate() {
			self.advance_audio_lead(true)?;
		}
		let track = self.program.tracks.get(name).context("missing track")?;
		// A padded output cannot burst a picture late, so a CPB that the source may fill to
		// its declared buffer delay needs that much send-ahead, all of it out of the delay.
		if self.program.mux_rate.is_some()
			&& let Some(needs) = self.program.short_of(track)
		{
			let slots = schedule::slot(needs.as_nanos());
			bail_unsupported!(
				"MPEG-TS video on PID {pid} declares a {needs:.3?} decoder buffer delay (its HRD's CPB over its bit rate), past what a {:?} delay sends it ahead; raise the delay to {:?}",
				self.program.delay,
				PCR_INTERVAL * u32::try_from(slots).unwrap_or(u32::MAX),
			);
		}
		let by = nanos(decode).saturating_sub(track.drain().as_nanos());
		self.lead_tables(by, track.buffer())?;
		let track = self.program.tracks.get(name).context("missing track")?;
		if let Some(buffer) = self.scheduled(track) {
			self.program.schedule.set_buffer(pid, buffer);
		}
		self.program.schedule.push_frames(
			pid,
			super::schedule::Timing {
				by,
				decode: nanos(decode),
			},
			out,
			keyframe,
			frames,
		)?;
		Ok(())
	}

	/// The longest any track's receiver takes to pass one of its packets on.
	fn max_drain(&self) -> Duration {
		self.program.tracks.values().map(Track::drain).max().unwrap_or_default()
	}

	/// When the next grid slot is due on the jitter buffer's clock, once every frame
	/// that could ride it has gone out of the jitter buffer.
	fn slot_due(&self) -> Option<(u128, kio::clock::Instant)> {
		let (known, _) = self.slot_settled()?;
		Some((known, self.slot_at(known - 1)?))
	}

	fn slot_at(&self, index: u128) -> Option<kio::clock::Instant> {
		if self.program.delay.is_zero() {
			return None;
		}
		let settled = jitter::Decode::from_nanos(self.slot_key(index + 1).try_into().ok()?);
		// The outgoing generation retains its clock while a successor acquires one.
		self.jitter.at(self.program.generation, settled)
	}

	fn output_at(&self, index: u128, pace: Option<Pace>) -> Option<kio::clock::Instant> {
		let Some(pace) = pace else {
			return self.slot_at(index);
		};
		let nominal = index * PCR_INTERVAL.as_nanos();
		let exact = pace.opens(index) + pace.hold(index);
		let key = self.slot_key(index + 1) + exact - nominal;
		self.jitter.at(
			self.program.generation,
			jitter::Decode::from_nanos(key.try_into().ok()?),
		)
	}

	fn slot_key(&self, known: u128) -> u128 {
		known * PCR_INTERVAL.as_nanos() + self.max_drain().as_nanos() + self.program.delay.as_nanos()
	}

	/// The `known` that settles the next grid slot, and the jitter buffer key, in nanoseconds,
	/// by which every frame that could ride it has gone out of the jitter buffer. Keys run a
	/// delay past release times ([`Track::release_key`]).
	fn slot_settled(&self) -> Option<(u128, u128)> {
		let live = self.clock_running();
		if self.program.delay.is_zero()
			|| self.program.psi.is_none()
			|| (!live
				&& self.program.schedule.is_empty()
				&& !self.packing()
				&& (self.jitter.is_empty()
					|| (self.pending.is_some()
						&& !self.program.tracks.values().any(|track| self.jitter.holds(&track.key)))))
		{
			return None;
		}
		let (_, known) = self.program.schedule.upcoming(live)?;
		Some((known, self.slot_key(known)))
	}

	fn clock_running(&self) -> bool {
		if self.program.delay.is_zero() {
			return false;
		}
		if self.program.tracks.is_empty() {
			return !self.program.filters.is_empty() && matches!(self.program.feed, Feed::Live(_));
		}
		!self.program.schedule.ended() && self.program.tracks.values().any(|track| track.read == Read::Live)
	}

	/// Whether a track holds frames packed for a PES still to go out.
	fn packing(&self) -> bool {
		self.program.tracks.values().any(|track| track.pack.is_some())
	}

	/// Lay out every grid slot settled before a frame keyed `key` in the jitter buffer goes
	/// out, so frames and slots follow each other in the same order however often the
	/// exporter is polled. Returns whether it got there, or the output has slots to read first.
	fn lay_before(&mut self, key: u128) -> Result<bool> {
		while let Some((known, _)) = self.slot_settled().filter(|&(_, settled)| settled < key) {
			if self.program.queue.len() >= LAID {
				return Ok(false);
			}
			if self.program.schedule.is_empty() && !self.packing() {
				// The real-time slot timer owns empty intervals. Walking them up to an
				// input frame's timestamp would backfill a gap in one burst.
				break;
			}
			self.lay(Some(known))?;
		}
		Ok(true)
	}

	/// Half the delay: how long a PES of packed frames may span, and how far a padded output may
	/// fall behind before it sheds.
	fn budget(&self) -> Duration {
		self.program.delay / 2
	}

	/// Rejoin an empty clock grid after its input or reader stopped advancing it. A padded
	/// output within [`Self::budget`] sends the overdue slots late instead, as it does with
	/// media queued: a skip steps the PCR away from its byte position, flagged or not.
	fn skip_clock_hole(&mut self) {
		if !self.program.schedule.is_empty() || self.packing() || self.program.schedule.ended() || self.held.is_some() {
			return;
		}
		let Some((known, due)) = self.slot_due() else {
			return;
		};
		// Use the longest wall-clock slot so the new start is already due even
		// if the source's clock runs slow.
		let span = PCR_INTERVAL.mul_f64(1.0 + jitter::MAX_DRIFT).as_nanos();
		let now = kio::clock::now();
		if self.program.led_rate.is_some() && now.saturating_duration_since(due) <= self.budget() {
			return;
		}
		// The packet schedule can be empty while media still waits in the jitter buffer.
		let until = self
			.jitter
			.reporting()
			.front_deadline()
			.map_or(now, |media| now.min(media));
		let skipped = until.saturating_duration_since(due).as_nanos() / span;
		if skipped > 0 {
			self.program.schedule.skip_empty(known - 1 + skipped);
			// The program clock still maps to the same wall time. Only the PCR
			// on the wire needs to declare the skipped bytes.
			self.program.pcr_discontinuity = true;
		}
	}

	/// Shed what a padded output fell more than [`Self::budget`] behind on, as when its sink
	/// blocks or drains slower than the multiplex rate. Every slot it missed would otherwise go
	/// out at once, and the frames it left unread would reach the jitter buffer as late as a
	/// source clock running far slow. Instead it drops what is due by now and resumes the grid
	/// on the media still to come, flagging the jump as a PCR discontinuity.
	///
	/// It is behind by how long the jitter buffer's front has been overdue since a read last
	/// caught up: a frame held back while the output keeps up (for the program's tables, or a
	/// generation still going out) is no lag of the sink's. At zero delay it sheds nothing, as
	/// passthrough doesn't: there is no budget to fall behind, and frames wait on purpose behind
	/// held video ([`Self::hold_for_video`]).
	/// Returns whether it shed.
	fn shed(&mut self) -> bool {
		// A zero-delay export has no sink-lag budget. Frames may wait in the jitter
		// buffer behind a decode clock, so shedding them would drop valid input.
		// Once every source has ended, the tail goes out late if it must.
		if self.program.delay.is_zero()
			|| self.program.led_rate.is_none()
			|| self.held.is_some()
			|| self.program.schedule.ended()
		{
			return false;
		}
		let Some(caught_up) = self.caught_up else {
			return false;
		};
		let now = kio::clock::now();
		let Some(due) = self.jitter.front_deadline() else {
			return false;
		};
		let behind = now.saturating_duration_since(due.max(caught_up));
		if behind <= self.budget() {
			return false;
		}
		tracing::warn!(?behind, "MPEG-TS output fell behind its multiplex rate, shedding");
		self.jitter.shed(now);
		self.rewind();
		true
	}

	/// Lay out the next due slot, or wake at its deadline. An open source with no
	/// media ready still gets a clock slot, with nulls if the output has a rate.
	fn lay_due(&mut self, waiter: &kio::Waiter) -> Result<()> {
		match self.slot_due() {
			Some((known, at)) if poll_deadline(&mut self.program.slot_timer, at, waiter).is_ready() => {
				self.lay(Some(known))?;
			}
			Some(_) => (),
			None => self.program.slot_timer = None,
		}
		Ok(())
	}

	/// Lay out every grid slot the schedule has settled, one [`Frame`] each: `known` is
	/// the first slot a frame still to be muxed could be due in, or `None` when nothing
	/// more is coming.
	///
	/// How many there are follows the timestamps the publisher declares, not the media it sent, so
	/// only [`LAID`] are laid at once and the rest as those are read ([`Self::relay`]). Nothing is
	/// muxed until all are.
	///
	/// Each frame opens with its slot's PCR: at a multiplex rate, in the adaptation field of
	/// the clock PID's packet when one can go out there, else in a clock packet of its own.
	/// At a multiplex rate its value is the time of its own byte position at the rate, so a
	/// consumer holding only the byte stream (which is every MPEG-TS tool) recovers the same
	/// clock the values assert. The release clock follows those byte positions at a fixed rate
	/// and the nominal slot grid for unpadded output.
	///
	/// The PCR's value never comes from the PES units: a PCR sampled from the DTS would
	/// step with the frame cadence, and no downstream CBR stage can repair that, because a
	/// groomer can only place the clock samples it receives. So the PCR follows its own
	/// grid instead: slots on the media timeline, shared by every exporter of the
	/// broadcast, like [`due`].
	fn lay(&mut self, known: Option<u128>) -> Result<()> {
		if self.program.psi.is_none() {
			return Ok(());
		}
		if known.is_none() {
			self.flush_packs(|_, _| true)?;
		}
		debug_assert!(
			self.program.laying.is_none(),
			"slots settled over others still to be laid"
		);
		self.program.laying = Some(Laying {
			known,
			continuous: known.is_some() && self.clock_running(),
			ended: self.program.schedule.ended(),
		});
		self.relay()
	}

	/// Lay the next slots [`Self::lay`] left, while the output has room for them.
	fn relay(&mut self) -> Result<()> {
		let Some(Laying {
			known,
			continuous,
			ended,
		}) = self.program.laying
		else {
			return Ok(());
		};
		// A source that resumed since holds its own deadlines, not those of the tail before it.
		let current = self.program.schedule.ended();
		self.program.schedule.set_ended(ended);
		let laid = self.lay_slots(known, continuous);
		self.program.schedule.set_ended(current);
		if laid? {
			self.program.laying = None;
		}
		Ok(())
	}

	/// Lay slots before `known` while the output has room for them. Returns whether none is left.
	fn lay_slots(&mut self, known: Option<u128>, continuous: bool) -> Result<bool> {
		let lead = schedule::slot(self.budget().as_nanos());
		loop {
			// A PES of packed frames goes out half the delay before its first is due, so it
			// has that long to reach the decoder.
			if known.is_some()
				&& let Some((index, _)) = self.program.schedule.upcoming(continuous)
			{
				self.flush_packs(|_, due| due <= index + lead)?;
			}
			if self.program.queue.len() >= LAID {
				return Ok(self.program.schedule.settled(known, continuous).is_none());
			}
			let Some(mut slot) = self.program.schedule.advance(known, continuous)? else {
				return Ok(true);
			};
			let clock = adaptation_packet(
				slot.clock.context("a slot without a clock PID")?,
				Some(self.program.schedule.on_wire(slot.pcr)),
			);
			let pmt_pid = self.pmt_pid();
			let (mut payload, charges) = slot.layout(&clock, pmt_pid, &NULL_PACKET);
			// The slot opens with its PCR, in the clock packet or the clock PID's packet that
			// carries it, whose adaptation field flags the break.
			let discontinuity = std::mem::take(&mut self.program.pcr_discontinuity);
			if discontinuity || slot.discontinuity {
				payload[5] |= 0x80;
			}
			self.number(&mut payload);
			let frame = Frame {
				timestamp: slot_clock(slot.index, slot.pace)?,
				decode: None,
				duration: None,
				payload: Bytes::from(payload),
				keyframe: slot.keyframe,
			};
			let psi = self.program.psi.as_mut().expect("checked above");
			// Each copy begun laid the tables as they stood, and the first spent the breaks they flag.
			let mut spent = Vec::new();
			if slot.begun > 0 {
				let (tables, breaks) = psi.stated.clone().context("program tables laid but never set")?;
				psi.sending.extend(std::iter::repeat_n(tables.clone(), slot.begun));
				psi.laid = Some(tables);
				spent = breaks;
			}
			let tables = (0..slot.tables).filter_map(|_| psi.sending.pop_front()).last();
			// Skipped slots retain the source timeline, so silence statistics include the jump.
			let tally = Tally {
				index: slot.index,
				pace: slot.pace,
				pcr: slot.pcr,
				units: slot.units,
				tables,
				charges,
			};
			self.program.queue.push_back((frame, tally));
			if !spent.is_empty() {
				if let Some(flagged) = &mut self.program.flagged {
					flagged.extend(spent);
				}
				self.restate()?;
			}
			// The copies a move waited for may have finished.
			self.follow_pmt()?;
		}
	}

	/// Number the continuity counters of packets about to go out. A packet without a
	/// payload (a clock packet) repeats the counter before it (ISO 13818-1 2.4.3.3); before
	/// anything has gone out on its PID, any value starts a valid run.
	fn number(&mut self, packets: &mut [u8]) {
		for packet in packets.as_chunks_mut::<{ TsPacket::SIZE }>().0 {
			let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
			if pid == 0x1FFF {
				continue;
			}
			let next = self.program.counters.entry(pid).or_default();
			let cc = match packet[3] & 0x10 != 0 {
				true => std::mem::replace(next, (*next + 1) & ContinuityCounter::MAX),
				false => next.wrapping_sub(1) & ContinuityCounter::MAX,
			};
			packet[3] = (packet[3] & 0xf0) | cc;
		}
	}

	/// Packetize a PES payload into 188-byte TS packets.
	fn write_pes(&mut self, out: &mut Vec<u8>, unit: &PesUnit, payload: &[u8]) -> Result<()> {
		let flag = self.breaks(unit.pid);
		pes_packets(out, unit, payload, flag)
	}

	/// Packetize `pes`, a whole PES packet, on `pid` unchanged ([`whole_pes_packets`]).
	fn write_pes_packet(&mut self, out: &mut Vec<u8>, pid: u16, pes: &[u8]) -> Result<()> {
		let flag = self.breaks(pid);
		whole_pes_packets(out, pid, pes, flag)
	}

	/// Packetize a complete PSI or private section verbatim ([`section_packets`]), returning
	/// whether it did rather than drop the section as malformed.
	fn write_section(&mut self, out: &mut Vec<u8>, pid: u16, section: &[u8]) -> Result<bool> {
		// The verbatim track is public; a non-importer producer could publish a frame
		// that isn't a complete section. Drop it (with a warning) rather than emit a
		// malformed section a downstream demuxer would choke on. One bad section must
		// not abort a live export, so this skips instead of erroring.
		if !is_complete_section(section) {
			tracing::warn!(pid, len = section.len(), "dropping malformed private section on export");
			return Ok(false);
		}
		let flag = self.breaks(pid);
		section_packets(out, pid, section, flag)?;
		Ok(true)
	}
}

/// Packetize a PES payload into 188-byte TS packets, flagging a break in the first when `flag`.
fn pes_packets(out: &mut Vec<u8>, unit: &PesUnit, payload: &[u8], flag: bool) -> Result<()> {
	let pts = to_ts_timestamp(unit.timestamp)?;
	// A reordered video frame carries DTS alongside PTS; else PTS-only. The decode clock
	// is continuous ticks, so wrap into the 33-bit wire field here, like the PTS.
	let dts = unit
		.dts
		.map(|t| TsTimestamp::new(t & TS_TIMESTAMP_MASK).map_err(|err| malformed!("{err}")))
		.transpose()?;
	let stream_id = match unit.stream_id {
		Some(id) => StreamId::new(id),
		None if unit.is_video => StreamId::new(StreamId::VIDEO_MIN),
		None => StreamId::new(StreamId::AUDIO_MIN),
	};
	let header = mpeg2ts::pes::PesHeader {
		stream_id,
		priority: false,
		data_alignment_indicator: true,
		copyright: false,
		original_or_copy: false,
		pts: Some(pts),
		dts,
		escr: None,
	};

	// The optional PES header grows by 5 bytes when it also carries a DTS.
	let optional_len = PES_OPTIONAL_LEN + if dts.is_some() { PES_DTS_LEN } else { 0 };

	// `pes_packet_len` counts the optional header plus the payload (not the
	// 6-byte fixed prefix). Only video may use an unbounded length (0).
	let pes_packet_len = if unit.is_video {
		0
	} else {
		u16::try_from(optional_len + payload.len())
			.map_err(|_| malformed!("non-video PES exceeds the 65535-byte PES_packet_length"))?
	};

	let mut offset = 0;
	let mut first = true;
	loop {
		let flag = first && flag;
		let adaptation = ((first && unit.keyframe) || flag).then(|| AdaptationField {
			random_access_indicator: first && unit.keyframe,
			..flags(flag)
		});

		let header_len = if first { 6 + optional_len } else { 0 };
		let af_len = adaptation.as_ref().map(adaptation_size).unwrap_or(0);
		let avail = TsBytes::MAX_SIZE - header_len - af_len;
		let take = avail.min(payload.len() - offset);
		let chunk = &payload[offset..offset + take];

		let ts_payload = if first {
			TsPayload::PesStart(Pes {
				header: header.clone(),
				pes_packet_len,
				data: TsBytes::new(chunk).map_err(|err| malformed!("{err}"))?,
			})
		} else {
			TsPayload::PesContinuation(TsBytes::new(chunk).map_err(|err| malformed!("{err}"))?)
		};

		write_packet(out, unit.pid, adaptation, ts_payload)?;

		offset += take;
		first = false;
		if offset >= payload.len() {
			break;
		}
	}
	Ok(())
}

/// Packetize `pes`, a whole PES packet, into TS packets on `pid` without touching a byte of
/// it, flagging a break in the first packet when `flag` and stuffing the last packet's
/// adaptation field. The `mpeg2ts` writer would rebuild the PES header instead, so the packets
/// are laid out by hand.
fn whole_pes_packets(out: &mut Vec<u8>, pid: u16, pes: &[u8], flag: bool) -> Result<()> {
	ensure!(pid < 0x1FFF, "PID out of range: {pid}");
	let mut offset = 0;
	while offset < pes.len() {
		let start = offset == 0;
		let flag = start && flag;
		// The adaptation field: its length byte, then a flags byte for the break.
		let field = if flag { 2 } else { 0 };
		let take = (TsBytes::MAX_SIZE - field).min(pes.len() - offset);
		let field = TsBytes::MAX_SIZE - take;
		out.extend_from_slice(&[0x47, u8::from(start) << 6 | (pid >> 8) as u8, pid as u8]);
		match field {
			0 => out.push(0x10),
			_ => {
				out.push(0x30);
				out.push((field - 1) as u8);
				if field > 1 {
					out.push(if flag { 0x80 } else { 0 });
					out.resize(out.len() + field - 2, 0xff);
				}
			}
		}
		out.extend_from_slice(&pes[offset..offset + take]);
		offset += take;
	}
	Ok(())
}

/// Packetize a complete PSI or private section verbatim, flagging a break in the first packet
/// when `flag`. The first packet carries the pointer_field plus the section start as a
/// `Section` payload (sets the unit-start bit so the receiver finds the pointer_field);
/// continuations are `Raw`. The section bytes are opaque, so this round-trips byte-for-byte.
fn section_packets(out: &mut Vec<u8>, pid: u16, section: &[u8], flag: bool) -> Result<()> {
	let mut offset = 0;
	let mut first = true;
	loop {
		let flag = (first && flag).then(|| flags(true));
		let payload = if first {
			// pointer_field (1 byte, written by `Section`) eats one payload byte, and a flag
			// for the break its adaptation field.
			let room = TsBytes::MAX_SIZE - 1 - flag.as_ref().map_or(0, adaptation_size);
			let take = room.min(section.len());
			let chunk = &section[..take];
			offset = take;
			TsPayload::Section(Section {
				pointer_field: 0,
				data: TsBytes::new(chunk).map_err(|err| malformed!("{err}"))?,
			})
		} else {
			let take = TsBytes::MAX_SIZE.min(section.len() - offset);
			let chunk = &section[offset..offset + take];
			offset += take;
			TsPayload::Raw(TsBytes::new(chunk).map_err(|err| malformed!("{err}"))?)
		};

		write_packet(out, pid, flag, payload)?;
		first = false;
		if offset >= section.len() {
			break;
		}
	}
	Ok(())
}

/// Serialize one TS packet into `out`. Its continuity counter is numbered when it goes
/// out ([`Export::number`]), since the schedule decides that order.
fn write_packet(
	out: &mut Vec<u8>,
	pid: u16,
	adaptation_field: Option<AdaptationField>,
	payload: TsPayload,
) -> Result<()> {
	let continuity_counter = ContinuityCounter::default();

	let packet = TsPacket {
		header: TsHeader {
			transport_error_indicator: false,
			transport_priority: false,
			pid: Pid::new(pid)?,
			transport_scrambling_control: TransportScramblingControl::NotScrambled,
			continuity_counter,
		},
		adaptation_field,
		payload: Some(payload),
	};

	let mut writer = TsPacketWriter::new(out);
	writer.write_ts_packet(&packet).map_err(|err| malformed!("{err}"))?;
	Ok(())
}

impl<E: catalog::Catalog> Export<crate::catalog::Consumer<E>> {
	pub(super) fn catalog_format(&self) -> crate::catalog::CatalogFormat {
		self.selected().catalog.as_ref().expect("selected catalog").format()
	}
}

/// One adaptation-field-only TS packet carrying the 27 MHz `pcr`, if any, laid out by hand:
/// the `mpeg2ts` serializer writes the six reserved bits between PCR base and extension as
/// zeros where ISO 13818-1 requires ones, and strict analyzers flag that.
///
/// There is no payload, so the field's stuffing fills the packet; its continuity counter is
/// left zero for the caller to number ([`Export::number`]).
pub(super) fn adaptation_packet(pid: u16, pcr: Option<u64>) -> [u8; TsPacket::SIZE] {
	debug_assert!(pid <= 0x1fff);
	let mut packet = [0xff; TsPacket::SIZE];
	// adaptation_field_control = adaptation field only, no scrambling; the field's length
	// covers the rest of the packet, and it sets no flag but PCR_flag.
	packet[..6].copy_from_slice(&[0x47, (pid >> 8) as u8, pid as u8, 0x20, 183, 0]);
	if let Some(pcr) = pcr {
		packet[5] = 0x10;
		packet[6..12].copy_from_slice(&super::schedule::pcr_field(pcr));
	}
	packet
}

/// PES header bytes ahead of the optional region: start code, stream id and packet length.
const PES_PREFIX_LEN: usize = 6;
/// Optional PES header region carrying PTS only: 2 flag bytes + 1 length byte + 5 PTS bytes.
const PES_OPTIONAL_LEN: usize = 3 + 5;
/// Extra bytes when the optional region also carries a DTS (5 DTS bytes).
const PES_DTS_LEN: usize = 5;
/// An adaptation field carrying flags alone, as a PES's first packet does when it starts a group
/// or a break: its length byte and flags byte.
const FLAGS_FIELD_LEN: usize = 2;
/// The most a PCR adds to a packet it rides: an adaptation field of its own.
const PCR_FIELD_LEN: usize = 8;

/// What the mux reads of a frame holding one whole PES packet ([`Kind::PesPacket`]).
struct PesPacket {
	/// Its PTS in 90 kHz ticks, as the 33-bit field carries it.
	pts: Option<u64>,
	/// Its DTS, likewise, where it differs from the PTS.
	dts: Option<u64>,
	/// Where its payload begins, past the header.
	payload: usize,
}

impl PesPacket {
	/// Read `bytes` as exactly one well-formed PES packet of a stream of `stream_type`:
	/// the start code, a `PES_packet_length` that matches, and a complete optional header
	/// where the `stream_id` has one (ISO 13818-1 2.4.3.6). Only video may leave the
	/// length zero, unbounded, as 2.4.3.7 permits.
	fn parse(bytes: &[u8], stream_type: u8) -> Result<Self> {
		// The importer refuses with this same check, so a PES it published never fails here.
		let pes = psi::PesStart::parse(bytes)?;
		// The clock fields it refuses ride through unchanged.
		pes.whole(stream_type)?;
		if let Some(len) = pes.data_len {
			ensure!(
				len == pes.data.len(),
				"PES_packet_length declares {len} payload bytes where the frame holds {}",
				pes.data.len()
			);
		}
		Ok(Self {
			pts: pes.pts,
			dts: pes.dts,
			payload: pes.header.len(),
		})
	}
}

/// A 33-bit PTS read off a placed PES, on the media timeline in 90 kHz ticks: the value
/// nearest its placement `at` that the wrapped field allows, since a PES decodes close to
/// where it is placed.
fn unwrap_pts(pts: u64, at: u64) -> u128 {
	const WRAP: i128 = 1 << 33;
	let base = i128::from(at);
	let ahead = (i128::from(pts) - base).rem_euclid(WRAP);
	let ticks = base + if ahead >= WRAP / 2 { ahead - WRAP } else { ahead };
	ticks.max(0) as u128
}

/// Lead from transport placement to the earliest explicit SCTE-35 splice time.
/// Encrypted, cancelled and immediate commands don't establish a later deadline.
fn splice_lead(section: &[u8], place: Timestamp) -> Option<Duration> {
	fn specified(time: &[u8]) -> Option<u64> {
		let (&flags, pts) = time.split_first()?;
		if flags & 0x80 == 0 {
			return None;
		}
		Some((u64::from(flags & 1) << 32) | u64::from(u32::from_be_bytes(pts.get(..4)?.try_into().ok()?)))
	}

	if !is_complete_section(section) || section.first() != Some(&0xfc) || *section.get(4)? & 0x80 != 0 {
		return None;
	}
	let adjustment =
		(u64::from(section[4] & 1) << 32) | u64::from(u32::from_be_bytes(section.get(5..9)?.try_into().ok()?));
	let len = (usize::from(*section.get(11)? & 0x0f) << 8) | usize::from(*section.get(12)?);
	let command = section.get(14..14 + len)?;
	let at = to_ticks(place).ok()?;
	let unwrap = |pts| unwrap_pts((pts + adjustment) & TS_TIMESTAMP_MASK, at);
	let ticks = match *section.get(13)? {
		0x06 => unwrap(specified(command)?), // time_signal
		0x05 => {
			// splice_insert: event id, cancel indicator, then splice flags.
			if *command.get(4)? & 0x80 != 0 || *command.get(5)? & 0x10 != 0 {
				return None;
			}
			if command[5] & 0x40 != 0 {
				unwrap(specified(command.get(6..)?)?)
			} else {
				let (&count, mut components) = command.get(6..)?.split_first()?;
				let mut earliest = None;
				for _ in 0..count {
					let ticks = unwrap(specified(components.get(1..)?)?);
					earliest = Some(earliest.map_or(ticks, |first: u128| first.min(ticks)));
					components = components.get(6..)?;
				}
				earliest?
			}
		}
		_ => return None,
	};
	let lead = ticks.checked_sub(u128::from(at))?;
	Some(Duration::from_nanos(u64::try_from(lead * 1_000_000_000 / 90_000).ok()?))
}

/// When each Dolby access unit that begins in a PES's `payload` leaves the decoder buffer and
/// the bytes it takes, counting on from `decode`, the PES's PTS: [`Schedule::push_placed`]'s
/// frames. The bytes ahead of the first unit go with it, and a frame the PES leaves
/// unfinished keeps its unit's time for the bytes it holds. Empty with fewer than two units,
/// where the whole PES leaves at once.
fn dolby_removals(codec: Dolby, payload: &[u8], decode: u128) -> Vec<(u128, usize)> {
	let Some(mut offset) = dolby_sync(codec, payload) else {
		return Vec::new();
	};
	let mut frames: Vec<(u128, usize)> = Vec::new();
	let (mut at, mut lead) = (decode, offset);
	while offset < payload.len() {
		let rest = &payload[offset..];
		let Ok(header) = codec.parse(rest) else {
			break;
		};
		let len = header.len.min(rest.len());
		match frames.last_mut() {
			// A substream leaves with its access unit, or the first when that began earlier.
			Some((_, bytes)) if !codec.begins_unit(rest) => *bytes += len,
			None if !codec.begins_unit(rest) => lead += len,
			_ => {
				frames.push((at, len));
				at += 1_000_000_000 * u128::from(header.samples) / u128::from(header.sample_rate.max(1));
			}
		}
		offset += len.max(1);
	}
	if let Some(head) = frames.first_mut() {
		head.1 += lead;
	}
	if let Some(tail) = frames.last_mut() {
		tail.1 += payload.len().saturating_sub(offset);
	}
	frames
}

/// Whether `timestamp` has crossed into a later repetition slot than `last`.
///
/// Slots are absolute on the media timeline (`floor(timestamp / interval)`) rather than
/// measured forward from the previous emission, so a table lands on the same frames no
/// matter when the exporter started. Two exporters of one broadcast then emit the tables
/// at the same points, which a redundant pair compares byte for byte. `None` (nothing
/// emitted yet) is always due, so a fresh exporter leads with the tables and a receiver
/// can tune in without waiting for the next slot.
///
/// A *later* slot, not merely a different one: video is emitted in decode order, so a
/// reordered (B-frame) PTS steps backwards all the time, and re-emitting on every
/// oscillation across a boundary buys nothing and costs a table each way.
fn due(timestamp: Timestamp, last: Option<Timestamp>, interval: Duration) -> bool {
	// "Every frame", which the slot arithmetic can't express (and would divide by zero on).
	if interval.is_zero() {
		return true;
	}
	let Some(last) = last else {
		return true;
	};
	slot(timestamp, interval) > slot(last, interval)
}

/// Record tables muxed at `timestamp` in `last`, the latest [`due`] slot served. It only moves
/// forward: a keyframe presented before a frame muxed ahead of it (another track's, or an
/// earlier picture's) would otherwise hand the slot back, and the next frame crossing into it
/// again would repeat the tables for nothing.
fn served(last: &mut Option<Timestamp>, timestamp: Timestamp) {
	if last.is_none_or(|last| last < timestamp) {
		*last = Some(timestamp);
	}
}

/// Whether a changed SI snapshot may go out: `interval` has elapsed on the media
/// timeline since the entry last hit the wire.
///
/// A floor measured from the entry's own last emission, unlike [`due`]'s absolute
/// grid, so a revision goes out promptly (`SiTrack::dirty`, [`SI_REVISION_INTERVAL`])
/// while a publisher revising every frame still cannot drive the mux at that rate.
/// `None` (never emitted) is always due, so a fresh exporter leads with the tables.
fn si_due(timestamp: Timestamp, last: Option<Timestamp>, interval: Duration) -> bool {
	let Some(last) = last else {
		return true;
	};
	// Reordered (B-frame) timestamps step backwards; saturate rather than wrap so a
	// dip never counts as elapsed time (a zero interval still means "every frame").
	nanos(timestamp).saturating_sub(nanos(last)) >= interval.as_nanos()
}

/// DVB's TDT and TOT: tables whose content is the current time, so a repeat of an
/// unchanged snapshot asserts a time already sent (#2934).
fn is_clock_table(table_id: u8) -> bool {
	matches!(table_id, 0x70 | 0x73)
}

/// Index of `timestamp`'s repetition slot: how many whole `interval`s fit under it.
///
/// Nanoseconds, so the divisor is zero only for a genuinely zero `interval`, which [`due`]
/// takes before it gets here. Coarser units would floor a sub-unit interval to zero and
/// divide by it.
fn slot(timestamp: Timestamp, interval: Duration) -> u128 {
	nanos(timestamp) / interval.as_nanos()
}

/// A grid slot's boundary on the schedule's timeline, as [`Export::clock`] reports it.
fn slot_clock(index: u128, pace: Option<Pace>) -> Result<Timestamp> {
	stamp(pace.map_or_else(|| index * PCR_INTERVAL.as_nanos(), |pace| pace.opens(index)))
}

/// A nanosecond position on the media timeline as a microsecond [`Timestamp`], the
/// scale the exporter stamps its own output in.
fn stamp(nanos: u128) -> Result<Timestamp> {
	let micros = (nanos / 1_000)
		.try_into()
		.map_err(|_| malformed!("media timeline out of range"))?;
	Ok(Timestamp::from_micros(micros)?)
}

/// An adaptation field carrying nothing but `discontinuity_indicator`.
fn flags(discontinuity: bool) -> AdaptationField {
	AdaptationField {
		discontinuity_indicator: discontinuity,
		random_access_indicator: false,
		es_priority_indicator: false,
		pcr: None,
		opcr: None,
		splice_countdown: None,
		transport_private_data: Vec::new(),
		extension: None,
	}
}

/// External byte size of an adaptation field (manual mirror of the crate's
/// private `external_size`); only PCR is ever set.
fn adaptation_size(af: &AdaptationField) -> usize {
	FLAGS_FIELD_LEN + if af.pcr.is_some() { 6 } else { 0 }
}

/// Where an audio frame of `samples` at `rate` presented at `timestamp` sits on the media
/// timeline, counted in frames. Rounded, since a frame need not last whole nanoseconds:
/// AAC's 1,024 samples at 48 kHz.
fn place(timestamp: Timestamp, samples: u64, rate: u32) -> u128 {
	let frame = 1_000_000_000 * u128::from(samples);
	(nanos(timestamp) * u128::from(rate) + frame / 2) / frame
}

/// The 33-bit wire timestamp field (90 kHz). DTS and PTS both wrap into it.
const TS_TIMESTAMP_MASK: u64 = (1 << 33) - 1;

/// Continuous (unwrapped) 90 kHz tick count for a media timestamp. The decode clock runs in
/// this domain so it never wraps mid-stream (the source timestamps are already unwrapped);
/// [`to_ts_timestamp`] masks to the 33-bit wire field only at emission.
///
/// Converted straight from the timestamp's own scale, so a 90 kHz source keeps its ticks and a
/// 29.97 fps or 48 kHz one rounds once rather than through whole nanoseconds and microseconds.
fn to_ticks(timestamp: Timestamp) -> Result<u64, moq_net::TimeOverflow> {
	crate::container::ticks(timestamp, crate::container::NINETY_KHZ)
}

/// A media timestamp on a schedule's timeline, `origin` past the media's ([`Schedule::origin`]),
/// so a DTS before the media's zero is laid at an unsigned time. In the timestamp's own scale, so
/// it orders against another as the media timestamps did.
fn on_schedule(timestamp: Timestamp, origin: Duration) -> Result<Timestamp> {
	let scale = timestamp.scale().ok_or(moq_net::TimeOverflow)?;
	Ok(timestamp.checked_add(Timestamp::try_from(origin)?.convert(scale)?)?)
}

/// A media timestamp in nanoseconds on a schedule's timeline ([`on_schedule`]).
fn scheduled_nanos(timestamp: Timestamp, origin: Duration) -> u128 {
	nanos(timestamp) + origin.as_nanos()
}

/// A media timestamp in nanoseconds.
///
/// Every timestamp the exporter holds has a scale: a track refuses an unscaled frame as it reads
/// one ([`Track::fill`]), an SI revision keeps none, and the rest are stamped here. Zero stands in
/// for one that can't reach here rather than a panic.
fn nanos(timestamp: Timestamp) -> u128 {
	timestamp.as_nanos().unwrap_or_default()
}

fn to_ts_timestamp(timestamp: Timestamp) -> Result<TsTimestamp> {
	// Continuous 90 kHz ticks, wrapped into the 33-bit field.
	TsTimestamp::new(to_ticks(timestamp)? & TS_TIMESTAMP_MASK).map_err(|err| malformed!("{err}"))
}

fn video_kind(config: &VideoConfig, name: &str) -> Result<Kind> {
	ensure_raw(&config.container, "video", name)?;
	// Both in-band (avc3/hev1) and out-of-band (avc1/hvc1) are accepted:
	// ExportSource normalizes both to length-prefixed NALU + avcC/hvcC, and the
	// muxer rewrites them to Annex-B.
	match &config.codec {
		VideoCodec::H264(_) => Ok(Kind::Video(StreamType::H264)),
		VideoCodec::H265(_) => Ok(Kind::Video(StreamType::H265)),
		other => bail_unsupported!("TS export does not support video codec {other:?} (track '{name}')"),
	}
}

/// The delay a track subscription states for an export running `delay` behind: all of it, so a
/// relay resets a group only once it is that old and a replay reaches back that far. A live start
/// joins at the edge whatever this says ([`ExportSource::live`]).
pub(super) fn subscribed(delay: Duration) -> crate::container::Delay {
	crate::container::Delay::default().with_max(delay)
}

/// Skip a stalled group once the group after it runs `delay` past it, and wait that long for a
/// missing one, so a stall shorter than the delay loses nothing. The reader delivers in order, so a
/// group whose tail never arrives holds the next one for the whole delay, and the next group's
/// first frames go out late.
pub(super) fn skipping(source: ExportSource, delay: Duration) -> ExportSource {
	// Keep fresh groups ahead of a growing backlog, even on resume. Oldest first saved
	// remuxed video at 8 Mb/s but lost the passthrough tail at 6 Mb/s and failed to
	// recover passthrough after a 9 s outage at 2 s delay. See moq-dev/moq#12601.
	source.delivery(
		crate::container::Delay::default().with_max(delay),
		moq_net::track::Order::Descending,
	)
}

/// Give infrequent sections one more transport slot to arrive, without moving the join back.
fn stream_source(source: &crate::Source, name: &str, kind: &Kind, delay: Duration) -> Result<ExportSource> {
	let max_age = match kind {
		Kind::Verbatim { .. } if !delay.is_zero() => delay.saturating_add(PCR_INTERVAL),
		_ => delay,
	};
	let source = ExportSource::for_stream(source, name, subscribed(delay).with_max(max_age))?;
	Ok(skipping(source, max_age))
}

/// Start a media track's source at the live edge, the newest group, so the export does not
/// begin on a group up to a delay old and carry that lag ever after; unless `replay`.
/// Verbatim streams are sparse, and anything of theirs ahead of the first keyframe is
/// dropped anyway, so they reach back as far as the skip budget allows.
fn at_edge(source: ExportSource, replay: bool) -> ExportSource {
	match replay {
		true => source,
		false => source.live(),
	}
}

/// Start an `mpegts` section track's source as [`at_edge`] would, if it is MPEG-1/2 video
/// carried whole: video, not sparse, whose groups older than the edge would only be trimmed.
fn stream_edge(source: ExportSource, kind: &Kind, replay: bool) -> ExportSource {
	match kind.class() {
		super::stats::Class::Video => at_edge(source, replay),
		_ => source,
	}
}

/// A video level's T-STD limits (H.222.0 2.14.3.1, 2.17.2), in bits per second and bits.
#[derive(Clone, Copy, Debug)]
struct Level {
	/// The leak from MB into EB, Rbx: 1200 * MaxBR for H.264 whatever the profile (H.222.0
	/// 2.14.3.1), and the profile's CpbNalFactor * MaxBR for H.265.
	leak: u64,
	/// BitRate without an HRD, which `factor` scales to Rx: the profile's cpbBrNalFactor *
	/// MaxBR for H.264 and CpbBrVclFactor * MaxBR for H.265 (CpbVclFactor * HbrFactor, A.4.2).
	bit_rate: u64,
	/// EB without an HRD: 1200 * MaxCPB for H.264 whatever the profile, and the profile's
	/// CpbNalFactor * MaxCPB for H.265.
	cpb: u64,
	/// Rx over an HRD's BitRate, as (numerator, denominator): 1.2 for H.264, CpbBrNalFactor /
	/// CpbBrVclFactor for H.265, which HbrFactor cancels out of.
	factor: (u64, u64),
}

impl Level {
	/// How fast the transport buffer of a stream at `bit_rate` drains, Rx.
	fn rx(&self, bit_rate: u64) -> u64 {
		bit_rate.saturating_mul(self.factor.0) / self.factor.1
	}
}

/// A video rendition's level limits from its catalog codec (H.264 Tables A-1 and A-2, H.265
/// Tables A.8 and A.9), scaled by its profile's factors. A level the tables don't list takes
/// the lowest, and a profile they don't list Main's factors, at or below its own, so both only
/// send its units earlier.
fn video_level(config: &VideoConfig, name: &str) -> Level {
	let level = match &config.codec {
		VideoCodec::H264(h264) => {
			// level_idc 11 with constraint_set3_flag is level 1b for Baseline, Main and Extended.
			let level_1b = h264.level == 11 && h264.constraints & 0x10 != 0 && matches!(h264.profile, 66 | 77 | 88);
			let limits = match h264.level {
				_ if level_1b => Some((128, 350)),
				9 => Some((128, 350)),
				10 => Some((64, 175)),
				11 => Some((192, 500)),
				12 => Some((384, 1_000)),
				13 => Some((768, 2_000)),
				20 => Some((2_000, 2_000)),
				21 | 22 => Some((4_000, 4_000)),
				30 => Some((10_000, 10_000)),
				31 => Some((14_000, 14_000)),
				32 => Some((20_000, 20_000)),
				40 => Some((20_000, 25_000)),
				41 | 42 => Some((50_000, 62_500)),
				50 => Some((135_000, 135_000)),
				51 | 52 | 60 => Some((240_000, 240_000)),
				61 => Some((480_000, 480_000)),
				62 => Some((800_000, 800_000)),
				_ => None,
			};
			// cpbBrNalFactor (H.264 Table A-2; Multiview and Stereo High as High, H.10.2).
			let nal = match h264.profile {
				100 | 118 | 128 => 1_500,
				110 => 3_600,
				122 | 244 | 44 => 4_800,
				_ => 1_200,
			};
			limits.map(|(max_br, max_cpb)| Level {
				leak: 1_200 * max_br,
				bit_rate: nal * max_br,
				cpb: 1_200 * max_cpb,
				factor: (1_200, 1_000),
			})
		}
		VideoCodec::H265(h265) => {
			let limits = match (h265.level_idc, h265.tier) {
				(30, hang::catalog::Tier::Main) => Some((128, 350)),
				(60, hang::catalog::Tier::Main) => Some((1_500, 1_500)),
				(63, hang::catalog::Tier::Main) => Some((3_000, 3_000)),
				(90, hang::catalog::Tier::Main) => Some((6_000, 6_000)),
				(93, hang::catalog::Tier::Main) => Some((10_000, 10_000)),
				(120, hang::catalog::Tier::Main) => Some((12_000, 12_000)),
				(120, hang::catalog::Tier::High) => Some((30_000, 30_000)),
				(123, hang::catalog::Tier::Main) => Some((20_000, 20_000)),
				(123, hang::catalog::Tier::High) => Some((50_000, 50_000)),
				(150, hang::catalog::Tier::Main) => Some((25_000, 25_000)),
				(150, hang::catalog::Tier::High) => Some((100_000, 100_000)),
				(153, hang::catalog::Tier::Main) => Some((40_000, 40_000)),
				(153, hang::catalog::Tier::High) => Some((160_000, 160_000)),
				(156 | 180, hang::catalog::Tier::Main) => Some((60_000, 60_000)),
				(156 | 180, hang::catalog::Tier::High) => Some((240_000, 240_000)),
				(183, hang::catalog::Tier::Main) => Some((120_000, 120_000)),
				(183, hang::catalog::Tier::High) => Some((480_000, 480_000)),
				(186, hang::catalog::Tier::Main) => Some((240_000, 240_000)),
				(186, hang::catalog::Tier::High) => Some((800_000, 800_000)),
				_ => None,
			};
			let (vcl, nal) = h265_cpb_factors(h265);
			let hbr = h265_hbr_factor(h265);
			limits.map(|(max_br, max_cpb)| Level {
				leak: nal * max_br,
				bit_rate: hbr * vcl * max_br,
				cpb: nal * max_cpb,
				factor: (nal, vcl),
			})
		}
		_ => None,
	};
	level.unwrap_or_else(|| {
		tracing::warn!(track = %name, codec = %config.codec, "no T-STD limits for this level; sending its units early");
		Level {
			leak: 1_200 * 64,
			bit_rate: 1_200 * 64,
			cpb: 1_200 * 175,
			factor: (1_200, 1_000),
		}
	})
}

/// An H.265 profile's (CpbVclFactor, CpbNalFactor) (H.265 Table A.9). The range extensions
/// profiles take theirs from the format their general constraint flags cap them at (A.3.5):
/// chroma from `general_max_422chroma` and `general_max_monochrome`, depth from
/// `general_max_8bit`, `_10bit` and `_12bit`. Main, Main 10, Main Still Picture, any other
/// profile, and range extensions flags that name no profile take Main's.
fn h265_cpb_factors(h265: &hang::catalog::H265) -> (u64, u64) {
	const MAIN: (u64, u64) = (1_000, 1_100);
	if h265.profile_idc != 4 {
		return MAIN;
	}
	let [flags, more, ..] = h265.constraint_flags;
	let intra = more & 0x20 != 0;
	let depth = match () {
		_ if flags & 0x02 != 0 => 8,
		_ if flags & 0x04 != 0 => 10,
		_ if flags & 0x08 != 0 => 12,
		_ => 16,
	};
	let monochrome = more & 0x40 != 0;
	let chroma_420 = more & 0x80 != 0;
	let chroma_422 = flags & 0x01 != 0;
	match (monochrome, chroma_420, chroma_422, depth) {
		// Only Monochrome 16 and the intra profiles lift every depth cap (Table A.2), so color
		// at 16 bits without the intra flag is no profile, such as a catalog that drops the flags.
		(false, _, _, 16) if !intra => MAIN,
		(true, _, _, 8) => (667, 733),
		(true, _, _, 10) => (833, 917),
		(true, _, _, 12) => (1_000, 1_100),
		(true, _, _, _) => (1_333, 1_467),
		(false, true, _, 8 | 10) => (1_000, 1_100),
		(false, true, _, _) => (1_500, 1_650),
		(false, false, true, 8 | 10) => (1_667, 1_833),
		(false, false, true, _) => (2_000, 2_200),
		(false, false, false, 8) => (2_000, 2_200),
		(false, false, false, 10) => (2_500, 2_750),
		(false, false, false, 12) => (3_000, 3_300),
		(false, false, false, _) => (4_000, 4_400),
	}
}

/// An H.265 profile's HbrFactor (A.4.2): 2 - `general_lower_bit_rate_constraint_flag` for the
/// range extensions intra profiles, else 1. It scales only BitRate, not the CPB or Rbx.
fn h265_hbr_factor(h265: &hang::catalog::H265) -> u64 {
	let more = h265.constraint_flags[1];
	match h265.profile_idc == 4 && more & 0x20 != 0 {
		true => 2 - u64::from(more & 0x08 != 0),
		false => 1,
	}
}

/// How long `bits` take to arrive at `rate` bits per second: how far ahead of its decode
/// time a decoder buffer that size, filling at that rate, holds a unit.
fn fill(bits: u64, rate: u64) -> Duration {
	let nanos = u128::from(bits) * 1_000_000_000 / u128::from(rate.max(1));
	Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// An audio stream's buffers in a receiver (H.222.0 2.4.2.3): by channel count for ADTS
/// AAC (and Opus, which borrows them), 2 Mb/s and the codec's main buffer for the rest. B
/// reaches as far ahead as it takes to fill at Rx ([`audio_reach`]).
fn audio_buffer(config: &AudioConfig, kind: &Kind) -> Buffer {
	let by_channels = || match config.channel_count {
		0..=2 => (2_000_000, 3_584),
		3..=8 => (5_529_600, 8_976),
		9..=12 => (8_294_400, 12_804),
		_ => (33_177_600, 51_216),
	};
	let (rate, size) = match kind {
		Kind::Aac { .. } | Kind::Adts { .. } | Kind::Opus { .. } => by_channels(),
		Kind::Mp2 { .. } => (2_000_000, 3_584),
		// ATSC A/53 Part 5 5.7, and A/52 Annex G 3.6.1 for E-AC-3.
		Kind::Ac3 => (2_000_000, 2_592),
		Kind::Eac3 => (2_000_000, 12_896),
		_ => (2_000_000, 3_584),
	};
	Buffer {
		rate,
		leak: None,
		size: Some(size),
		transport: 512,
		reach: fill(size as u64 * 8, rate),
	}
}

/// How far ahead of its decode time audio B holds a unit in a multiplex padded to `mux_rate`: as
/// long as B takes to fill at Rx, or at the multiplex rate when that is slower, since nothing
/// reaches B faster than the multiplex carries it, within half of `delay` so a frame keeps the
/// rest to arrive in, as a packed PES does.
///
/// A slow multiplex so spreads its audio over the slots before it decodes and carries it near its
/// own rate. Sent only in the slot it decodes in, every slot would need room for the most audio
/// any one decodes, beside the tables and the clock: about 400 kb/s for 96 kb/s of FFmpeg's AC-3.
fn audio_reach(buffer: &Buffer, mux_rate: Option<u64>, delay: Duration) -> Duration {
	let Some(size) = buffer.size else {
		return buffer.reach;
	};
	let bits = size as u64 * 8;
	let at_rx = fill(bits, buffer.rate);
	match mux_rate {
		Some(mux_rate) if mux_rate < buffer.rate => fill(bits, mux_rate).min(delay / 2).max(at_rx),
		_ => at_rx,
	}
}

/// The DVB AC-3 descriptor's tag (ETSI EN 300 468 6.2.1), marking AC-3 as private data.
const AC3_DESCRIPTOR: u8 = 0x6a;

/// The DVB Enhanced AC-3 descriptor's tag (ETSI EN 300 468 Annex D).
const EAC3_DESCRIPTOR: u8 = 0x7a;

/// Dolby audio's buffers as DVB private data: ETSI TS 101 154 V2.9.1 4.1.6.11 recommends 5,696 bytes
/// for both codecs, smaller than ATSC's E-AC-3 buffer.
const DVB_DOLBY_BUFFER: Buffer = Buffer {
	rate: 2_000_000,
	leak: None,
	size: Some(5_696),
	transport: 512,
	reach: Duration::from_nanos(5_696 * 8 * 1_000_000_000 / 2_000_000),
};

/// Whether `descriptors` name Dolby audio as DVB private data rather than under the ATSC stream
/// types.
fn dvb_dolby(descriptors: &[catalog::Descriptor]) -> bool {
	descriptors
		.iter()
		.any(|d| matches!(d.tag, AC3_DESCRIPTOR | EAC3_DESCRIPTOR))
}

/// The DVB teletext descriptor's tag (ETSI EN 300 468 6.2.43).
const TELETEXT_DESCRIPTOR: u8 = 0x56;

/// A whole-PES stream's buffers, for the kinds its descriptors identify: Dolby audio as DVB
/// private data (ETSI TS 101 154 4.1.6.11), and teletext, whose 480-byte transport buffer drains at
/// 6.75 Mb/s (ETSI EN 300 472 5). Any other stream has none the schedule knows.
fn verbatim_buffer(kind: &Kind, descriptors: &[catalog::Descriptor]) -> Option<Buffer> {
	let Kind::PesPacket { stream_type: 0x06 } = kind else {
		return None;
	};
	descriptors.iter().find_map(|descriptor| match descriptor.tag {
		AC3_DESCRIPTOR | EAC3_DESCRIPTOR => Some(DVB_DOLBY_BUFFER),
		TELETEXT_DESCRIPTOR => Some(Buffer {
			rate: 6_750_000,
			leak: None,
			size: None,
			transport: 480,
			reach: Duration::ZERO,
		}),
		_ => None,
	})
}

/// The Dolby audio a track passes through as DVB private data.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dolby {
	Ac3,
	Eac3,
}

impl Dolby {
	/// The Dolby audio a private-data stream's descriptors identify.
	fn described(descriptors: &[catalog::Descriptor]) -> Option<Self> {
		descriptors.iter().find_map(|descriptor| match descriptor.tag {
			AC3_DESCRIPTOR => Some(Self::Ac3),
			EAC3_DESCRIPTOR => Some(Self::Eac3),
			_ => None,
		})
	}

	/// Bytes needed to attempt a header parse: an E-AC-3 stream's AC-3 core has the longer one.
	fn min_header_len(self) -> usize {
		let ac3 = crate::codec::ac3::DESCRIPTOR.min_header_len;
		match self {
			Self::Ac3 => ac3,
			Self::Eac3 => ac3.max(crate::codec::eac3::DESCRIPTOR.min_header_len),
		}
	}

	/// Parse the header of the sync frame at the start of `data`, of any substream.
	fn parse(self, data: &[u8]) -> crate::codec::legacy::Result<crate::codec::legacy::Header> {
		match self {
			Self::Eac3 if !crate::codec::eac3::ac3_core(data) => crate::codec::eac3::sync_header(data),
			_ => crate::codec::ac3::parse_header(data),
		}
	}

	/// Whether the sync frame at the start of `frame`, whose header parses, begins an access
	/// unit rather than adding a substream to the one before it.
	fn begins_unit(self, frame: &[u8]) -> bool {
		match self {
			Self::Eac3 if !crate::codec::eac3::ac3_core(frame) => crate::codec::eac3::begins_unit(frame),
			_ => true,
		}
	}
}

/// Where the first Dolby sync frame in `payload` begins: a sync word whose header parses and
/// whose frame ends at the next sync word. Failing that, the first that may still begin one,
/// for the next PES to confirm: a frame that runs to the payload's end or past it, or a
/// header the payload cuts short. A sync word in the body of a frame begun before the join can
/// pass for a header, so it is taken only when nothing confirmed follows.
fn dolby_sync(codec: Dolby, payload: &[u8]) -> Option<usize> {
	let mut fallback = None;
	for (i, _) in payload.iter().enumerate().filter(|&(_, &byte)| byte == 0x0b) {
		let rest = &payload[i..];
		match codec.parse(rest) {
			Ok(header) => match rest.get(header.len..) {
				Some([0x0b, 0x77, ..]) => return Some(i),
				Some(next) if !ac3_sync_prefix(next) => continue,
				_ => {}
			},
			Err(_) if rest.len() < codec.min_header_len() && ac3_sync_prefix(rest) => {}
			Err(_) => continue,
		}
		fallback.get_or_insert(i);
	}
	fallback
}

/// Whether `bytes` could begin a Dolby sync word, for all they show of it.
fn ac3_sync_prefix(bytes: &[u8]) -> bool {
	bytes.iter().zip([0x0b, 0x77]).all(|(&byte, sync)| byte == sync)
}

/// Build the elementary-stream payload for a frame of `kind`, repeating an AAC program config
/// element when `pce`. Video needs the resolved avcC/hvcC to rewrite length-prefixed NALs as
/// Annex-B. Section-framed verbatim streams carry no PES payload, so they have none.
fn es_payload(kind: &Kind, record: Option<&Record>, frame: &Frame, pce: bool) -> Result<Option<Vec<u8>>> {
	Ok(match kind {
		Kind::Video(_) => {
			let record = record.context("video codec config (avcC/hvcC) not resolved")?;
			Some(video_es_payload(record, frame)?)
		}
		Kind::Aac { config, .. } => {
			let pce = match pce {
				true => config.program_config.as_deref().unwrap_or_default(),
				false => &[],
			};
			let raw_len = pce.len() + frame.payload.len();
			let header = adts::write_header(config.object_type, config.sample_rate, config.channel_config, raw_len)?;
			let mut framed = Vec::with_capacity(header.len() + raw_len);
			framed.extend_from_slice(&header);
			framed.extend_from_slice(pce);
			framed.extend_from_slice(&frame.payload);
			Some(framed)
		}
		Kind::Adts { .. } => {
			let header = adts::Header::parse(&frame.payload)?;
			header.payload(&frame.payload)?;
			// ADTS names the core; the catalog may name SBR's output rate and channels.
			Some(frame.payload.to_vec())
		}
		// Each moq Opus frame is one packet; prefix the Opus-in-TS control header.
		Kind::Opus { .. } => Some(opus_es_payload(&frame.payload)),
		// Legacy audio frames were ingested whole (framing header included), so
		// they pass through untouched.
		Kind::Mp2 { .. } | Kind::Ac3 | Kind::Eac3 => Some(frame.payload.to_vec()),
		// Section-framed verbatim streams carry no PES payload.
		Kind::Verbatim { .. } => None,
		// The frame is the PES already, written by [`Export::place`].
		Kind::PesPacket { .. } => None,
	})
}

/// The PES stream_id a frame of `kind` goes out under, `None` to derive it from whether it is
/// video: Opus, AC-3 and E-AC-3 are private-data PES, carried under private_stream_1 (ATSC A/52
/// Annex A, ETSI TS 102 366 Annex B, and ffmpeg for Opus).
fn stream_id(kind: &Kind) -> Option<u8> {
	matches!(kind, Kind::Opus { .. } | Kind::Ac3 | Kind::Eac3).then_some(StreamId::PRIVATE_STREAM_1)
}

/// What an avcC/hvcC tells the muxer about the frames read under it.
struct Record {
	/// The avcC/hvcC itself.
	description: Bytes,
	codec: InBandCodec,
	/// The NALU length size.
	length_size: usize,
	/// Its parameter sets as Annex-B, in the record's order.
	prefix: Bytes,
}

impl Record {
	fn parse(stream_type: StreamType, description: &Bytes) -> Result<Self> {
		let (codec, (length_size, params)) = match stream_type {
			StreamType::H264 => (InBandCodec::H264, crate::codec::h264::avcc_params(description)?),
			StreamType::H265 => (InBandCodec::H265, crate::codec::h265::hvcc_params(description)?),
			other => bail_unsupported!("unsupported TS video stream type {other:?}"),
		};
		Ok(Self {
			description: description.clone(),
			codec,
			length_size,
			prefix: annexb::build_prefix(&params),
		})
	}
}

/// What a waiting frame costs its track's byte budget: its payload and the record it was read under.
/// Frames sharing a record each pay for it: a real one takes a few hundred bytes.
fn held_bytes(frame: &Frame, record: Option<&Record>) -> usize {
	frame.payload.len() + record.map_or(0, |record| record.description.len() + record.prefix.len())
}

/// Whether a video frame is an HEVC RADL picture, which leads its keyframe but references only
/// it, so it goes out wherever that keyframe does rather than being trimmed as an orphan.
fn radl(record: Option<&Record>, frame: &Frame) -> bool {
	record.is_some_and(|record| {
		matches!(record.codec, InBandCodec::H265)
			&& crate::codec::h265::hvc1_is_radl(&frame.payload, record.length_size)
	})
}

/// Build the Annex-B elementary-stream payload for one video frame: rewrite the
/// length-prefixed NALs to start-code-delimited NALs, injecting the parameter
/// sets (SPS/PPS, plus VPS for H.265) from the avcC/hvcC after a leading AUD on
/// keyframes so a receiver can tune in mid-stream.
fn video_es_payload(record: &Record, frame: &Frame) -> Result<Vec<u8>> {
	let prefix = if frame.keyframe { &record.prefix[..] } else { &[] };
	let mut out = Vec::with_capacity(frame.payload.len() + prefix.len() + 64);
	let mut nals = annexb::length_prefixed_nals(&frame.payload, record.length_size)?;
	if frame.keyframe {
		if let Some(aud) = nals.take_delimiter(record.codec)? {
			out.extend_from_slice(&annexb::START_CODE);
			out.extend_from_slice(aud);
		}
		out.extend_from_slice(prefix);
	}
	for nal in nals {
		out.extend_from_slice(&annexb::START_CODE);
		out.extend_from_slice(nal?);
	}
	Ok(out)
}

fn audio_kind(config: &AudioConfig, name: &str) -> Result<Kind> {
	ensure_raw(&config.container, "audio", name)?;
	match &config.codec {
		AudioCodec::AAC(codec) => {
			let Some(asc) = &config.description else {
				return Ok(Kind::Adts {
					profile: codec.profile,
					sample_rate: config.sample_rate,
					channels: config.channel_count,
				});
			};
			// The description names the LC core under explicit SBR or PS.
			let in_band = aac::in_band(asc)?;
			// A rebuilt kind repeats the element too, so a catalog update between a PAT/PMT and
			// this track's next frame cannot drop it.
			Ok(Kind::Aac {
				config: in_band,
				repeat: true,
			})
		}
		AudioCodec::Mp2 => Ok(Kind::Mp2 {
			sample_rate: config.sample_rate,
		}),
		AudioCodec::Opus => Ok(Kind::Opus {
			channel_config_code: opus_channel_code(config, name)?,
		}),
		AudioCodec::Ac3 => Ok(Kind::Ac3),
		AudioCodec::Ec3 => Ok(Kind::Eac3),
		other => bail_unsupported!("TS export does not support audio codec {other:?} (track '{name}')"),
	}
}

/// The two PMT descriptors for an Opus elementary stream: the `Opus` registration
/// descriptor (which sets the codec) and the DVB extension descriptor 0x80 carrying
/// the channel configuration. ffmpeg's demuxer requires both to recognize the stream.
///
/// `channel_config_code` is already a plain code ([`opus_channel_code`]): 1 is mono,
/// 2 is stereo, and 3..=8 is the Vorbis family 1 mapping for that many channels.
fn opus_descriptors(channel_config_code: u8) -> Vec<catalog::Descriptor> {
	vec![
		registration(b"Opus"),
		catalog::Descriptor {
			tag: 0x7f,
			// extension_descriptor_tag 0x80, then the plain channel_config_code.
			data: Bytes::copy_from_slice(&[0x80, channel_config_code]),
		},
	]
}

/// A registration descriptor (tag 0x05) naming the format identifier.
fn registration(format: &'static [u8; 4]) -> catalog::Descriptor {
	catalog::Descriptor {
		tag: 0x05,
		data: Bytes::from_static(format),
	}
}

/// Plain `channel_config_code` for an Opus track the extension descriptor can name.
///
/// Family 0, and family 1 with the Vorbis mapping, use that channel count. A missing
/// head is mono or stereo only. Every other layout is refused: the descriptor has no
/// code for it, and a clamped count would name a layout the packets do not have.
fn opus_channel_code(config: &AudioConfig, name: &str) -> Result<u8> {
	let Some(description) = config.description.as_deref() else {
		ensure_supported!(
			matches!(config.channel_count, 1 | 2),
			"TS export cannot label Opus track '{name}' with {} channels and no OpusHead",
			config.channel_count
		);
		return Ok(config.channel_count as u8);
	};

	let mut buf = description;
	let head = opus::Config::parse(&mut buf)
		.map_err(|err| malformed!("TS export cannot read the OpusHead on track '{name}': {err}"))?;
	ensure!(
		head.channel_count == config.channel_count,
		"Opus head has {} channels but the catalog declares {} (track '{name}')",
		head.channel_count,
		config.channel_count
	);

	if let Some(mapping) = &head.mapping {
		let channels = mapping.table().len() as u8;
		let vorbis = opus::Mapping::vorbis(channels).ok();
		ensure_supported!(
			vorbis.as_ref() == Some(mapping),
			"TS export cannot label Opus track '{name}': channel mapping family {} is not the Vorbis layout",
			mapping.family()
		);
	}

	let code = u8::try_from(head.channel_count).map_err(|_| {
		unsupported!(
			"TS export cannot label Opus track '{name}' with {} channels",
			head.channel_count
		)
	})?;
	ensure_supported!(
		(1..=8).contains(&code),
		"TS export cannot label Opus track '{name}' with {code} channels"
	);
	Ok(code)
}

/// Wrap a raw Opus packet in the Opus-in-TS access-unit control header, producing one
/// PES access unit. Emits the 11-bit `0x3FF` sync (no trim, no control extension), then
/// the `0xFF`-run `au_size`, then the packet.
fn opus_es_payload(packet: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(packet.len() + 4);
	// Sync 0x3FF over 11 bits: all of byte 0 (0x7F) plus the top 3 bits of byte 1. The
	// low 5 bits of byte 1 are the start-trim/end-trim/control-extension flags, all clear.
	out.push(0x7f);
	out.push(0xe0);
	// au_size: a run of 0xFF bytes summing toward the size, then a final byte < 0xFF. A
	// size that is an exact multiple of 255 still emits a terminating 0x00 byte.
	let mut n = packet.len();
	loop {
		out.push(n.min(255) as u8);
		if n < 255 {
			break;
		}
		n -= 255;
	}
	out.extend_from_slice(packet);
	out
}

/// The PMT descriptors recorded for `name` in the `mpegts` section, if any.
fn track_descriptors<E>(mpegts: &catalog::Mpegts, catalog: &hang::Catalog<E>, name: &str) -> Vec<catalog::Descriptor> {
	mpegts
		.recorded(catalog, name)
		.map(|t| t.descriptors.clone())
		.unwrap_or_default()
}

/// One section-framed verbatim frame must be exactly one section: at least the
/// 3-byte header and a total length matching the declared section_length.
/// Structural only (no table semantics); the bytes are still carried verbatim.
fn is_complete_section(section: &[u8]) -> bool {
	section.len() >= 3 && section.len() == 3 + ((((section[1] & 0x0f) as usize) << 8) | section[2] as usize)
}

fn ensure_raw(container: &Container, kind: &str, name: &str) -> Result<()> {
	match container {
		// TS carries raw codec payloads, like Legacy, LOC, Raw, and CTS formats.
		Container::Legacy | Container::Loc | Container::Raw | Container::Cts => Ok(()),
		Container::Cmaf { .. } => bail_unsupported!("TS export does not support CMAF {kind} track '{name}'"),
		other => bail_unsupported!(
			"TS export does not support container '{}' on {kind} track '{name}'",
			crate::error::container_kind(other)
		),
	}
}

/// The HRD declared by the first (base-layer) SPS in a video rendition's avcC/hvcC.
fn declared_hrd(stream_type: StreamType, description: &[u8]) -> Option<Hrd> {
	match stream_type {
		StreamType::H264 => {
			crate::codec::h264::sps_hrd(crate::codec::h264::Avcc::parse(description).ok()?.sps.first()?)
		}
		StreamType::H265 => crate::codec::h265::sps_hrd(
			crate::codec::h265::base_sps(&crate::codec::h265::Hvcc::parse(description).ok()?.sps).ok()??,
		),
		_ => None,
	}
}

/// The reordering declared by the first (base-layer) SPS in a video rendition's avcC/hvcC.
fn declared_reorder(stream_type: StreamType, description: &[u8]) -> Option<Reorder> {
	match stream_type {
		StreamType::H264 => {
			crate::codec::h264::sps_reorder(crate::codec::h264::Avcc::parse(description).ok()?.sps.first()?)
		}
		StreamType::H265 => crate::codec::h265::sps_reorder(
			crate::codec::h265::base_sps(&crate::codec::h265::Hvcc::parse(description).ok()?.sps).ok()??,
		),
		_ => None,
	}
}

/// Whether an H.264 SPS codes field pictures or field macroblock pairs, so its depth in frames
/// counts each pair of fields once.
fn declared_fields(stream_type: StreamType, description: &[u8]) -> bool {
	match stream_type {
		StreamType::H264 => crate::codec::h264::Avcc::parse(description)
			.ok()
			.and_then(|avcc| crate::codec::h264::sps_interlaced(avcc.sps.first()?))
			.unwrap_or(false),
		_ => false,
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use moq_net::Timestamp;

	use crate::container::decode::Bound;

	/// A second's lookahead with no floor.
	const SECOND: Bound = Bound::Ticks {
		floor: 0,
		lookahead: 90_000,
	};

	use super::{
		Buffer, DecodeClock, Dolby, Kind, Laid, PES_OPTIONAL_LEN, PSI_INTERVAL, PesPacket, PesUnit, Psi, Settle,
		dolby_removals, due, is_complete_section, pes_packets, served, si_due, slot, unwrap_pts, verbatim_buffer,
	};

	/// The schedule origin the hand-built tracks here run on.
	const ORIGIN: Duration = Duration::from_secs(2);

	/// A timestamp converts straight to 90 kHz ticks, rounding once: through whole nanoseconds and
	/// then whole microseconds, a 29.97 fps picture, a 48 kHz AAC frame, or a 90 kHz PTS lands a
	/// tick early.
	#[test]
	fn a_timestamp_converts_to_ticks_in_one_rounding() {
		for n in 0..10_000u64 {
			let at = |value: u64, scale: u64| super::to_ticks(Timestamp::from_scale(value, scale).unwrap()).unwrap();
			assert_eq!(at(1001 * n, 30_000), 3003 * n, "29.97 fps picture {n}");
			assert_eq!(at(1001 * n, 60_000), 3003 * n / 2, "59.94 fps picture {n}");
			assert_eq!(at(1024 * n, 48_000), 1920 * n, "48 kHz AAC frame {n}");
			assert_eq!(at(n, 90_000), n, "90 kHz PTS {n}");
		}
		// One past the wire field's wrap stays continuous.
		assert_eq!(
			super::to_ticks(Timestamp::from_scale(1 << 33, 90_000).unwrap()).unwrap(),
			1 << 33
		);
	}

	/// The tables as they stand take the version after the last laid, whatever was set on the
	/// schedule meanwhile, and the last laid's own when they come back to it. The PAT keeps its
	/// own version until its network entry or PMT PID changes.
	#[test]
	fn a_revision_takes_the_version_after_the_last_laid() {
		use mpeg2ts::ts::{Pid, VersionNumber};

		let pmt = |pids: &[u16]| super::psi::Pmt {
			program_number: 1,
			pcr_pid: Pid::new(0x100).ok(),
			program_info: Vec::new(),
			streams: pids
				.iter()
				.map(|&pid| super::psi::Es {
					stream_type: 0x0f,
					pid: Pid::new(pid).unwrap(),
					descriptors: Vec::new(),
				})
				.collect(),
		};
		let mut psi = Psi {
			transport_stream_id: 1,
			pmt: pmt(&[0x100]),
			pmt_pid: 0x20,
			moving: None,
			left: Vec::new(),
			led: None,
			stated: None,
			laid: None,
			sending: Default::default(),
			out: None,
		};
		let version = |version| VersionNumber::from_u8(version).unwrap();
		let first = (version(3), version(7));
		let versions = |laid: &Laid| (laid.version.as_u8(), laid.pat_version.as_u8());
		let laid = psi.current(false, first).unwrap();
		assert_eq!(versions(&laid), (3, 7));
		psi.laid = Some(laid.clone());

		psi.pmt = pmt(&[0x100, 0x101]);
		let revised = psi.current(false, first).unwrap();
		assert_eq!(versions(&revised), (4, 7));
		assert_eq!(revised.pat, laid.pat);

		psi.pmt = pmt(&[0x100]);
		assert_eq!(versions(&psi.current(false, first).unwrap()), (3, 7));

		let network = psi.current(true, first).unwrap();
		assert_eq!(versions(&network), (3, 8));
		assert_ne!(network.pat, laid.pat);

		// A moved PMT re-encodes the PAT at its own next version, naming the new PID: after 31
		// PMT revisions, the PMT's next is the PAT's last.
		psi.laid = Some(Laid {
			version: version(31),
			pat_version: version(0),
			..laid
		});
		psi.pmt_pid = 0x30;
		let moved = psi.current(false, first).unwrap();
		assert_eq!(versions(&moved), (31, 1));
		let Some(super::psi::PatUpdate::Changed(pat)) = super::psi::PatAssembler::default().push([&moved.pat[..]])
		else {
			panic!("the PAT is one section");
		};
		assert_eq!(pat.programs[0].pmt_pid.as_u16(), 0x30);
	}

	/// How many unmarked steps back [`super::Track::steps_back`] counts on video read in decode
	/// order, each frame presented at `(ms, keyframe)`, clocked as [`super::Track::queue`] clocks
	/// it: on a clock per group at the catalog `reorder` depth, or inferred when it declares none.
	async fn video_steps(reorder: Option<usize>, frames: &[(u64, bool)]) -> u64 {
		rebound_video_steps(reorder, &[frames]).await
	}

	/// [`video_steps`] over `legs`, each after the first read from a source the catalog rebound
	/// the track to, which leaves it no declared clock ([`super::Export::rebind`]).
	async fn rebound_video_steps(reorder: Option<usize>, legs: &[&[(u64, bool)]]) -> u64 {
		use crate::catalog::hang::Wire;
		use crate::container::{Kind as MediaKind, Producer};

		let broadcast = moq_net::broadcast::Info::new().produce();
		let publisher = broadcast.create_track("video", hang::container::track_info(0)).unwrap();
		let _publisher = Producer::new(publisher, Wire::legacy(MediaKind::Video));
		let source = crate::source::announced(&broadcast.consume()).await;
		let source = super::ExportSource::for_stream(
			&source,
			"video",
			crate::container::Delay::default().with_max(Duration::from_secs(2)),
		)
		.unwrap();
		let mut track = super::Track::new(source, Kind::Video(mpeg2ts::es::StreamType::H264), ORIGIN);
		track.timing.reorder = reorder;
		let arrived = kio::clock::now();
		for (leg, frames) in legs.iter().enumerate() {
			if leg > 0 {
				track.clock = DecodeClock::default();
				track.declared = None;
			}
			for &(at, keyframe) in frames.iter() {
				let mut pending = super::Pending {
					frame: super::Frame {
						timestamp: ms(at),
						decode: None,
						duration: None,
						payload: bytes::Bytes::new(),
						keyframe,
					},
					restart: track.steps,
					skip: track.steps,
					cut: 0,
					arrived,
					read: arrived,
					delivered: Default::default(),
				};
				track.steps_back(&mut pending);
				if pending.restart != track.restart {
					track.restart = pending.restart;
					track.clock = DecodeClock::default();
					track.declared = track.declared.take().map(super::DeclaredClock::restart);
				}
				if keyframe {
					let prior = track.declared.take();
					track.declared = reorder.map(|depth| super::DeclaredClock::after(prior, depth));
				}
				let pts = super::to_ticks(ms(at)).unwrap();
				match &mut track.declared {
					Some(clock) => {
						clock.push(Some((pending, None)), pts, ms(at)).unwrap();
						while clock.pop(false).unwrap().is_some() {}
					}
					None => track.clock.push((pending, None), pts, arrived, 0),
				}
			}
		}
		track.steps
	}

	/// Two groups of a B-pyramid two frames deep, 40 ms a frame, in decode order from `at` ms, its
	/// second group stepped back `step` ms after its first `before` frames.
	fn pyramid(at: u64, step: u64, before: usize) -> Vec<(u64, bool)> {
		const ORDER: [u64; 9] = [0, 4, 2, 1, 3, 8, 6, 5, 7];
		(0..2)
			.flat_map(|group| ORDER.map(move |place| (group, place)))
			.enumerate()
			.map(|(index, (group, place))| {
				let pts = at + (group * 9 + place) * 40;
				let pts = if index >= 9 + before { pts - step } else { pts };
				(pts, place == 0)
			})
			.collect()
	}

	/// A rendition that declares its `reorder` proves a frame following more frames than that in
	/// presentation order stepped back, while its own reordering is left as it is.
	#[tokio::test(start_paused = true)]
	async fn a_declared_reorder_bounds_a_step_back() {
		assert_eq!(
			video_steps(Some(2), &pyramid(10_000, 0, 0)).await,
			0,
			"in-bound reordering"
		);
		for step in [300, 560] {
			assert_eq!(
				video_steps(Some(2), &pyramid(10_000, step, 4)).await,
				1,
				"a {step} ms step within a group"
			);
			assert_eq!(
				video_steps(Some(2), &pyramid(10_000, step, 0)).await,
				1,
				"a group stepped whole by {step} ms"
			);
		}
		// Two frames back is within the declared depth, however far back they are presented.
		let deep = [(10_000, true), (11_000, false), (11_040, false), (10_040, false)];
		assert_eq!(
			video_steps(Some(2), &deep).await,
			0,
			"in-bound reordering past the delay"
		);
		// A group no deeper than the depth holds too few frames to bound a reorder, but a keyframe
		// presents after every frame before it.
		let short = [(10_000, true), (10_040, false), (9_000, true), (9_040, false)];
		assert_eq!(video_steps(Some(2), &short).await, 1, "a short group stepped back");
		// A rebind leaves no clock, but the new source's first keyframe still steps back.
		let (before, after) = (&short[..2], &short[2..]);
		assert_eq!(
			rebound_video_steps(Some(2), &[before, after]).await,
			1,
			"a rebound source stepped back"
		);
		// Open-GOP leading pictures present before their keyframe, after the group before.
		let open = [
			(10_000, true),
			(10_160, false),
			(10_080, false),
			(10_040, false),
			(10_120, false),
			(10_360, true),
			(10_240, false),
			(10_200, false),
			(10_280, false),
			(10_320, false),
		];
		assert_eq!(video_steps(Some(2), &open).await, 0, "open-GOP leading pictures");
	}

	/// Video that declares no `reorder` is left as it is: neither a deep reorder nor a step back
	/// can be told apart from the timestamps, so neither restarts the timeline.
	#[tokio::test(start_paused = true)]
	async fn undeclared_reordering_never_steps_back() {
		let slow = [(0, true), (1_600, false), (800, false)];
		assert_eq!(video_steps(None, &slow).await, 0, "reordering past the delay");
		assert_eq!(
			video_steps(None, &pyramid(10_000, 560, 4)).await,
			0,
			"a step past the delay"
		);
	}

	/// The same available video/audio backlog must choose the same start in either fill order.
	#[tokio::test(start_paused = true)]
	async fn track_fill_observes_every_available_track_before_acquisition() {
		use crate::catalog::hang::Wire;
		use crate::container::{Kind as MediaKind, Producer};

		for order in [[0, 1], [1, 0]] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let mut publishers = Vec::new();
			for name in ["video", "audio"] {
				let track = broadcast.create_track(name, hang::container::track_info(0)).unwrap();
				publishers.push(Producer::new(track, Wire::legacy(MediaKind::Data)));
			}
			let source = crate::source::announced(&broadcast.consume()).await;
			let mut tracks = Vec::new();
			for (pid, name, kind) in [
				(1, "video", Kind::Video(mpeg2ts::es::StreamType::H264)),
				(2, "audio", Kind::Mp2 { sample_rate: 48_000 }),
			] {
				let source = super::ExportSource::for_stream(
					&source,
					name,
					crate::container::Delay::default().with_max(Duration::from_secs(2)),
				)
				.unwrap();
				let mut track = super::Track::new(source, kind, ORIGIN);
				track.pid = pid;
				tracks.push(track);
			}
			let frame = |at| super::Frame {
				timestamp: ms(at),
				decode: None,
				duration: None,
				payload: bytes::Bytes::from_static(b"frame"),
				keyframe: at % 600 == 0,
			};
			let start = kio::clock::now();
			let mut jitter = super::jitter::Buffer::new(Duration::from_millis(500));
			let mut names = super::Names::default();
			let [audio, video] = ["audio", "video"].map(|name| names.intern(name));
			jitter.expect([&video, &audio].map(|name| super::TrackKey::new(0, name)));
			let mut trimmed = 0;
			for publisher in &mut publishers {
				publisher.write(frame(0)).unwrap();
			}
			// As in Export::poll_next, the first held frame of each track arrives first.
			kio::wait(|waiter| {
				for (track, name) in tracks.iter_mut().zip([&video, &audio]) {
					track
						.fill(
							name,
							waiter,
							&mut super::Input {
								waiting_for_header: false,
								video_start: None,
								jitter: &mut jitter,
								trimmed: &mut trimmed,
							},
						)
						.unwrap();
				}
				if jitter.len() == 2 {
					std::task::Poll::Ready(())
				} else {
					std::task::Poll::Pending
				}
			})
			.await;
			for (index, publisher) in publishers.iter_mut().enumerate() {
				let end = if index == 0 { 1_200 } else { 800 };
				for at in (40..=end).step_by(40) {
					publisher.write(frame(at)).unwrap();
				}
				publisher.finish_in_place().unwrap();
			}
			let waiter = kio::Waiter::noop();
			for index in order {
				tracks[index]
					.fill(
						[&video, &audio][index],
						&waiter,
						&mut super::Input {
							waiting_for_header: false,
							video_start: None,
							jitter: &mut jitter,
							trimmed: &mut trimmed,
						},
					)
					.unwrap();
			}
			assert!(jitter.poll_next(&waiter).is_pending());
			// The last available audio frame, including its scheduling lead, anchors both orders.
			let (decode, key, _) = tracks[1].released.unwrap();
			assert_eq!(
				decode.as_nanos().unwrap(),
				Duration::from_millis(800).as_nanos() + ORIGIN.as_nanos()
			);
			assert_eq!(
				jitter.at(0, key.try_into().unwrap()),
				Some(start.saturating_add(Duration::from_millis(500))),
				"{order:?}"
			);
			tokio::time::advance(Duration::from_millis(500)).await;
			let video = std::iter::from_fn(|| match jitter.poll_next(&waiter) {
				std::task::Poll::Ready(ready) => Some(ready.unwrap()),
				std::task::Poll::Pending => None,
			})
			.find(|ready| ready.track.name == video)
			.expect("a video start");
			assert_eq!(video.item.frame.timestamp.as_micros().unwrap(), 600_000, "{order:?}");
		}
	}

	/// The first group after the timeline restarts at zero steps its leading frames at the declared
	/// clock's cadence before the restart, below the zero, where the zero would leave a tick apart.
	#[tokio::test(start_paused = true)]
	async fn a_restart_to_zero_steps_leading_frames_at_the_cadence() {
		use crate::catalog::hang::Wire;
		use crate::container::{Kind as MediaKind, Producer};

		let broadcast = moq_net::broadcast::Info::new().produce();
		let publisher = broadcast.create_track("video", hang::container::track_info(0)).unwrap();
		let _publisher = Producer::new(publisher, Wire::legacy(MediaKind::Video));
		let source = crate::source::announced(&broadcast.consume()).await;
		let source = super::ExportSource::for_stream(
			&source,
			"video",
			crate::container::Delay::default().with_max(Duration::from_secs(2)),
		)
		.unwrap();
		let mut track = super::Track::new(source, Kind::Video(mpeg2ts::es::StreamType::H264), ORIGIN);
		let name = super::Names::default().intern("video");
		track.key = super::TrackKey::new(0, &name);
		track.timing.reorder = Some(2);
		let mut jitter = super::jitter::Buffer::new(Duration::ZERO);
		let arrived = kio::clock::now();
		// Restarted by a marker, as a followed broadcast presenting from zero restarts it.
		for (restart, start) in [(0, 10_000), (1, 0)] {
			for (at, keyframe) in [(0, true), (160, false), (80, false), (40, false), (120, false)] {
				let pending = super::Pending {
					frame: super::Frame {
						timestamp: ms(start + at),
						decode: None,
						duration: None,
						payload: bytes::Bytes::new(),
						keyframe,
					},
					restart,
					skip: restart,
					cut: 0,
					arrived,
					read: arrived,
					delivered: Default::default(),
				};
				track.queue(&name, pending, &mut jitter).unwrap();
			}
		}
		track.release(&name, &mut jitter, true).unwrap();
		let waiter = kio::Waiter::noop();
		let dts: Vec<i64> = std::iter::from_fn(|| match jitter.poll_next(&waiter) {
			std::task::Poll::Ready(ready) => Some(ready.unwrap()),
			std::task::Poll::Pending => None,
		})
		.map(|ready| {
			let pts = super::to_ticks(ready.item.frame.timestamp).unwrap();
			let dts = ready.item.dts.unwrap_or(pts);
			((dts << 31) as i64) >> 31
		})
		.collect();
		let ticks = |ms: i64| ms * 90;
		assert_eq!(
			dts,
			[
				ticks(10_000 - 160),
				ticks(10_000 - 80),
				ticks(10_000),
				ticks(10_040),
				ticks(10_080),
				ticks(-80),
				ticks(-40),
				0,
				ticks(40),
				ticks(80),
			]
		);
	}

	fn ms(value: u64) -> Timestamp {
		Timestamp::from_millis(value).unwrap()
	}

	#[test]
	fn aac_without_a_description_preserves_adts() {
		let config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 44_100, 1);
		let kind = super::audio_kind(&config, "audio").unwrap();
		let mut packet = super::adts::write_header(2, 44_100, 1, 3).unwrap().to_vec();
		packet.extend_from_slice(&[0x01, 0x52, 0xf2]);
		let frame = super::Frame {
			timestamp: ms(0),
			decode: None,
			payload: packet.clone().into(),
			keyframe: true,
			duration: None,
		};
		assert_eq!(super::es_payload(&kind, None, &frame, true).unwrap().unwrap(), packet);
	}

	#[test]
	fn video_es_payload_keeps_aud_first() {
		for (stream_type, params, aud, slice) in [
			(
				super::StreamType::H264,
				vec![vec![0x67, 0x42, 0, 0x1f], vec![0x68, 0xce]],
				vec![0x09, 0x10],
				vec![0x65, 0x88],
			),
			(
				super::StreamType::H265,
				vec![vec![0x40, 1], vec![0x42, 1], vec![0x44, 1]],
				vec![0x46, 1, 0x10],
				vec![0x26, 1, 0x88],
			),
		] {
			let params: Vec<bytes::Bytes> = params.into_iter().map(bytes::Bytes::from).collect();
			let description = if stream_type == super::StreamType::H264 {
				crate::codec::h264::build_avcc(&params[..1], &params[1..]).unwrap()
			} else {
				let mut hvcc = vec![0; 23];
				hvcc[21] = 3;
				hvcc[22] = 3;
				for (kind, nal) in (32..=34).zip(&params) {
					hvcc.extend_from_slice(&[kind, 0, 1]);
					hvcc.extend_from_slice(&(nal.len() as u16).to_be_bytes());
					hvcc.extend_from_slice(nal);
				}
				hvcc.into()
			};
			let record = super::Record::parse(stream_type, &description).unwrap();
			for keyframe in [false, true] {
				for leading in [None, Some(aud.as_slice())] {
					let mut payload = Vec::new();
					for nal in leading.into_iter().chain([slice.as_slice()]) {
						payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
						payload.extend_from_slice(nal);
					}
					let frame = super::Frame {
						timestamp: ms(0),
						decode: None,
						payload: payload.into(),
						keyframe,
						duration: None,
					};
					let mut expected = Vec::new();
					if let Some(aud) = leading {
						expected.extend_from_slice(&super::annexb::START_CODE);
						expected.extend_from_slice(aud);
					}
					if keyframe {
						expected.extend_from_slice(&super::annexb::build_prefix(&params));
					}
					expected.extend_from_slice(&super::annexb::START_CODE);
					expected.extend_from_slice(&slice);
					assert_eq!(super::video_es_payload(&record, &frame).unwrap(), expected);
				}
			}
		}
	}

	/// A six-block E-AC-3 sync frame of 512 bytes: `stream` is byte 2's top bits (strmtyp,
	/// substreamid) and `rate` byte 4 (fscod, numblkscod, acmod, lfeon).
	fn eac3(stream: u8, rate: u8) -> Vec<u8> {
		let mut frame = vec![0x0b, 0x77, stream, 0xff, rate, 0x80];
		frame.resize(512, 0xaa);
		frame
	}

	/// Teletext passed through as DVB private data takes its transport buffer's rate from
	/// EN 300 472, so the schedule spreads it no faster than a receiver passes it on; private
	/// data nothing identifies has no buffers.
	#[test]
	fn teletext_drains_at_its_own_rate() {
		let kind = Kind::PesPacket { stream_type: 0x06 };
		let descriptor = |tag| super::catalog::Descriptor {
			tag,
			data: bytes::Bytes::from_static(b"eng\x09\x00"),
		};
		assert_eq!(
			verbatim_buffer(&kind, &[descriptor(0x56)]),
			Some(Buffer {
				rate: 6_750_000,
				leak: None,
				size: None,
				transport: 480,
				reach: Duration::ZERO,
			})
		);
		assert_eq!(verbatim_buffer(&kind, &[descriptor(0x0a)]), None);
	}

	/// A publisher's timestamps can reach the end of the tick range; the clock holds there
	/// rather than overflowing.
	#[test]
	fn the_decode_clock_holds_at_the_end_of_the_tick_range() {
		assert_eq!(
			run_clock(&[u64::MAX, u64::MAX], 0, 0),
			[i128::from(u64::MAX), i128::from(u64::MAX)]
		);
		assert_eq!(
			run_clock(&[u64::MAX, 0], 0, 0),
			[i128::from(u64::MAX), i128::from(u64::MAX)]
		);
	}

	/// An untrusted catalog's AAC bitrate can be anything; the audio floor saturates at the
	/// decoder buffer's frame cap, as any bitrate past it does.
	#[test]
	fn an_absurd_aac_bitrate_saturates_the_audio_floor() {
		let floor = |bitrate| {
			let mut catalog = crate::catalog::hang::Catalog::<crate::container::ts::catalog::Ext>::default();
			let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
			config.bitrate = Some(bitrate);
			catalog.audio.renditions.insert("audio".into(), config);
			super::AudioFloor::new(0, &catalog, &mut Default::default()).rate(|_| 0)
		};
		assert_eq!(floor(u64::MAX), floor(1 << 40));
	}

	/// Push a decode-order PTS stream (90 kHz) through the decode clock under a catalog
	/// `jitter` and a declared reorder `floor`, flushing at the end, and return the DTS per
	/// frame.
	fn run_clock(pts: &[u64], jitter: u64, floor: u64) -> Vec<i128> {
		let mut clock = DecodeClock::default();
		let mut dts = vec![0; pts.len()];
		for (i, &p) in pts.iter().enumerate() {
			clock.push(i, p, kio::clock::Instant::ZERO, 0);
			while let Some((i, d)) = clock.pop(
				Bound::Ticks {
					floor,
					lookahead: jitter,
				},
				Settle::Due,
			) {
				dts[i] = d;
			}
		}
		while let Some((i, d)) = clock.pop(
			Bound::Ticks {
				floor,
				lookahead: jitter,
			},
			Settle::All,
		) {
			dts[i] = d;
		}
		dts
	}

	#[test]
	fn an_inferred_clock_keeps_leading_dts_signed() {
		assert_eq!(run_clock(&[0, 3_600, 1_800], 3_600, 3_600), [-3_600, -1_800, 0]);
	}

	/// A burst sharing one PTS, read at once, never settles by time or by a later PTS, so the
	/// byte budget settles it.
	#[test]
	fn a_decode_clock_burst_sharing_a_pts_settles_at_the_byte_budget() {
		const MAX_BYTES: usize = 10_000;
		let start = kio::clock::Instant::ZERO;
		let delay = Duration::from_millis(500);
		let mut clock = DecodeClock::default();
		let (mut held, mut most) = (0, 0);
		for index in 0..1_000u32 {
			clock.push(index, 0, start, 1_000);
			held += 1;
			while clock
				.pop(SECOND, clock.settle(SECOND, start, delay, MAX_BYTES))
				.is_some()
			{
				held -= 1;
			}
			most = most.max(held);
		}
		assert!(
			most <= 17,
			"held {most} frames of 1,000 bytes past a {MAX_BYTES} byte budget"
		);
	}

	/// One frame alone filling the byte budget does not settle the B-frames reordered around it:
	/// fewer frames are held than any codec reorders.
	#[test]
	fn a_frame_filling_the_byte_budget_keeps_the_reorder() {
		const MAX_BYTES: usize = 1_000_000;
		const BOUND: Bound = Bound::Ticks {
			floor: 36_000,
			lookahead: 90_000,
		};
		let start = kio::clock::Instant::ZERO;
		let delay = Duration::from_millis(500);
		let mut clock = DecodeClock::default();
		let mut dts = vec![0; 5];
		let frames = [(0, 16), (4, MAX_BYTES - 8), (2, 8), (1, 8), (3, 8)];
		for (i, (rank, bytes)) in frames.into_iter().enumerate() {
			clock.push(i, 900_000 + rank * 18_000, start, bytes);
			while let Some((i, d)) = clock.pop(BOUND, clock.settle(BOUND, start, delay, MAX_BYTES)) {
				dts[i] = d;
			}
		}
		while let Some((i, d)) = clock.pop(BOUND, Settle::All) {
			dts[i] = d;
		}
		assert_eq!(dts, [864_000, 882_000, 900_000, 918_000, 936_000]);
	}

	/// A budget filled by one frame and the reordered frames around it still counts the B-frames
	/// already read in the reorder delay, so none decodes after it is presented.
	#[test]
	fn a_budget_filled_past_the_reorder_depth_keeps_the_delay() {
		const MAX_BYTES: usize = 1_000_000;
		let start = kio::clock::Instant::ZERO;
		let delay = Duration::from_millis(500);
		let ranks = [0, 4, 2, 1, 3].into_iter().chain(5..=40);
		let mut clock = DecodeClock::default();
		let mut dts = Vec::new();
		for (i, rank) in ranks.enumerate() {
			let bytes = if i == 1 { MAX_BYTES - 512 } else { 16 };
			clock.push(i, 900_000 + rank * 3_000, start, bytes);
			while let Some((i, d)) = clock.pop(SECOND, clock.settle(SECOND, start, delay, MAX_BYTES)) {
				dts.push((i, d));
			}
		}
		assert_eq!(
			dts[..5],
			[(0, 894_000), (1, 897_000), (2, 900_000), (3, 903_000), (4, 906_000)]
		);
	}

	/// Decode-order PTS for a constant-frame-rate display timeline with `b` B-frames between
	/// each pair of reference frames (the common broadcast structure: references pulled ahead
	/// of the B-frames they predict). `base` keeps the timeline off zero, like a real feed's
	/// initial PTS offset.
	fn decode_order(refs: usize, b: usize, dur: u64, base: u64) -> Vec<u64> {
		let pts = |display: usize| base + display as u64 * dur;
		let span = b + 1;
		let mut out = vec![pts(0)]; // first reference (keyframe) at display 0
		for g in 1..refs {
			let reference = g * span;
			out.push(pts(reference)); // reference, decoded before its B-frames
			for j in 1..=b {
				out.push(pts(reference - span + j)); // the B-frames between the two references
			}
		}
		out
	}

	/// How an encoder times `pts`: the n-th frame decodes at the n-th presentation time, a
	/// fixed `delay` early. Returns the DTS and the catalog `jitter` a publisher would declare.
	fn source_dts(pts: &[u64], delay: u64) -> (Vec<u64>, u64) {
		let mut slots = pts.to_vec();
		slots.sort();
		let dts: Vec<u64> = slots.iter().map(|slot| slot - delay).collect();
		let jitter = pts.iter().zip(&dts).map(|(p, d)| p - d).max().unwrap();
		(dts, jitter)
	}

	#[test]
	fn dts_is_monotonic_across_reorder() {
		// 25 fps, 10 s offset. Even with nothing declared, the decode timeline is strictly
		// increasing (the `+igndts` fix), and past the first reordered frames it stays at or
		// before the PTS. The clock runs in continuous ticks, so it keeps climbing as the source
		// crosses the 33-bit wire boundary (~26.5 h): the wrap is applied only at emission.
		let wrap = 1u64 << 33;
		for (b, start) in [
			(1, 10_000_000),
			(3, 10_000_000),
			(5, 10_000_000),
			(3, wrap - 20 * 3_600),
		] {
			let pts = decode_order(40, b, 3_600, start);
			assert_eq!(
				pts.iter().any(|&p| p >= wrap),
				start > wrap / 2,
				"b={b}: crosses the wrap"
			);
			assert!(pts.windows(2).any(|w| w[1] < w[0]), "b={b}: stream must reorder PTS");
			let dts = run_clock(&pts, 0, 0);
			for (i, win) in dts.windows(2).enumerate() {
				assert!(win[1] > win[0], "b={b}: DTS not strictly increasing at {i}: {win:?}");
			}
			let settled = 2 * (b + 1);
			for (i, (&d, &p)) in dts.iter().zip(pts.iter()).enumerate().skip(settled) {
				assert!(d <= i128::from(p), "b={b}: DTS {d} after PTS {p} at {i}");
			}
		}
	}

	#[test]
	fn dts_without_reorder_is_the_pts() {
		let pts: Vec<u64> = (0..40).map(|i| 10_000_000 + i * 3_600).collect();
		assert_eq!(
			run_clock(&pts, 0, 0),
			pts.into_iter().map(i128::from).collect::<Vec<_>>()
		);
	}

	/// Given the catalog `jitter` and the SPS's reorder depth, a reordered stream decodes
	/// exactly as its encoder timed it, a frame period apart.
	#[test]
	fn reordered_dts_is_the_encoders() {
		let dur = 3_600;
		for b in [1, 2, 3] {
			let pts = decode_order(40, b, dur, 10_000_000);
			let (source, jitter) = source_dts(&pts, dur);
			assert_eq!(
				run_clock(&pts, jitter, dur),
				source.into_iter().map(i128::from).collect::<Vec<_>>(),
				"b={b}"
			);
		}
	}

	/// A field-coded passage decodes a field apart and a frame-coded one a frame apart: the
	/// reorder delay is a time, so a switch between them does not squeeze the timeline.
	#[test]
	fn a_switch_to_field_coding_keeps_the_encoders_spacing() {
		let frame = 3_600;
		let mut pts = decode_order(10, 2, frame, 10_000_000);
		// Then each picture is two fields, a reference pair ahead of the B pairs it predicts.
		let start = pts.iter().max().unwrap() + frame;
		for g in 0..10u64 {
			let reference = start + (g * 3 + 2) * frame;
			let pair = |at: u64| [at, at + frame / 2];
			pts.extend(pair(reference));
			pts.extend(pair(reference - 2 * frame));
			pts.extend(pair(reference - frame));
		}
		let (source, jitter) = source_dts(&pts, frame);
		assert_eq!(
			run_clock(&pts, jitter, frame),
			source.into_iter().map(i128::from).collect::<Vec<_>>()
		);
	}

	/// An open GOP's leading pictures, read after the keyframe they precede in presentation,
	/// decode a slot apart rather than one tick behind it.
	#[test]
	fn leading_pictures_decode_a_slot_apart() {
		let frame = 3_600;
		let base = 10_000_000;
		// The keyframe is presented after three leading B-frames.
		let mut pts = vec![base + 3 * frame, base, base + frame, base + 2 * frame];
		pts.extend(decode_order(10, 2, frame, base + 3 * frame).into_iter().skip(1));
		let (source, jitter) = source_dts(&pts, frame);
		let dts = run_clock(&pts, jitter, frame);
		assert_eq!(dts, source.into_iter().map(i128::from).collect::<Vec<_>>());
		for (i, win) in dts.windows(2).enumerate() {
			assert!(
				win[1] - win[0] >= i128::from(frame),
				"DTS less than a frame apart at {i}: {dts:?}"
			);
		}
	}

	#[test]
	fn dts_is_join_independent_at_a_peak() {
		// An exporter that has been running and one that just joined author the same decode
		// timeline from any frame whose PTS leads everything decoded before it. A keyframe is
		// exactly that (export only ever tunes in on one).
		for b in [1, 3, 5] {
			let pts = decode_order(40, b, 3_600, 10_000_000);
			let (_, jitter) = source_dts(&pts, 3_600);
			let running = run_clock(&pts, jitter, 3_600);

			let mut peaks = 0;
			for k in 1..pts.len() {
				if pts[..k].iter().any(|&p| p >= pts[k]) {
					continue;
				}
				peaks += 1;
				let fresh = run_clock(&pts[k..], jitter, 3_600);
				assert_eq!(
					&running[k..],
					&fresh[..],
					"b={b}: joining at {k} authored a different clock"
				);
			}
			assert!(peaks > 10, "b={b}: fixture must have peaks to join at, got {peaks}");
		}
	}

	/// Each H.264 profile scales its level's default BitRate by its cpbBrNalFactor (Table A-2),
	/// while Rbx and the default EB stay at 1200 (H.222.0 2.14.3.1): level 4 is 20 Mb/s and
	/// 25 Mb of CPB.
	#[test]
	fn h264_t_std_limits_scale_by_profile() {
		for (profile, nal) in [
			(66, 1_200),
			(77, 1_200),
			(100, 1_500),
			(110, 3_600),
			(122, 4_800),
			(244, 4_800),
			(44, 4_800),
		] {
			let config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
				profile,
				constraints: 0,
				level: 40,
				in_band: true,
			});
			let level = super::video_level(&config, "video");
			assert_eq!(
				(level.leak, level.bit_rate, level.cpb, level.factor),
				(1_200 * 20_000, nal * 20_000, 1_200 * 25_000, (1_200, 1_000)),
				"profile {profile}"
			);
		}
	}

	/// Each H.265 profile scales its level's MaxBR and MaxCPB by its CpbVclFactor and
	/// CpbNalFactor (Table A.9), range extensions profiles by the format their general
	/// constraint flags cap them at, and the intra ones their BitRate by HbrFactor (A.4.2):
	/// level 4.1 Main tier is 20 Mb/s and 20 Mb of CPB at Main's. Rx is BitRate times the
	/// exact NAL/VCL ratio.
	#[test]
	fn h265_t_std_limits_scale_by_profile() {
		// (profile_idc, first two general constraint flag bytes as Table A.2 sets them for the
		// profile, CpbVclFactor, CpbNalFactor, HbrFactor).
		let cases = [
			(1, [0x90, 0x00], 1_000, 1_100, 1),
			(2, [0x90, 0x00], 1_000, 1_100, 1),
			// Main 12: 4:2:0 at 12 bits.
			(4, [0x99, 0x80], 1_500, 1_650, 1),
			// Main 4:2:2 10 and 12.
			(4, [0x9d, 0x00], 1_667, 1_833, 1),
			(4, [0x99, 0x00], 2_000, 2_200, 1),
			// Main 4:4:4, 4:4:4 10 and 4:4:4 12.
			(4, [0x9e, 0x00], 2_000, 2_200, 1),
			(4, [0x9c, 0x00], 2_500, 2_750, 1),
			(4, [0x98, 0x00], 3_000, 3_300, 1),
			// Main 4:4:4 Intra and 4:4:4 16 Intra, at the high bit rate unless the lower bit rate
			// constraint flag is set.
			(4, [0x9e, 0x20], 2_000, 2_200, 2),
			(4, [0x90, 0x20], 4_000, 4_400, 2),
			(4, [0x90, 0x28], 4_000, 4_400, 1),
			// Main Intra: 4:2:0 at 8 bits.
			(4, [0x9f, 0xa0], 1_000, 1_100, 2),
			// Monochrome, 10, 12 and 16.
			(4, [0x9f, 0xc0], 667, 733, 1),
			(4, [0x9d, 0xc0], 833, 917, 1),
			(4, [0x99, 0xc0], 1_000, 1_100, 1),
			(4, [0x91, 0xc0], 1_333, 1_467, 1),
			// Color with no depth cap and no intra flag is no profile, so Main's: a catalog that
			// drops the flags, or keeps only the source flags.
			(4, [0x00, 0x00], 1_000, 1_100, 1),
			(4, [0x90, 0x00], 1_000, 1_100, 1),
		];
		for (profile_idc, [first, second], vcl, nal, hbr) in cases {
			let config = hang::catalog::VideoConfig::new(hang::catalog::H265 {
				in_band: false,
				profile_space: 0,
				profile_idc,
				profile_compatibility_flags: [0; 4],
				tier: hang::catalog::Tier::Main,
				level_idc: 123,
				constraint_flags: [first, second, 0, 0, 0, 0],
			});
			let level = super::video_level(&config, "video");
			assert_eq!(
				(level.leak, level.bit_rate, level.cpb, level.factor),
				(nal * 20_000, hbr * vcl * 20_000, nal * 20_000, (nal, vcl)),
				"profile {profile_idc} flags {first:#04x} {second:#04x}"
			);
		}
	}

	/// A keyframe presented before the tables last muxed keeps their slot: the frame after it,
	/// back in that slot, repeats no tables.
	#[test]
	fn an_earlier_keyframe_keeps_the_psi_slot_served() {
		let mut last = None;
		for at in [0, 520, 480] {
			served(&mut last, ms(at));
		}
		assert_eq!(last.map(|last| last.as_millis().unwrap()), Some(520));
		assert!(!due(ms(500), last, PSI_INTERVAL));
		assert!(due(ms(1_000), last, PSI_INTERVAL));
	}

	#[test]
	fn due_crosses_an_absolute_slot() {
		assert!(due(ms(1_000), None, PSI_INTERVAL));
		assert!(!due(ms(1_250), Some(ms(1_000)), PSI_INTERVAL));
		assert!(due(ms(1_500), Some(ms(1_000)), PSI_INTERVAL));

		// A backwards timestamp is a slot already served, not a new one. Emitting there would
		// fire on every B-frame that steps back across a boundary (see `due_ignores_reorder`).
		assert!(!due(ms(750), Some(ms(1_000)), PSI_INTERVAL));

		// The slot grid honors whatever interval it is given, not just the PSI's own.
		let coarse = Duration::from_millis(2_000);
		assert!(!due(ms(1_500), Some(ms(1_000)), coarse));
		assert!(due(ms(3_000), Some(ms(1_000)), coarse));

		// Two exporters that emitted at different points within one slot agree on every later
		// frame, so the emission points belong to the broadcast rather than to whoever started when.
		for last in [1_000, 1_100, 1_499] {
			assert!(!due(ms(1_499), Some(ms(last)), PSI_INTERVAL), "last={last}");
			assert!(due(ms(1_500), Some(ms(last)), PSI_INTERVAL), "last={last}");
		}

		// A zero interval is a table on every frame, even two sharing a timestamp; slot arithmetic
		// would divide by zero there.
		let stamps: Vec<Timestamp> = [0, 0, 40, 40, 80].iter().map(|&t| ms(t)).collect();
		assert_eq!(run_cadence(&stamps, Duration::ZERO), stamps.len());

		// Any other interval keeps a non-zero slot divisor, even below a microsecond.
		let tiny = Duration::from_nanos(500);
		assert!(due(ms(1), Some(ms(0)), tiny));
		assert!(!due(ms(0), Some(ms(0)), tiny));
	}

	#[test]
	fn si_due_floors_repeats_from_the_last_emission() {
		// Never emitted: always due, so a fresh exporter leads with the tables.
		assert!(si_due(ms(1_000), None, PSI_INTERVAL));

		// The interval is measured from the entry's own last emission, not an absolute
		// grid: an emission at 1.4s holds the next repeat to 3.4s, where the grid
		// would have re-sent at 2s.
		let interval = Duration::from_millis(2_000);
		assert!(!si_due(ms(2_000), Some(ms(1_400)), interval));
		assert!(!si_due(ms(3_399), Some(ms(1_400)), interval));
		assert!(si_due(ms(3_400), Some(ms(1_400)), interval));

		// A reordered (B-frame) timestamp behind the last emission is not elapsed time.
		assert!(!si_due(ms(1_000), Some(ms(1_400)), interval));
		// A zero interval means every frame, even one sharing the last timestamp.
		assert!(si_due(ms(1_400), Some(ms(1_400)), Duration::ZERO));
	}

	/// Drive a run of timestamps through the slot cadence, advancing the stored emission
	/// only when one fires, and return how many tables it emitted. PSI additionally emits
	/// (and re-anchors) at every video keyframe; SI repeats use the same grid.
	fn run_cadence(stamps: &[Timestamp], interval: Duration) -> usize {
		let mut last = None;
		let mut emissions = 0;
		for &ts in stamps {
			if due(ts, last, interval) {
				emissions += 1;
				last = Some(ts);
			}
		}
		emissions
	}

	#[test]
	fn due_ignores_reorder() {
		// Video is emitted in decode order, so a B-frame stream steps its PTS backwards
		// constantly (measured at 39% of frames on real contribution content). The cadence has
		// to follow the slots the stream has *reached*, not fire on every crossing of one, or
		// each oscillation across a boundary re-sends the tables both ways.
		let ticks = decode_order(40, 3, 3_600, 10_000_000);
		let stamps: Vec<Timestamp> = ticks
			.iter()
			.map(|&t| Timestamp::from_micros(t * 1_000_000 / 90_000).unwrap())
			.collect();
		assert!(stamps.windows(2).any(|w| w[1] < w[0]), "fixture must reorder its PTS");

		// One table per slot the stream covers, however often the reorder revisits a boundary.
		let first = slot(stamps[0], PSI_INTERVAL);
		let last = slot(
			stamps.iter().copied().reduce(crate::container::later).unwrap(),
			PSI_INTERVAL,
		);
		assert_eq!(run_cadence(&stamps, PSI_INTERVAL), (last - first + 1) as usize);
	}

	#[test]
	fn section_validation() {
		// section_length 27 (0x1b) -> 30 bytes total.
		let mut ok = vec![0xfc, 0x30, 0x1b];
		ok.resize(30, 0x00);
		assert!(is_complete_section(&ok));
		// minimal: section_length 0 -> exactly the 3-byte header.
		assert!(is_complete_section(&[0xfc, 0x00, 0x00]));
		// any table_id is accepted (verbatim carriage isn't SCTE-specific).
		assert!(is_complete_section(&[0x00, 0x00, 0x00]));

		// shorter than the 3-byte header.
		assert!(!is_complete_section(&[0xfc, 0x00]));
		// declared section_length (27) does not match the actual length (3).
		assert!(!is_complete_section(&[0xfc, 0x30, 0x1b]));
	}

	#[tokio::test(start_paused = true)]
	async fn rewind_reports_only_the_pid_whose_tail_was_discarded() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let _catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let source = crate::source::announced(&broadcast.consume()).await;
		let mut export = super::super::export_test::open_export(source, Duration::ZERO)
			.await
			.unwrap();
		for section in [false, true] {
			let mut packets = Vec::new();
			if section {
				super::section_packets(&mut packets, 0x120, &[0; 1200], false).unwrap();
			} else {
				super::whole_pes_packets(&mut packets, 0x120, &[0; 1200], false).unwrap();
			}
			let schedule = &mut export.program.schedule;
			schedule.set_clock(0x100);
			schedule.set_rate(Some(3 * super::schedule::PACKET));
			schedule.set_ended(true);
			schedule
				.push(
					0x120,
					super::schedule::Timing { by: 0, decode: 0 },
					packets.clone(),
					false,
				)
				.unwrap();
			let mut first = schedule.next(None).unwrap().unwrap().packets;
			assert!(!first.is_empty() && first.len() < packets.len());
			export.number(&mut first);
			let last = first.as_chunks::<188>().0.last().unwrap()[3] & 0xf;
			export.program.counters.insert(0x121, 7);
			export.rewind();
			export.number(&mut packets);
			assert_eq!(packets[3] & 0xf, (last + 2) & 0xf);
			assert_eq!(export.program.counters[&0x121], 7);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn a_failed_pending_track_lookup_preserves_both_programs() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let _catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let source = crate::source::announced(&broadcast.consume()).await;
		let mut export = super::super::export_test::open_export(source.clone(), Duration::ZERO)
			.await
			.unwrap();
		let next = export.replacement(source.clone(), source.catalog::<()>(Default::default()).await.unwrap());
		let old_id = export.program.id;
		let next_id = next.id;
		let key = super::TrackKey::new(next_id, &super::Names::default().intern("withdrawn"));
		export.pending = Some(Box::new(next));
		export.jitter.start([key.clone()], [key.clone()]);
		let now = kio::clock::now();
		export
			.jitter
			.push(
				key,
				super::Arrival {
					arrived: now,
					read: now,
					deadline_floor: None,
					decode: Timestamp::ZERO.try_into().unwrap(),
					restart: 0,
					sync: true,
					leading: false,
					bytes: 0,
					delivered: Default::default(),
					item: super::Queued {
						frame: super::Frame {
							timestamp: Timestamp::ZERO,
							decode: None,
							duration: None,
							payload: Default::default(),
							keyframe: true,
						},
						key: Timestamp::ZERO,
						decode: Timestamp::ZERO,
						dts: None,
						record: None,
						pes: None,
						bill: Default::default(),
						held: super::schedule::Budget::default().hold(0),
					},
				},
			)
			.unwrap();
		assert!(matches!(
			export.poll_frame(&kio::Waiter::noop()),
			std::task::Poll::Ready(Err(_))
		));
		assert_eq!(export.program.id, old_id);
		assert_eq!(export.pending.as_ref().unwrap().id, next_id);
	}

	#[test]
	fn bounded_pes_length_includes_the_optional_header() {
		for stream_id in [None, Some(0xbd)] {
			let unit = PesUnit {
				pid: 0x101,
				is_video: false,
				keyframe: false,
				timestamp: Timestamp::ZERO,
				dts: None,
				stream_id,
			};
			let limit = usize::from(u16::MAX) - PES_OPTIONAL_LEN;
			let mut out = Vec::new();
			pes_packets(&mut out, &unit, &vec![0; limit], false).unwrap();
			out.clear();
			assert!(pes_packets(&mut out, &unit, &vec![0; limit + 1], false).is_err());
			assert!(out.is_empty());
		}
	}

	/// A PES of `stream_id` with an optional header of `flags` and `fields`, its length right.
	fn pes(stream_id: u8, flags: u8, fields: &[u8], payload: &[u8]) -> Vec<u8> {
		let mut pes = vec![0, 0, 1, stream_id];
		pes.extend_from_slice(&((3 + fields.len() + payload.len()) as u16).to_be_bytes());
		pes.extend_from_slice(&[0x84, flags, fields.len() as u8]);
		pes.extend_from_slice(fields);
		pes.extend_from_slice(payload);
		pes
	}

	#[test]
	fn pes_packet_validation() {
		// A PTS of 0x1_2345_6789 behind the '0010' prefix, read back as written.
		let pts = [0x29, 0x8d, 0x15, 0xcf, 0x13];
		let parsed = PesPacket::parse(&pes(0xbd, 0x80, &pts, b"data"), 0x06).unwrap();
		assert_eq!(parsed.pts, Some(0x1_2345_6789));
		assert_eq!(parsed.payload, 14);
		assert_eq!(
			PesPacket::parse(&pes(0xbd, 0x00, &[], b"data"), 0x06).unwrap().pts,
			None
		);
		// private_stream_2 and padding carry no optional header.
		let bare = [0, 0, 1, 0xbf, 0, 2, 0xaa, 0xbb];
		assert_eq!(PesPacket::parse(&bare, 0x06).unwrap().payload, 6);

		// No start code, a length that disagrees, or a header that runs past the packet.
		assert!(PesPacket::parse(&[0, 0, 2, 0xbd, 0, 0], 0x06).is_err());
		let mut long = pes(0xbd, 0x00, &[], b"data");
		long.push(0);
		assert!(PesPacket::parse(&long, 0x06).is_err());
		let mut truncated = pes(0xbd, 0x00, &[], &[]);
		truncated[8] = 4;
		assert!(PesPacket::parse(&truncated, 0x06).is_err());
		// The marker bits, the forbidden PTS_DTS_flags, and fields past the header length.
		let mut marker = pes(0xbd, 0x00, &[], b"data");
		marker[6] = 0x44;
		assert!(PesPacket::parse(&marker, 0x06).is_err());
		assert!(PesPacket::parse(&pes(0xbd, 0x40, &pts, b""), 0x06).is_err());
		assert!(PesPacket::parse(&pes(0xbd, 0xc0, &pts, b""), 0x06).is_err());
		assert!(PesPacket::parse(&pes(0xbd, 0x01, &[0x80, 0, 0], b""), 0x06).is_err());
		// A clock field with the wrong prefix, or a marker bit cleared, PTS and DTS alike.
		let mut prefix = pts;
		prefix[0] = 0x39;
		assert!(PesPacket::parse(&pes(0xbd, 0x80, &prefix, b""), 0x06).is_err());
		let mut marker = pts;
		marker[2] &= !1;
		assert!(PesPacket::parse(&pes(0xbd, 0x80, &marker, b""), 0x06).is_err());
		let mut both = [pts, pts].concat();
		both[0] = 0x39;
		both[5] = 0x19;
		assert!(PesPacket::parse(&pes(0xbd, 0xc0, &both, b""), 0x06).is_ok());
		both[9] &= !1;
		assert!(PesPacket::parse(&pes(0xbd, 0xc0, &both, b""), 0x06).is_err());

		// Only video may leave the length unbounded: its stream IDs, or 0xFD under a video type.
		let unbounded = |stream_id: u8| {
			let mut pes = pes(stream_id, 0x00, &[], b"picture");
			pes[4..6].fill(0);
			pes
		};
		assert!(PesPacket::parse(&unbounded(0xe0), 0x06).is_ok());
		assert!(PesPacket::parse(&unbounded(0xfd), 0xea).is_ok());
		assert!(PesPacket::parse(&unbounded(0xfd), 0x06).is_err());
		assert!(PesPacket::parse(&unbounded(0xbd), 0x06).is_err());
	}

	#[test]
	fn placed_pts_unwraps_near_its_placement() {
		// A PTS just past the 33-bit wrap belongs after a placement just before it.
		let at = Timestamp::from_micros(((1u64 << 33) - 900) * 1_000_000 / 90_000).unwrap();
		let at = super::to_ticks(at).unwrap();
		assert_eq!(unwrap_pts(900, at), (1u128 << 33) + 900);
		// A PTS a little ahead, and one a little behind, stay where they are.
		let at = super::to_ticks(ms(10_000)).unwrap();
		assert_eq!(unwrap_pts(90 * 10_100, at), 90 * 10_100);
		assert_eq!(unwrap_pts(90 * 9_900, at), 90 * 9_900);
	}

	#[test]
	fn dolby_removals_count_on_from_the_pts() {
		// 32 kb/s 48 kHz sync frames: 128 bytes, 32 ms each.
		let mut sync = vec![0x0b, 0x77, 0x00, 0x00, 0x00, 0x40, 0x40];
		sync.resize(128, 0);
		let mut payload = vec![0xee; 10];
		payload.extend(sync.repeat(2));
		payload.extend_from_slice(&sync[..50]);
		let removals = dolby_removals(Dolby::Ac3, &payload, 1_000_000_000);
		// The tail of an earlier frame goes with the first, and the cut frame keeps its time.
		assert_eq!(
			removals,
			vec![(1_000_000_000, 138), (1_032_000_000, 128), (1_064_000_000, 50)]
		);
		assert!(
			dolby_removals(Dolby::Ac3, &[0xee; 20], 0).is_empty(),
			"no sync frame begins"
		);
	}

	/// E-AC-3 substreams leave with their access unit, so a PES's units leave a 32 ms interval
	/// apart whatever substreams each carries.
	#[test]
	fn dolby_removals_keep_eac3_substreams_with_their_unit() {
		let (independent, dependent) = (eac3(0x00, 0x3f), eac3(0x40, 0x3f));
		let payload = [
			&dependent[..],
			&independent,
			&dependent,
			&independent,
			&dependent[..100],
		]
		.concat();
		let removals = dolby_removals(Dolby::Eac3, &payload, 1_000_000_000);
		// The substream ending an earlier unit goes with the first, the cut one with the last.
		assert_eq!(removals, vec![(1_000_000_000, 1_536), (1_032_000_000, 612)]);
	}
}

#[cfg(test)]
mod test;
