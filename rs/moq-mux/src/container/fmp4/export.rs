use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::task::{Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig, Catalog, Container, VideoConfig};
use mp4_atom::DecodeMaybe;

use crate::Result;
use crate::catalog::schedule::{Schedule, Update};
use crate::catalog::{MAX_RENDITIONS, Stream};
use crate::container::Frame;
use crate::container::auto::MARGIN;
use crate::container::consumer::Event;
use crate::container::declared::{self, DeclaredClock};
use crate::container::export::Delay;
use crate::container::fmp4::Error;
use crate::container::name::{self, Names};
use crate::container::rotation::Rotation;
use crate::container::source::check_record;
use crate::container::{ExportSource, Resume};
use moq_net::Timestamp;

/// How long, on the local clock from the first frame read, the init segment may wait for
/// every track's codec configuration before the export fails.
///
/// The init segment declares every track, so it waits until each one can be described.
/// An Annex-B H.264 or H.265 source whose catalog codec string and dimensions determine
/// the sample entry is described immediately. High AVC profiles whose chroma or bit depth
/// the string does not carry, HEVC beyond Main and Main Still Picture, and a catalog that
/// leaves out dimensions still wait for the first keyframe's parameter sets. The other
/// tracks keep reading meanwhile, so they don't fall behind the subscription's max delay,
/// and their fragments are written right after the init, each up to [`INIT_SHARE`]. The
/// local clock times the wait because the publisher's timestamps may never advance.
const INIT_WAIT: Duration = Duration::from_secs(30);

/// The bytes of media a track may hold while the init segment waits: what its consumer may
/// buffer ahead of the reader. A track past it stops reading, leaving its backlog to the
/// transport, which the subscription's max delay bounds.
const INIT_SHARE: usize = crate::container::consumer::DEFAULT_MAX_BUFFER;

/// Subscribe to a moq broadcast and produce a single fMP4 / CMAF byte stream.
///
/// Built from a [`Source`](crate::Source), `Export` subscribes to the hang catalog,
/// (un)subscribes per-rendition tracks as the catalog changes, decodes both Legacy and
/// CMAF tracks via a per-track source, and re-encodes everything as a merged init
/// segment + moof+mdat fragments, each track in presentation-timestamp order (see
/// [`poll_next`](Self::poll_next) for how far that holds across tracks). This is what an fMP4
/// player (e.g. ffplay, MSE) expects.
///
/// Use [`poll_next`](Self::poll_next) to pull byte chunks: the first call returns the merged
/// init segment (ftyp + multi-track moov), subsequent calls return moof+mdat
/// fragments. By default a fragment is a group, emitted when the group closes. A video
/// keyframe also rolls the fragment within a group; audio follows publisher cuts. [`with_fragment_duration`](Self::with_fragment_duration) caps the
/// fragment duration on top of that, for downstream consumers that throttle by
/// fragment rate. Returns `None` when the broadcast ends.
///
/// The init segment declares every enabled rendition in the catalog once each can be
/// described, and fragments cut while it waits are written right after it. Each track holds
/// at most its consumer's max buffer meanwhile, and the export fails with
/// [`TrackUndescribed`](Error::TrackUndescribed) once the init has waited 30 s on the local
/// clock after the first audio or video frame. Annex-B H.264 and H.265 whose catalog codec
/// string and dimensions determine the sample entry are described at the first catalog,
/// as avc3 or hev1 with parameter sets in
/// the samples. From then on the track set is fixed: a rendition that leaves the catalog, as
/// a disabled one (`enabled: false`) does, is unsubscribed and idles. On its return it is resubscribed after
/// the last group read, under the track it was declared as, when its sample entry is
/// unchanged. That comparison covers the catalog-derived record, so an Annex-B encoder that
/// restarts with a new parameter set can return. A rendition the catalog moves to another
/// track (a new `track` or `broadcast`) continues under its declared track the same way, from
/// the new track's first sync sample past what was read. A new rendition, a changed sample
/// entry, or a return that replays media already written fails the export.
///
/// WebVTT, UTF-8 and transcript renditions become WebVTT tracks. Each settled interval
/// is one fragment, with one cue box per active cue or an empty sample in a gap.
/// TTML is omitted to preserve styling. An undeclared late caption is ignored.
/// A cue spanning more than 256 intervals is dropped from later samples to bound repeated output.
/// A live text-only listing waits for its first sample or a media track before
/// fixing the track set. A silent or unannounced rendition does not set the caption
/// origin. If it later starts earlier, captions already trimmed cannot be recovered.
///
/// With [`Delay::Unbounded`] ([`with_delay`](Self::with_delay)) the export writes a recording: each track
/// for as long as the catalog listed it, given a catalog stream that replays its history, such as
/// [`Source::catalog_history`](crate::Source::catalog_history). A catalog update applies once the
/// tracks it changes reach its timestamp, audio cutting there and video at the first keyframe from
/// there on. The init segment then declares every track that history adds, whose media starts
/// where the catalog listed it, and a rendition of another name continues the track of one that
/// left where its sample entry matches. Only a track added after the init went out fails.
///
/// A rendition whose track fails ends alone while another track still reads, and a new
/// rendition of its medium continues it the same way, under its declared track: a publisher
/// that loses a source, such as a microphone, lists a replacement under a new name. A new
/// rendition that joins while a track of its medium still reads waits to continue that one
/// should it fail, and fails the export once no track of its medium could.
///
/// [`poll_next_chunk`](Self::poll_next_chunk) returns the same bytes as a [`Chunk`], which
/// separates the init segment from a [`Fragment`] carrying whether it begins at a
/// sync sample and how long it lasts. A segmenting consumer (e.g. an HLS/LL-HLS
/// packager) needs that to map fragments onto segments and parts; narrow the catalog
/// to a single rendition with [`Stream::select`](crate::catalog::Stream::select) so the
/// fragments belong to one track.
pub struct Export<S: Stream> {
	source: crate::Source,
	catalog: Schedule<S, Listing>,
	scan: Scan,
	/// How each track is read; see [`Self::with_delay`].
	delay: crate::container::Delay,
	/// The catalog sizes [`Self::delay`] until the init segment goes out.
	auto: bool,
	fragment_duration: Option<Duration>,

	names: Names,
	/// Caption origin once the initial media subscriptions have settled.
	media_start: Option<Duration>,
	/// Stop time retained until decoder-held captions have been finalized.
	stop_until: Option<Duration>,

	/// The tracks being read, by rendition name. Before the init a rendition that leaves the
	/// catalog is dropped; after it, the track moves to `departed` once written out.
	tracks: HashMap<Name, Fmp4Track>,

	/// Renditions that left the catalog after the init, kept out of the polled set so one
	/// returning reuses its track. A late rendition that wrote nothing is dropped instead,
	/// so a publisher cycling names holds only what it recorded.
	departed: HashMap<Name, Fmp4Track>,

	/// Renditions that joined after the init while a declared track of their medium still
	/// reads: each waits to continue a declared track of its medium that fails
	/// ([`Phase::Lost`]), and fails the export once none is left that could.
	spares: HashMap<Name, Spare>,

	/// Keys of [`Self::spares`] kept in lexical order so [`Self::settle_spares`] never
	/// re-sorts or compares full rendition names during polling.
	spare_order: Vec<Name>,

	/// Failed renditions ignored while still listed, with the entry that failed: one a spare
	/// replaced, or one whose track failed before the init described it.
	retired: HashMap<Name, Rendition>,

	/// Renditions whose track held nothing to write, ignored until their entry here changes.
	unread: HashMap<Name, Rendition>,

	/// The track whose failure left nothing reading, until a catalog update yet to apply replaces or
	/// removes it.
	failed: Option<(Name, crate::Error)>,

	/// The declarations of tracks written out whole, whose rendition went on under another one.
	closed: Vec<(u32, Declaration)>,

	init: Init,

	/// Keep a rendition that joins after the init segment instead of failing, for a writer
	/// that declares it elsewhere. Its fragments carry a track id the init never declared.
	late: bool,

	/// The `tkhd.track_id` the next new rendition gets.
	next_track_id: u32,

	/// The `mfhd.sequence_number` the next fragment gets.
	///
	/// One counter for the file rather than one per track: ISO/IEC 14496-12 section
	/// 8.8.5 wants the number to increase from one movie fragment to the next, and a
	/// per-track counter written into a multi-track file steps backwards on every other
	/// fragment. Each track's own numbers still ascend within the shared sequence, which
	/// is what CMAF asks for.
	sequence_number: u32,

	/// The samples each track has handed to the caller, holding interned names so fragment
	/// emission never allocates a [`String`]; [`Self::stats`] materializes them on demand.
	stats: BTreeMap<u32, TrackStats>,
}

/// Internal per-track counters; [`Export::stats`] materializes [`super::stats::Track`] on demand.
#[derive(Default)]
struct TrackStats {
	rendition: Name,
	samples: u64,
}

/// How far the export is through the history the init segment declares, without a max delay.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
	/// Reading the updates published so far.
	Catalog,
	/// Describing the tracks they add.
	Tracks,
	/// Settled, or not read: the export has a max delay, or declares late tracks elsewhere.
	Done,
}

/// The renditions of one catalog snapshot an export can read.
struct Listing {
	/// Each named once, video first.
	renditions: Vec<(Name, Rendition)>,
	/// The tracks the init declares for renditions this snapshot adds or changes.
	prepared: HashMap<Name, Prepared>,
	/// Renditions of this snapshot whose tracks held nothing to declare them by, so none is read.
	unread: HashSet<Name>,
	/// The track id each new rendition of this snapshot is written under.
	continues: HashMap<Name, u32>,
	/// Whether [`Export::prepare`] took it in.
	scanned: bool,
}

impl Listing {
	fn new(source: &crate::Source, names: &mut Names, mut catalog: Catalog) -> Self {
		// A rendition we can't parse is ignored rather than failing the whole export. (An
		// escaping `broadcast` reference is already gone: the catalog stream drops those.)
		catalog
			.video
			.renditions
			.retain(|name, config| crate::catalog::hang::supported(name, &config.container));
		catalog
			.audio
			.renditions
			.retain(|name, config| crate::catalog::hang::supported(name, &config.container));
		catalog.text.renditions.retain(|name, config| {
			super::wvtt::supports(&config.format) && crate::catalog::hang::supported_text(name, &config.container)
		});
		source.retain_selectable(&mut catalog);

		let rotation = Rotation::from_catalog(&catalog.video);
		// A name used by both a video and an audio rendition is the video one.
		let video = catalog.video.renditions;
		let audio = catalog.audio.renditions.into_iter();
		let audio: Vec<_> = audio.filter(|(name, _)| !video.contains_key(name)).collect();
		let mut renditions = Vec::with_capacity(video.len() + audio.len());
		for (name, config) in video {
			renditions.push((
				Name {
					name: names.intern(&name),
					text: false,
				},
				Rendition::Video(config, rotation),
			));
		}
		for (name, config) in audio {
			renditions.push((
				Name {
					name: names.intern(&name),
					text: false,
				},
				Rendition::Audio(config),
			));
		}
		for (name, config) in catalog.text.renditions {
			renditions.push((
				Name {
					name: names.intern(&name),
					text: true,
				},
				Rendition::Text(config),
			));
		}
		Self {
			renditions,
			prepared: HashMap::new(),
			unread: HashSet::new(),
			continues: HashMap::new(),
			scanned: false,
		}
	}

	fn get(&self, name: &Name) -> Option<&Rendition> {
		self.renditions
			.iter()
			.find(|(listed, _)| listed == name)
			.map(|(_, config)| config)
	}

	fn keeps(&self, name: &Name, track: &Fmp4Track) -> bool {
		self.get(name) == Some(&track.config) && !self.prepared.contains_key(name)
	}

	/// Fold `next` into this one when only hints differ.
	fn merge(&mut self, next: Listing) -> Option<Listing> {
		let same = self.renditions.len() == next.renditions.len()
			&& (self.renditions.iter().zip(&next.renditions))
				.all(|((name, old), (next, new))| name == next && old.agrees(new));
		if !same {
			return Some(next);
		}
		self.renditions = next.renditions;
		None
	}
}

/// A track declared ahead of the snapshot that lists it.
struct Prepared {
	track: Fmp4Track,
	/// When a later snapshot changes or removes its rendition.
	until: Option<Duration>,
	/// A keyframe was read, so the track holds media to write.
	keyed: bool,
}

impl Prepared {
	/// Read the track until it can be described: `None` when its listing passes, or its track ends,
	/// with nothing to write. One whose keyframe didn't say how fails, as in the first snapshot.
	fn poll_describe(&mut self, name: &str, waiter: &kio::Waiter) -> Poll<Result<Option<()>>> {
		let nothing = |keyed: bool| match keyed {
			true => Err(Error::TrackUndescribed(vec![name.to_string()]).into()),
			false => Ok(None),
		};
		while self.track.declaration.is_none() {
			let Phase::Reading(Subscription { source, .. }) = &mut self.track.phase else {
				return Poll::Ready(Ok(None));
			};
			match source.poll_until(self.until, waiter) {
				Poll::Ready(Err(_)) if source.lost() => return Poll::Ready(Ok(None)),
				Poll::Ready(Ok(None)) => return Poll::Ready(nothing(self.keyed)),
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
				Poll::Ready(Ok(Some(Event::Frame { frame, .. }))) => {
					self.keyed |= frame.keyframe;
					self.track.describe()?;
				}
				Poll::Ready(Ok(Some(_))) => {}
				Poll::Pending => {
					let passed = self
						.until
						.is_some_and(|until| source.gated(until) || source.caught_up(waiter));
					return match passed {
						true => Poll::Ready(nothing(self.keyed)),
						false => Poll::Pending,
					};
				}
			}
		}
		Poll::Ready(Ok(Some(())))
	}
}

/// A rendition waiting to continue a declared track.
struct Spare {
	config: Rendition,
	/// When the catalog listed it, which its media starts from.
	since: Option<Duration>,
	/// The track the init settled it goes on with.
	track_id: Option<u32>,
}

/// Whether the init segment went out, which fixes the track set.
enum Init {
	/// Fragments cut before the init segment, written right after it in the order they were cut,
	/// and the [`INIT_WAIT`] deadline, armed at the first audio or video frame.
	Waiting {
		queued: VecDeque<Cut>,
		deadline: Option<Box<kio::clock::Sleep>>,
	},
	/// `first_late` is the first track id the init does not declare, and `queued` the
	/// fragments cut while it waited, still to go out.
	Written { first_late: u32, queued: VecDeque<Cut> },
}

impl Init {
	fn written(&self) -> bool {
		matches!(self, Init::Written { .. })
	}

	/// Whether the init waited out [`INIT_WAIT`], arming the deadline once a frame was `read`.
	fn poll_expired(&mut self, read: bool, waiter: &kio::Waiter) -> bool {
		let Init::Waiting { deadline, .. } = self else {
			return false;
		};
		if read && deadline.is_none() {
			*deadline = Some(Box::new(kio::clock::sleep(INIT_WAIT)));
		}
		deadline
			.as_mut()
			.is_some_and(|deadline| waiter.poll_future(std::pin::Pin::new(deadline)).is_ready())
	}

	/// The init segment went out, declaring every track id below `first_late`.
	fn write(&mut self, first_late: u32) {
		if let Init::Waiting { queued, .. } = self {
			let queued = std::mem::take(queued);
			*self = Init::Written { first_late, queued };
		}
	}
}

/// A fragment cut from one track's run of samples, on its way to the caller.
struct Cut {
	/// The rendition the samples were read from.
	name: Name,
	track_id: u32,
	/// The samples the fragment carries.
	samples: u64,
	fragment: Fragment,
}

/// One emitted CMAF chunk: the init segment, then media fragments.
///
/// The two carry different metadata, so they are separate variants rather than one
/// struct with fields that are meaningless on the init. The set is closed by the
/// container format, so a `match` on it stays exhaustive.
#[derive(Clone, Debug)]
pub enum Chunk {
	/// The merged init segment (ftyp + multi-track moov), emitted once, first.
	Init(Bytes),

	/// One moof+mdat fragment.
	Fragment(Fragment),
}

impl Chunk {
	/// The encoded bytes, whichever kind of chunk this is.
	pub fn data(&self) -> &Bytes {
		match self {
			Chunk::Init(data) => data,
			Chunk::Fragment(fragment) => &fragment.data,
		}
	}

	/// Consume the chunk for its encoded bytes, dropping any metadata.
	pub fn into_data(self) -> Bytes {
		match self {
			Chunk::Init(data) => data,
			Chunk::Fragment(fragment) => fragment.data,
		}
	}

	/// The init segment's bytes, or `None` for a media fragment.
	pub fn init(self) -> Option<Bytes> {
		match self {
			Chunk::Init(data) => Some(data),
			Chunk::Fragment(_) => None,
		}
	}

	/// The media fragment, or `None` for the init segment.
	pub fn fragment(self) -> Option<Fragment> {
		match self {
			Chunk::Init(_) => None,
			Chunk::Fragment(fragment) => Some(fragment),
		}
	}
}

/// One moof+mdat fragment, with the metadata a segmenting consumer needs.
#[derive(Clone, Debug)]
pub struct Fragment {
	/// The encoded moof+mdat bytes.
	pub data: Bytes,

	/// A fragment that begins at a sync sample, so it can start a segment.
	/// Video fragments are independent only at a GOP boundary (keyframe); audio
	/// fragments are always independent.
	pub independent: bool,

	/// Presentation duration of the fragment.
	pub duration: Duration,
}

/// Captions can share their catalog name with a media rendition.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Name {
	name: name::Name,
	text: bool,
}

impl std::ops::Deref for Name {
	type Target = str;
	fn deref(&self) -> &str {
		&self.name
	}
}

impl std::fmt::Display for Name {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.name.fmt(f)
	}
}

/// A rendition's latest catalog entry.
#[derive(Clone, PartialEq)]
enum Rendition {
	/// With the rotation the catalog declares for all video, or `None` when it declares none.
	Video(VideoConfig, Option<Rotation>),
	Audio(AudioConfig),
	Text(hang::catalog::TextConfig),
}

impl Rendition {
	fn subscribe(
		&self,
		source: &crate::Source,
		name: &str,
		delay: crate::container::Delay,
	) -> Result<Option<ExportSource>> {
		match self {
			Rendition::Video(config, _) => ExportSource::for_fmp4_video(source, name, config, delay),
			Rendition::Audio(config) => ExportSource::for_audio(source, name, config, delay),
			Rendition::Text(config) => ExportSource::for_text(source, name, config, delay),
		}
	}

	/// The `(delay, jitter)` the catalog declares.
	fn declared(&self) -> (Option<Duration>, Option<Duration>) {
		match self {
			Rendition::Video(config, _) => (config.delay, config.jitter),
			Rendition::Audio(config) => (config.delay, config.jitter),
			Rendition::Text(config) => (config.delay, config.jitter),
		}
	}

	/// Whether `export` still reads the track this entry names.
	fn read_by(&self, export: &ExportSource, source: &crate::Source, name: &str) -> bool {
		match self {
			Rendition::Video(config, _) => export.reads(source, name, config),
			Rendition::Audio(config) => export.reads(source, name, config),
			Rendition::Text(config) => export.reads(source, name, config),
		}
	}

	fn same_medium(&self, other: &Self) -> bool {
		std::mem::discriminant(self) == std::mem::discriminant(other)
	}

	fn is_video(&self) -> bool {
		matches!(self, Rendition::Video(..))
	}

	/// Whether `other` differs in nothing but the hints no sample or sample entry depends on.
	fn agrees(&self, other: &Self) -> bool {
		let hintless = |rendition: &Self| {
			let mut rendition = rendition.clone();
			match &mut rendition {
				Rendition::Video(config, _) => (config.bitrate, config.jitter) = (None, None),
				Rendition::Audio(config) => (config.bitrate, config.jitter) = (None, None),
				// A fixed init keeps the original label across a relabel.
				Rendition::Text(config) => config.label = None,
			}
			rendition
		};
		self == other || hintless(self) == hintless(other)
	}

	/// Whether `other`, an entry of the same rendition, names the same track.
	fn same_track(&self, name: &str, other: &Self) -> bool {
		use hang::catalog::Reference;
		match (self, other) {
			(Rendition::Video(a, _), Rendition::Video(b, _)) => {
				a.broadcast() == b.broadcast() && a.track(name) == b.track(name)
			}
			(Rendition::Text(a), Rendition::Text(b)) => {
				a.broadcast() == b.broadcast() && a.track(name) == b.track(name)
			}
			(Rendition::Audio(a), Rendition::Audio(b)) => {
				a.broadcast() == b.broadcast() && a.track(name) == b.track(name)
			}
			_ => false,
		}
	}

	/// Turn `trak` as the catalog declares, over what a passed-through one says, which stands when
	/// the catalog declares nothing.
	fn rotate(&self, trak: &mut mp4_atom::Trak) {
		if let Rendition::Video(_, Some(rotation)) = self {
			rotation.write_matrix(&mut trak.tkhd);
		}
	}

	/// Whether frames may present out of decode order: what the catalog's `reorder` declares,
	/// else whatever the codec allows.
	fn may_reorder(&self) -> bool {
		match self {
			Rendition::Video(config, _) => match config.reorder {
				Some(depth) => depth > 0,
				None => crate::codec::video::max_reorder(config) > 0,
			},
			Rendition::Audio(_) | Rendition::Text(_) => false,
		}
	}

	/// The frame duration the catalog implies, or `None` for video without a usable framerate.
	fn default_frame(&self) -> Option<Duration> {
		match self {
			Rendition::Video(config, _) => {
				super::usable_video_framerate(config).map(|framerate| Duration::from_secs_f64(1.0 / framerate))
			}
			Rendition::Audio(config) => Some(super::audio_default_frame(config)),
			Rendition::Text(_) => None,
		}
	}
}

/// How a track is declared in the init segment.
#[derive(Clone)]
struct Declaration {
	trak: mp4_atom::Trak,
	trex: mp4_atom::Trex,
	/// The source init's ftyp, for a CMAF rendition.
	ftyp: Option<mp4_atom::Ftyp>,
	/// An Opus sample entry synthesized without the catalog's OpusHead, so its pre-skip
	/// and input sample rate are guesses a later description may correct.
	provisional: bool,
}

/// Where a track's subscription stands.
enum Phase {
	/// Reading the rendition's subscription.
	Reading(Subscription),
	/// The subscription ended while the rendition stays in the catalog.
	Ended(Subscription),
	/// The track failed while the rendition stays in the catalog. A rendition of its medium
	/// that joins later continues it, as a publisher lists a reopened source.
	Lost(Subscription),
	/// The rendition left the catalog after the init. One that returns resumes here.
	Departed(Resume),
	/// [`Export::stop`] ended the read.
	Stopped,
}

/// A track's subscription to its rendition.
struct Subscription {
	source: ExportSource,
	/// Checked against the track's declaration. Until then its frames are dropped: they
	/// come before the codec configuration they need.
	described: bool,
}

/// A run of frames that becomes one fragment.
struct Batch {
	frames: Vec<Frame>,
	/// The first frame was a keyframe, so the fragment can start an HLS segment.
	/// Meaningless for audio.
	independent: bool,
}

/// The frames a track accumulates for its next moof+mdat, flushed when the next frame
/// opens a group or on the duration cap.
#[derive(Default)]
enum Buffer {
	#[default]
	Empty,
	Open(Batch),
	/// The source group closed, so the fragment can be emitted.
	Closed(Batch),
}

impl Buffer {
	fn batch(&self) -> Option<&Batch> {
		match self {
			Buffer::Empty => None,
			Buffer::Open(batch) | Buffer::Closed(batch) => Some(batch),
		}
	}

	fn is_empty(&self) -> bool {
		self.batch().is_none()
	}

	fn is_closed(&self) -> bool {
		matches!(self, Buffer::Closed(_))
	}

	fn first(&self) -> Option<&Frame> {
		self.batch()?.frames.first()
	}

	fn last(&self) -> Option<&Frame> {
		self.batch()?.frames.last()
	}

	fn last_mut(&mut self) -> Option<&mut Frame> {
		match self {
			Buffer::Empty => None,
			Buffer::Open(batch) | Buffer::Closed(batch) => batch.frames.last_mut(),
		}
	}

	/// Append to the open run, or open one with `frame`.
	fn push(&mut self, frame: Frame) {
		match self {
			Buffer::Open(batch) => batch.frames.push(frame),
			_ => {
				*self = Buffer::Open(Batch {
					independent: frame.keyframe,
					frames: vec![frame],
				})
			}
		}
	}

	/// Append a finalized sample to an existing batch without reopening a closed fragment.
	fn append(&mut self, frame: Frame) {
		match self {
			Buffer::Open(batch) | Buffer::Closed(batch) => batch.frames.push(frame),
			Buffer::Empty => self.push(frame),
		}
	}

	/// End the open run, so its fragment can go out.
	fn close(&mut self) {
		*self = match std::mem::take(self) {
			Buffer::Open(batch) => Buffer::Closed(batch),
			buffer => buffer,
		};
	}

	fn take(&mut self) -> Option<Batch> {
		match std::mem::take(self) {
			Buffer::Empty => None,
			Buffer::Open(batch) | Buffer::Closed(batch) => Some(batch),
		}
	}
}

/// One decode timeline across fragment and group boundaries.
#[derive(Default)]
pub(super) struct Clock {
	declared: Option<DeclaredClock<Frame>>,
	/// Unsigned tfdt needs one fixed translation for the entire decode timeline.
	shift: Option<i128>,
}

impl Clock {
	/// An independently fetched segment cannot know the preceding segment's last
	/// DTS. Reserve one tick per leading picture before the earliest slot.
	/// The muxer anchors the resulting run at the segment keyframe.
	pub(super) fn segment(depth: usize) -> Self {
		let mut clock = DeclaredClock::new(depth);
		clock.floor(declared::Floor::Pending);
		Self {
			declared: Some(clock),
			shift: Some(depth as i128),
		}
	}

	pub(super) fn finish_cadence(&mut self) -> Option<u64> {
		self.declared.as_mut().and_then(DeclaredClock::finish_cadence)
	}

	fn cadence(&self) -> Option<u64> {
		self.declared.as_ref().and_then(DeclaredClock::cadence)
	}

	/// Whether the clock holds a frame it has yet to release.
	pub(super) fn holds(&self) -> bool {
		self.declared.as_ref().is_some_and(|clock| clock.len() > 0)
	}

	/// The newest frame the clock holds, still unreleased.
	pub(super) fn last_mut(&mut self) -> Option<&mut Frame> {
		self.declared.as_mut().and_then(DeclaredClock::last_mut)
	}

	pub(super) fn start(&mut self, depth: Option<usize>) {
		let prior = self.declared.take();
		self.declared = depth.map(|depth| DeclaredClock::after(prior, depth));
	}

	pub(super) fn push(&mut self, mut frame: Frame, scale: u64, out: &mut VecDeque<Frame>) -> Result<()> {
		// Only authored decode times reach encode_fragment. Undeclared tracks
		// continue to infer their timeline from durations.
		frame.decode = None;
		if let Some(clock) = &mut self.declared {
			let source = frame.timestamp;
			let pts = super::timestamp_ticks(source, moq_net::Timescale::new(scale)?)?;
			clock.push(frame, pts, source)?;
			self.release(false, scale, out)?;
		} else {
			out.push_back(frame);
		}
		Ok(())
	}

	pub(super) fn release(&mut self, flush: bool, scale: u64, out: &mut VecDeque<Frame>) -> Result<()> {
		if let Some(clock) = &mut self.declared {
			while let Some((mut frame, dts, pts)) = clock.pop(flush)? {
				// Leave PTS (and audio) in place. Signed trun offsets carry the
				// difference, including for pictures now presented before decode.
				let shift = *self.shift.get_or_insert_with(|| (-dts).max(0));
				let decode = u64::try_from(dts + shift).map_err(|_| Error::PtsOverflow)?;
				frame.decode = Some(Timestamp::from_scale(decode, scale)?);
				frame.timestamp = Timestamp::from_scale(pts, scale)?;
				out.push_back(frame);
			}
		}
		Ok(())
	}
}

struct Fmp4Track {
	phase: Phase,
	late: bool,

	config: Rendition,
	text: Option<super::wvtt::Writer>,

	/// The `trak` from the first time the track could be described. A later description
	/// must keep its sample entry, except to settle a provisional one.
	declaration: Option<Declaration>,

	/// One frame, or the bounded burst a declared clock releases after its lookahead.
	pending: VecDeque<Frame>,
	/// Close the buffer once the short group released at GroupEnd has drained.
	closing: bool,
	clock: Clock,
	declared_group: Option<u64>,

	buffer: Buffer,

	/// True if this track is video. Its samples are independently decodable only
	/// at a keyframe; audio samples always are.
	is_video: bool,

	/// True for Opus audio, whose packets carry their duration in the TOC byte.
	opus: bool,

	/// Fallback duration for a trailing frame that carries no per-sample duration
	/// (Legacy / LOC sources). Derived from the catalog framerate / sample rate, or `None` when
	/// the catalog has neither and [`Self::fallback`] goes by the frames themselves.
	default_frame: Option<Duration>,

	/// The open group's last two frame durations, oldest first, which time its last frame when the
	/// catalog has no framerate.
	recent: [Option<Duration>; 2],

	/// Earliest retained PTS while other tracks are still joining. A first cut
	/// can discard this track's contribution across several polls.
	start: Option<Duration>,
	/// Highest source PTS, before the declared clock rounds or separates ties.
	latest: Option<Timestamp>,

	/// Where the last written fragment's decode timeline ended, in ticks at `timescale`.
	///
	/// A fragment cut inside a GOP continues from here rather than anchoring at its first
	/// frame's presentation time: with reordered video that frame is often a reference
	/// presented after the B-frames decoded next, so its presentation time would put the
	/// fragment's `tfdt` ahead of the one that follows.
	decode_end: Option<u64>,

	/// The bytes of media read before the init segment, held against [`INIT_SHARE`].
	held: usize,

	/// The catalog instant the rendition left at, so one replacing it in the same change starts
	/// right after what it wrote.
	left: Option<Duration>,

	track_id: u32,
	/// Kept from the first catalog entry, so a later framerate change doesn't move the
	/// track off the timescale its fragments are already written in.
	timescale: u64,
}

impl Fmp4Track {
	fn new(source: ExportSource, config: Rendition, track_id: u32, late: bool) -> Result<Self> {
		let timescale = match &config {
			Rendition::Video(config, _) => catalog_timescale_video(config)?,
			Rendition::Audio(config) => catalog_timescale_audio(config)?,
			Rendition::Text(_) => super::wvtt::TIMESCALE.as_u64(),
		};
		Ok(Self {
			phase: Phase::Reading(Subscription {
				source,
				described: false,
			}),
			late,
			is_video: config.is_video(),
			text: match &config {
				Rendition::Text(config) => Some(super::wvtt::Writer::new(config)?),
				_ => None,
			},
			opus: matches!(&config, Rendition::Audio(config) if matches!(config.codec, AudioCodec::Opus)),
			default_frame: config.default_frame(),
			recent: [None; 2],
			config,
			declaration: None,
			pending: VecDeque::new(),
			closing: false,
			clock: Clock::default(),
			declared_group: None,
			buffer: Buffer::Empty,
			start: None,
			latest: None,
			decode_end: None,
			held: 0,
			left: None,
			track_id,
			timescale,
		})
	}

	/// Emit at most one settled interval per turn, even when a single document contains many cues.
	fn read_text(
		&mut self,
		cutoff: Option<Duration>,
		until: Option<Duration>,
		waiter: &kio::Waiter,
		waiting: bool,
	) -> Result<Option<crate::Error>> {
		let mut failed = None;
		loop {
			let finished = self.finished();
			let text = self.text.as_mut().expect("text track");
			match text.next(finished, until) {
				Ok(Some(sample)) => {
					if waiting {
						self.held += crate::container::consumer::frame_cost(&sample);
					}
					self.buffer.push(sample);
					self.buffer.close();
					return Ok(failed);
				}
				Err(err) => {
					text.clear();
					if let Some(sub) = self.subscription_mut() {
						sub.source.stop();
					}
					self.lose();
					return Ok(Some(err));
				}
				Ok(None) => {}
			}
			let Phase::Reading(subscription) = &mut self.phase else {
				return Ok(failed);
			};
			let source = &mut subscription.source;
			let Poll::Ready(event) = source.poll_until(cutoff, waiter) else {
				return Ok(None);
			};
			let decoded = event.and_then(|event| {
				if source.take_missed() {
					text.cut()?;
				}
				match event {
					Some(Event::Frame { frame, .. }) => text.decode(&frame)?,
					Some(Event::FrameEnd { end, .. }) => text.end(end)?,
					Some(Event::GroupEnd) => text.group_end(source.group_end())?,
					Some(Event::Cut { .. }) => text.cut()?,
					None => return Ok(false),
				}
				Ok(true)
			});
			match decoded {
				Ok(true) => {}
				Ok(false) => self.end(),
				Err(err) => {
					source.stop();
					self.lose();
					failed = Some(err);
				}
			}
		}
	}

	/// Reject replay at independent boundaries while allowing reordered pictures within a GOP.
	fn observe(&mut self, name: &str, timestamp: Timestamp, independent: bool) -> Result<()> {
		if let Some(latest) = self.latest {
			if independent && Duration::try_from(timestamp)? <= Duration::try_from(latest)? {
				return Err(Error::TrackRewound {
					track: name.to_string(),
					start: Duration::try_from(timestamp)?,
					written: Duration::try_from(latest)?,
				}
				.into());
			}
			self.latest = Some(crate::container::later(latest, timestamp));
		} else {
			self.latest = Some(timestamp);
		}
		Ok(())
	}

	/// The duration of a frame nothing else times, in a run followed by `successor`: the catalog's,
	/// else the lesser of the two before it in its group, else 1/30 s.
	///
	/// One duration alone may be a pause, which would push the decode timeline past the next group.
	fn fallback(&mut self, frames: &[Frame], successor: Option<&Frame>, run: Run) -> Result<Duration> {
		if let Some(known) = self.default_frame {
			return Ok(known);
		}
		if frames.first().is_some_and(|frame| frame.keyframe) {
			self.recent = [None; 2];
		}
		// In reordered video a gap in decode order can span several frames.
		if run == Run::Whole && pts_monotonic(frames, successor) {
			let scale = moq_net::Timescale::new(self.timescale)?;
			for (index, frame) in frames.iter().enumerate() {
				let duration = match (frame.duration, duration_bound(frames, successor, index)) {
					(Some(stated), _) if !stated.is_zero() => Some(stated),
					(_, Some(next)) => timestamp_gap(frame.timestamp, next.timestamp, scale)?,
					_ => None,
				};
				if let Some(duration) = duration {
					self.recent = [self.recent[1], Some(duration.try_into()?)];
				}
			}
			if let [Some(older), Some(newer)] = self.recent {
				return Ok(older.min(newer));
			}
		}
		Ok(Duration::from_secs_f64(1.0 / 30.0))
	}

	/// When the next content this track will contribute starts: the first frame of
	/// its buffered run, or its pending frame when the buffer is empty.
	///
	/// A [`Duration`] rather than a [`Timestamp`], whose ordering settles a
	/// cross-scale tie by scale, so 48 kHz audio would sort ahead of 90 kHz video
	/// at the same instant.
	fn next_start(&self) -> Option<Duration> {
		self.buffer
			.first()
			.or(self.pending.front())
			.and_then(|frame| crate::container::time(frame.timestamp))
	}

	/// The subscription, while the rendition is in the catalog.
	fn subscription(&self) -> Option<&Subscription> {
		match &self.phase {
			Phase::Reading(subscription) | Phase::Ended(subscription) | Phase::Lost(subscription) => Some(subscription),
			Phase::Departed(_) | Phase::Stopped => None,
		}
	}

	fn subscription_mut(&mut self) -> Option<&mut Subscription> {
		match &mut self.phase {
			Phase::Reading(subscription) | Phase::Ended(subscription) | Phase::Lost(subscription) => Some(subscription),
			Phase::Departed(_) | Phase::Stopped => None,
		}
	}

	/// Nothing more will be read: the subscription ended, or the rendition left.
	fn finished(&self) -> bool {
		!matches!(self.phase, Phase::Reading(_))
	}

	fn drained(&self) -> bool {
		self.clock.declared.as_ref().is_none_or(|clock| clock.len() == 0)
			&& !self.text.as_ref().is_some_and(super::wvtt::Writer::holds)
			&& self.pending.is_empty()
			&& self.buffer.is_empty()
	}

	fn described(&self) -> bool {
		self.subscription().is_some_and(|subscription| subscription.described)
	}

	/// The source signalled end-of-track.
	fn end(&mut self) {
		self.phase = match std::mem::replace(&mut self.phase, Phase::Stopped) {
			Phase::Reading(subscription) => Phase::Ended(subscription),
			phase => phase,
		};
	}

	/// The track failed: its rendition reads no more, unless a later one of its medium continues it.
	fn lose(&mut self) {
		self.phase = match std::mem::replace(&mut self.phase, Phase::Stopped) {
			Phase::Reading(subscription) => Phase::Lost(subscription),
			phase => phase,
		};
	}

	fn lost(&self) -> bool {
		matches!(self.phase, Phase::Lost(_))
	}

	/// The rendition left the catalog after the init: end the subscription, keeping where
	/// it stopped for a return. What was already read still goes out.
	fn depart(&mut self, since: Option<Duration>, at: Option<Duration>) -> Result<()> {
		let Some(subscription) = self.subscription() else {
			return Ok(());
		};
		let mut resume = subscription.source.resume();
		self.close_group(at)?;
		// Flushing before the earliest slot was known can leave no room for
		// leading pictures. Both a returning rendition and a spare use this cursor.
		if self.clock.declared.as_ref().is_some_and(DeclaredClock::forced)
			&& let Some(group) = self.declared_group
		{
			resume.past_group(group);
		}
		self.phase = Phase::Departed(resume);
		self.left = since;
		Ok(())
	}

	/// Read `source` for a rendition listed at `since` that goes on with this track, which left the
	/// catalog: in the same update when it replaces the one that left.
	fn returns(&self, source: ExportSource, since: Option<Duration>) -> ExportSource {
		match self.left == since {
			true => source.replacing(since),
			false => source.listed(since),
		}
	}

	/// Apply a newer catalog entry for the same rendition. False as [`Self::describe`] says.
	fn reconfigure(&mut self, name: &str, config: Rendition) -> Result<bool> {
		if !config.same_medium(&self.config) {
			return Err(Error::TrackChanged(name.to_string()).into());
		}
		if let Rendition::Video(video, _) = &config {
			check_record(video)?;
			if let Some(subscription) = self.subscription_mut()
				&& !subscription.source.note_catalog(video)
			{
				return Err(Error::TrackChanged(name.to_string()).into());
			}
		}
		if let (Some(text), Rendition::Text(entry)) = (&mut self.text, &config) {
			text.reformat(entry)?;
		}
		self.default_frame = config.default_frame();
		self.config = config;
		self.describe()
	}

	/// Drop a live-join group's buffered prefix after its source cuts before any fragment was written.
	fn discard_unwritten_group(&mut self) {
		self.buffer = Buffer::Empty;
		self.clock = Clock::default();
		self.declared_group = None;
		self.start = None;
		self.latest = None;
		self.held = 0;
	}

	/// Drain a short group's lookahead before closing its last fragment. A
	/// replacement continues the same output track, including its decode clock.
	fn close_group(&mut self, at: Option<Duration>) -> Result<()> {
		if let Some(text) = &mut self.text {
			if let Err(err) = text.cut() {
				// The old source is already leaving. A rejected last cue must
				// not prevent its replacement or the other tracks from playing.
				tracing::warn!(%err, "discarding the final cue of a departing text source");
			}
			loop {
				match text.next(true, at) {
					Ok(Some(sample)) => self.buffer.append(sample),
					Ok(None) => break,
					Err(err) => {
						tracing::warn!(%err, "discarding an invalid final caption");
						text.clear();
						break;
					}
				}
			}
		}
		self.clock.release(true, self.timescale, &mut self.pending)?;
		if self.pending.is_empty() {
			self.buffer.close();
		} else {
			self.closing = true;
		}
		Ok(())
	}

	/// Resubscribe a rendition that left the catalog after the init and came back, or moved
	/// to another track. False as [`Self::describe`] says.
	fn rejoin(&mut self, name: &str, config: Rendition, source: ExportSource) -> Result<bool> {
		self.left = None;
		self.phase = Phase::Reading(Subscription {
			source,
			described: false,
		});
		self.reconfigure(name, config)
	}

	/// Describe the track from its catalog entry and source, once both hold everything its
	/// sample entry needs, and hold it to the sample entry it was first described with: false when
	/// it no longer has that one.
	fn describe(&mut self) -> Result<bool> {
		let Some(declaration) = self.declaration()? else {
			return Ok(true);
		};
		match &mut self.declaration {
			Some(declared) => {
				// A live init is immutable. A relabel keeps writing the same
				// sample entry; language matters when allocating a new slot.
				if !declared.same_entry(&declaration) || (self.late && !declared.fits(&declaration)) {
					return Ok(false);
				}
				// The OpusHead settles a guessed entry. An init already written keeps its
				// guessed pre-skip: a few milliseconds of untrimmed encoder delay cost less
				// than restarting the file mid-stream.
				if declared.provisional && !declaration.provisional {
					*declared = declaration;
				} else {
					// Until the init is written, and in a regular MP4 until it is finished, the
					// track turns and stretches with the catalog.
					declared.trak.tkhd.matrix = declaration.trak.tkhd.matrix;
					if self.is_video {
						declared.trak.mdia.minf.stbl.stsd = declaration.trak.mdia.minf.stbl.stsd;
					}
				}
			}
			None => self.declaration = Some(declaration),
		}
		if let Some(subscription) = self.subscription_mut() {
			subscription.described = true;
		}
		Ok(true)
	}

	/// The `trak` this track would be declared with now, or `None` while its source has
	/// yet to deliver codec configuration or geometry the catalog leaves out.
	///
	/// CMAF tracks pass their existing init segment through; Legacy tracks synthesize a
	/// `trak` from codec config + dimensions.
	fn declaration(&self) -> Result<Option<Declaration>> {
		let init = match &self.config {
			Rendition::Video(config, _) => match &config.container {
				Container::Cmaf { init, .. } => init,
				Container::Legacy | Container::Loc | Container::Raw | Container::Cts => {
					let Some(Subscription { source, .. }) = self.subscription() else {
						return Ok(None);
					};
					if !source.header_ready() || !source.video_geometry_ready(config) {
						return Ok(None);
					}
					// H.264/H.265 need a synthesized config record here; VP8 has none. The
					// catalog's own record wins, since the source kept the one it subscribed with.
					let description = config
						.description
						.as_ref()
						.filter(|d| !d.is_empty())
						.or(source.description())
						.map(|d| d.as_ref());
					let config = source.video_config(config).unwrap_or_else(|| config.clone());
					let mut trak = super::synthesize_video_trak(self.track_id, self.timescale, &config, description)?;
					self.config.rotate(&mut trak);
					return Ok(Some(Declaration::synthesized(trak)));
				}
				other => return Err(crate::Error::unsupported_container(other)),
			},
			Rendition::Text(config) => {
				return Ok(Some(Declaration::synthesized(super::wvtt::trak(self.track_id, config))));
			}
			Rendition::Audio(config) => match &config.container {
				Container::Cmaf { init, .. } => init,
				Container::Legacy | Container::Loc | Container::Raw | Container::Cts => {
					let trak = super::synthesize_audio_trak(self.track_id, self.timescale, config)?;
					let mut declaration = Declaration::synthesized(trak);
					declaration.provisional = matches!(config.codec, AudioCodec::Opus) && config.description.is_none();
					return Ok(Some(declaration));
				}
				other => return Err(crate::Error::unsupported_container(other)),
			},
		};

		let mut ftyp = None;
		let mut traks = Vec::new();
		let mut trexs = Vec::new();
		let lang = match &self.config {
			Rendition::Audio(config) => config.lang.as_deref(),
			Rendition::Video(..) | Rendition::Text(_) => None,
		};
		extract_init(init, self.track_id, lang, &mut ftyp, &mut traks, &mut trexs)?;
		let mut trak = match <[mp4_atom::Trak; 1]>::try_from(traks) {
			Ok([trak]) => trak,
			Err(traks) if traks.is_empty() => return Err(Error::NoTracks.into()),
			Err(_) => return Err(Error::MultipleTracks.into()),
		};
		// Fragments are written at the timescale the track was created with, which a later
		// init for the same rendition may not share.
		trak.mdia.mdhd.timescale = super::mdhd_timescale(self.timescale)?;
		if let Rendition::Video(config, _) = &self.config {
			for codec in &mut trak.mdia.minf.stbl.stsd.codecs {
				super::fill_pasp(codec, config);
			}
		}
		self.config.rotate(&mut trak);
		let trex = trexs.pop().unwrap_or_else(|| default_trex(self.track_id));
		Ok(Some(Declaration {
			trak,
			trex,
			ftyp,
			provisional: false,
		}))
	}
}

impl Declaration {
	fn synthesized(trak: mp4_atom::Trak) -> Self {
		Self {
			trex: default_trex(trak.tkhd.track_id),
			trak,
			ftyp: None,
			provisional: false,
		}
	}

	/// Whether samples described by `other` can go on under this declaration.
	fn fits(&self, other: &Self) -> bool {
		if self.trak.mdia.hdlr.handler == b"text".into()
			&& (self.trak.mdia.mdhd.language != other.trak.mdia.mdhd.language
				|| self.trak.mdia.hdlr.name != other.trak.mdia.hdlr.name)
		{
			return false;
		}
		self.same_entry(other)
	}

	fn same_entry(&self, other: &Self) -> bool {
		let guessed = self.provisional || other.provisional;
		sample_entry(&self.trak, guessed) == sample_entry(&other.trak, guessed)
	}
}

/// The `stsd` a returning or reconfigured rendition must keep, without the display aspect or the
/// AAC bitrate hints a catalog's `bitrate` churns: decoders ignore them. With `guessed`, one
/// side's Opus pre-skip and input rate (metadata) were made up without an OpusHead, so only the
/// rest must agree. Its gain was not: a wrong gain changes every sample, so a nonzero one
/// fails.
fn sample_entry(trak: &mp4_atom::Trak, guessed: bool) -> mp4_atom::Stsd {
	let mut stsd = trak.mdia.minf.stbl.stsd.clone();
	for codec in &mut stsd.codecs {
		match codec {
			mp4_atom::Codec::Mp4a(mp4a) => {
				mp4a.esds.es_desc.dec_config.max_bitrate = 0;
				mp4a.esds.es_desc.dec_config.avg_bitrate = 0;
				mp4a.btrt = None;
			}
			mp4_atom::Codec::Opus(opus) if guessed => {
				opus.dops.pre_skip = 0;
				opus.dops.input_sample_rate = 0;
			}
			codec => {
				if let Some((_, pasp)) = super::visual_pasp(codec) {
					*pasp = None;
				}
			}
		}
	}
	stsd
}

fn default_trex(track_id: u32) -> mp4_atom::Trex {
	mp4_atom::Trex {
		track_id,
		default_sample_description_index: 1,
		..Default::default()
	}
}

impl<S: Stream> Export<S> {
	/// Subscribe to `source` and produce fMP4 byte chunks, driving track
	/// (un)subscription from `catalog`.
	///
	/// `catalog` is any [`Stream`] of catalog snapshots, typically a
	/// [`catalog::Consumer`](crate::catalog::Consumer) directly, or narrowed to
	/// one rendition set via [`Stream::select`](crate::catalog::Stream::select).
	pub fn new(source: crate::Source, catalog: S) -> Self {
		Self {
			source,
			catalog: Schedule::new(catalog),
			scan: Scan::Catalog,
			delay: crate::container::Delay::default(),
			auto: false,
			fragment_duration: None,
			names: Names::default(),
			media_start: None,
			stop_until: None,
			tracks: HashMap::new(),
			departed: HashMap::new(),
			spares: HashMap::new(),
			spare_order: Vec::new(),
			retired: HashMap::new(),
			unread: HashMap::new(),
			failed: None,
			closed: Vec::new(),
			init: Init::Waiting {
				queued: VecDeque::new(),
				deadline: None,
			},
			late: false,
			next_track_id: 1,
			sequence_number: 1,
			stats: BTreeMap::new(),
		}
	}

	/// Set how far behind the live edge each track starts, and how late a group may fall before it
	/// is skipped. Defaults to [`Delay::Fixed`] zero, which starts at the live edge and skips
	/// aggressively.
	///
	/// Nothing is held for the delay: a fragment goes out once it is complete. See
	/// [`Consumer`](crate::container::Consumer) for the per-track start and skip behavior.
	/// [`Delay::Unbounded`] writes a recording, as the type docs describe.
	pub fn with_delay(mut self, delay: Delay) -> Self {
		self.auto = delay == Delay::Auto;
		self.delay = crate::container::Delay::default().with_max(delay.bound(MARGIN));
		self
	}

	/// Size [`Delay::Auto`] from the `renditions` the catalog lists, until the init segment goes out.
	fn size<'a>(&mut self, renditions: impl IntoIterator<Item = &'a Rendition>) {
		if !self.auto || self.init.written() {
			return;
		}
		let max = crate::container::auto::delay(MARGIN, renditions.into_iter().map(Rendition::declared));
		if self.delay.max == Some(max) {
			return;
		}
		tracing::info!(delay = ?max, "sized the fMP4 export delay from the catalog");
		self.delay = crate::container::Delay::default().with_max(max);
		for track in self.tracks.values_mut() {
			if let Some(subscription) = track.subscription_mut() {
				subscription.source.set_delay(self.delay);
			}
		}
	}

	/// Cap the fragment (moof+mdat) duration.
	///
	/// By default a fragment is a group: one per GOP for video, and for audio one per
	/// group the publisher cut, which is a packet for a live encoder and a segment for
	/// an fMP4 import. Setting this caps each fragment to roughly `duration` of frames,
	/// useful for downstream consumers that throttle by fragment rate, or to bound an
	/// audio track whose publisher never cuts it. [`Duration::ZERO`] emits one fragment
	/// per frame. Video with unknown duration waits for the next timestamp or endpoint
	/// marker. Declared video first waits for its decode slots. Audio and
	/// samples with explicit durations then go out immediately. Otherwise
	/// the cap applies in addition to the group boundary.
	///
	/// A fragment cut inside a GOP continues the decode timeline where the previous one
	/// ended. A declared reorder depth clocks the whole group from its presentation
	/// slots. Otherwise, when the codec may reorder, inferred durations inside
	/// a GOP are capped at the catalog cadence.
	///
	/// Accepts either `Duration` or `Option<Duration>` (where `None` restores
	/// the per-group default).
	pub fn with_fragment_duration(mut self, duration: impl Into<Option<Duration>>) -> Self {
		self.fragment_duration = duration.into();
		self
	}

	/// Keep renditions that join after the init segment, whose fragments then carry track
	/// ids the init does not declare. See [`declaration`](Self::declaration).
	pub(crate) fn with_late_tracks(mut self) -> Self {
		self.late = true;
		self
	}

	/// Stop reading the broadcast. The export still writes out the media it read, the
	/// fragment each track was buffering included, then ends.
	///
	/// Stopping before the init segment could be written ends the export without writing.
	pub(crate) fn stop(&mut self) {
		if self.catalog.stopped() {
			return;
		}
		self.catalog.stop();
		self.stop_until = self
			.tracks
			.values()
			.filter(|track| track.text.is_none())
			.filter_map(|track| track.subscription()?.source.latest())
			.max();
		for track in self.tracks.values_mut() {
			track.phase = Phase::Stopped;
		}
	}

	/// The samples each track has written so far, counting only fragments already returned.
	/// Cheap enough to poll per chunk.
	pub fn stats(&self) -> super::stats::Export {
		super::stats::Export {
			tracks: self
				.stats
				.iter()
				.map(|(&track_id, row)| {
					(
						track_id,
						super::stats::Track {
							rendition: row.rendition.to_string(),
							samples: row.samples,
						},
					)
				})
				.collect(),
		}
	}

	/// The `trak` and `trex` declaring `track_id`, once the track could be described.
	pub(crate) fn declaration(&self, track_id: u32) -> Option<(&mp4_atom::Trak, &mp4_atom::Trex)> {
		self.declarations()
			.find(|(id, _, _)| *id == track_id)
			.map(|(_, trak, trex)| (trak, trex))
	}

	/// Every track id with its `trak` and `trex`, the tracks being read first.
	pub(crate) fn declarations(&self) -> impl Iterator<Item = (u32, &mp4_atom::Trak, &mp4_atom::Trex)> {
		let tracks = self.tracks.values().chain(self.departed.values());
		let tracks = tracks.filter_map(|track| Some((track.track_id, track.declaration.as_ref()?)));
		let closed = self.closed.iter().map(|(id, declaration)| (*id, declaration));
		(tracks.chain(closed)).map(|(id, declaration)| (id, &declaration.trak, &declaration.trex))
	}

	/// Whether catalog updates wait for their media, rather than apply on arrival.
	fn timed(&self) -> bool {
		self.delay.max.is_none()
	}

	/// Get the next byte chunk.
	///
	/// The first call returns the merged init segment (ftyp + multi-track moov); each
	/// subsequent call returns one moof+mdat fragment. Returns `None` when the catalog
	/// and every track have ended.
	///
	/// A track's own fragments always ascend in timestamp. Across tracks the order is
	/// only approximate: a fragment leaves when its group closes or a frame rolls it, so a
	/// video GOP follows the audio fragments that overlap it, and two video renditions
	/// rolling on keyframes that do not coincide interleave by up to a GOP. Holding
	/// fragments back to sort them would cost the length of the longest GOP in added
	/// latency, which a live export should not pay for an ordering no fMP4 consumer
	/// needs: a demuxer indexes by track and reads `tfdt`. Narrow the catalog to a
	/// single rendition with [`Stream::select`](crate::catalog::Stream::select) where
	/// the order matters.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>>> {
		Poll::Ready(Ok(
			std::task::ready!(self.poll_next_chunk(waiter)?).map(Chunk::into_data)
		))
	}

	/// Like [`poll_next`](Self::poll_next) but gets a [`Chunk`], which tells the init segment
	/// apart from a [`Fragment`] and carries that fragment's segmenting metadata.
	#[kio::wrapper]
	pub fn poll_next_chunk(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Chunk>>> {
		// Appending a frame to a track's buffer restarts the search for work by
		// going around this loop again, never by re-entering the function: a
		// track buffers a whole GOP, and stack use must stay flat however many
		// samples that is.
		loop {
			// 1. Apply the catalog updates due on arrival, (un)subscribing tracks accordingly.
			if self.scan == Scan::Catalog {
				if self.timed() && !self.late {
					let source = &self.source;
					let names = &mut self.names;
					let listing = |catalog| Listing::new(source, names, catalog);
					ready!(self.catalog.poll_scan(MAX_RENDITIONS, waiter, listing, Listing::merge))?;
					self.prepare()?;
					self.scan = Scan::Tracks;
				} else {
					self.scan = Scan::Done;
				}
			}
			loop {
				let source = &self.source;
				let names = &mut self.names;
				let listing = |catalog| Listing::new(source, names, catalog);
				match self.catalog.poll_arrived(self.delay.max.is_none(), waiter, listing)? {
					Poll::Ready(Some(update)) => self.update_catalog(update)?,
					Poll::Ready(None) | Poll::Pending => break,
				}
			}
			let cutoff = self.catalog.cutoff();
			// In timed mode, don't read media while a catalog update is still in flight.
			if self.timed() && cutoff.is_none() && !self.catalog.caught_up(waiter) {
				if let Init::Written { queued, .. } = &mut self.init
					&& let Some(cut) = queued.pop_front()
				{
					return Poll::Ready(Ok(Some(self.write(cut))));
				}
				return Poll::Pending;
			}

			// 2. Fill any empty pending slots by polling each source. ExportSource
			// has already applied any codec-shape transform (Annex-B to
			// length-prefixed) and absorbed parameter-only frames.
			//
			// A track that can't be described yet drops its frames, so the source keeps
			// polling for the SPS/PPS-bearing keyframe instead of parking. Before the init, a
			// track that holds its share parks instead.
			let waiting = !self.init.written();
			let mut lost = Vec::new();
			let mut changed = Vec::new();
			let mut ended = false;
			for (name, track) in &mut self.tracks {
				if name.text {
					continue;
				}
				if track.finished() {
					track.clock.release(true, track.timescale, &mut track.pending)?;
				}
				if track.pending.is_empty() && std::mem::take(&mut track.closing) {
					track.buffer.close();
				}
				if !track.pending.is_empty() || track.buffer.is_closed() || (waiting && track.held >= INIT_SHARE) {
					continue;
				}
				let mut cut = false;
				while let Phase::Reading(subscription) = &mut track.phase {
					let cuts = subscription.source.cuts();
					let event = match subscription.source.poll_until(cutoff, waiter) {
						Poll::Ready(Err(err)) if subscription.source.lost() => {
							track.lose();
							lost.push((name.clone(), err));
							break;
						}
						event => event?,
					};
					match event {
						Poll::Ready(Some(Event::Frame { frame, arrived })) => {
							// Replace a partial prefix only with a keyframe already here.
							if std::mem::take(&mut cut) && frame.keyframe {
								track.discard_unwritten_group();
							}
							// A keyframe may carry new parameter sets, so check it still matches.
							if !track.described() || frame.keyframe {
								if !track.describe()? {
									if !self.late {
										return Poll::Ready(Err(Error::TrackChanged(name.to_string()).into()));
									}
									// It opens the track declared for what it changed to.
									if let Some(subscription) = track.subscription_mut() {
										subscription.source.unread(Event::Frame { frame, arrived });
									}
									changed.push(name.clone());
									break;
								}
								if !track.described() {
									continue;
								}
							}
							if waiting {
								track.held += crate::container::consumer::frame_cost(&frame);
							}
							if track.is_video {
								track.observe(name, frame.timestamp, frame.keyframe)?;
							}
							if frame.keyframe
								&& let Rendition::Video(config, _) = &track.config
							{
								track.clock.release(true, track.timescale, &mut track.pending)?;
								track.clock.start(declared::depth(config)?);
								track.declared_group = track.subscription().and_then(|s| s.source.group());
								if let (Some(clock), Some(end)) = (&mut track.clock.declared, track.decode_end) {
									clock.floor(declared::Floor::At(
										i128::from(end) - track.clock.shift.unwrap_or_default(),
									));
								}
							}
							// Lookahead can read several pictures before releasing the first.
							// Keep the earliest PTS even when the source has advanced past it.
							if self.media_start.is_none() {
								let at = Duration::try_from(frame.timestamp)?;
								track.start = Some(track.start.map_or(at, |start| start.min(at)));
							}
							track.clock.push(frame, track.timescale, &mut track.pending)?;
							if !track.pending.is_empty() {
								break;
							}
						}
						Poll::Ready(Some(Event::FrameEnd { end, .. })) => {
							// The marker ends the last presentation slot, which may
							// belong to an earlier picture in decode order.
							let latest = track.clock.declared.as_ref().and_then(DeclaredClock::latest);
							if track.is_video
								&& let Some(last) = track
									.clock
									.declared
									.as_mut()
									.and_then(DeclaredClock::last_mut)
									.or_else(|| track.buffer.last_mut())
								&& last.duration.is_none()
							{
								let scale = moq_net::Timescale::new(track.timescale)?;
								let start = latest
									.map(|tick| Timestamp::new(tick, scale))
									.transpose()?
									.or(track.latest)
									.unwrap_or(last.timestamp);
								last.duration = timestamp_gap(start, end, scale)?;
								if self.fragment_duration == Some(Duration::ZERO)
									&& track.buffer.last().is_some_and(|frame| frame.duration.is_some())
								{
									break;
								}
							}
						}
						// An abort can be followed by the gap it left before the next frame.
						Poll::Ready(Some(Event::GroupEnd)) if cut => continue,
						Poll::Ready(Some(Event::GroupEnd | Event::Cut { .. })) => {
							// Only try the first cut. On a slow link every group can be cut.
							if self.delay.max.is_some()
								&& track.decode_end.is_none()
								&& (cuts, subscription.source.cuts()) == (0, 1)
							{
								cut = true;
								continue;
							}
							track.close_group(None)?;
							if track.buffer.is_closed() || !track.pending.is_empty() {
								break;
							}
						}
						Poll::Ready(None) => {
							track.clock.release(true, track.timescale, &mut track.pending)?;
							track.end();
							ended = true;
							break;
						}
						Poll::Pending => {
							// An abort without a successor still flushes what arrived.
							if cut {
								track.close_group(None)?;
							}
							// Its first keyframe may lie past the next catalog update, held back.
							if waiting && !track.described() {
								track.describe()?;
							}
							break;
						}
					}
				}
			}
			// A frame held at a catalog boundary already has a timestamp. Wait
			// for other subscriptions with media in flight, but let a caught-up
			// silent camera stay silent without holding back live captions.
			let mut awaiting_media = false;
			let mut held_video = false;
			let mut start = self.media_start;
			if start.is_none() {
				start = self
					.tracks
					.values()
					.chain(self.departed.values())
					.filter_map(|track| track.start)
					.min();
				let mut awaiting_answer = false;
				for track in self.tracks.values_mut().filter(|track| track.text.is_none()) {
					let Phase::Reading(subscription) = &mut track.phase else {
						continue;
					};
					let source = &mut subscription.source;
					if source.latest().is_some() {
						continue;
					}
					if let Some(at) = source.pending_latest() {
						start = Some(start.map_or(at, |start| start.min(at)));
						held_video |= track.is_video;
					} else if source.awaiting_answer() {
						awaiting_answer = true;
					} else if source.in_flight(waiter) {
						awaiting_media = true;
					}
				}
				// Cached captions can arrive before the first media subscription
				// answers. Once any media starts, an unanswered request cannot stall it.
				awaiting_media |= awaiting_answer && start.is_none();
				if !awaiting_media && !held_video {
					self.media_start = start;
				}
			}
			for (name, track) in &mut self.tracks {
				// A held keyframe can precede pictures with earlier PTS in decode order.
				// Only captions changing at this boundary need to drain before it opens.
				if held_video
					&& name.text && self
					.catalog
					.held()
					.is_some_and(|update| update.value.keeps(name, track))
				{
					continue;
				}
				let Some(text) = &mut track.text else {
					continue;
				};
				if awaiting_media || track.buffer.is_closed() || (waiting && track.held >= INIT_SHARE) {
					continue;
				}
				if let Some(start) = start {
					text.start_at(start);
				}
				let until = self.stop_until.or_else(|| {
					self.catalog.held().and_then(|update| {
						let kept = !update.value.prepared.contains_key(name)
							&& update
								.value
								.get(name)
								.is_some_and(|next| track.config.same_track(name, next));
						update.at.filter(|_| !kept)
					})
				});
				let reading = !track.finished();
				if let Some(err) = track.read_text(cutoff, until, waiter, waiting)? {
					lost.push((name.clone(), err));
				}
				ended |= reading && track.finished();
			}
			let mut continued = !changed.is_empty();
			for name in changed {
				self.split(&name)?;
			}
			for (name, err) in lost {
				continued |= self.survive(&name, err, waiter)?;
			}
			// A track that ended may have been the last a spare could continue. A continued track's
			// new source is read before parking, since nothing else would wake the export for it.
			if (ended && self.settle_spares()?) || continued {
				continue;
			}

			// Apply the catalog update held once the media before it is read.
			if self.reached(waiter) {
				// A prepared declaration replaces the old track outright. Drain
				// its clipped text one sample per turn before retiring the writer.
				let mut draining = false;
				let mut stopped = false;
				if self.init.written()
					&& let Some(update) = self.catalog.held()
				{
					for name in update.value.prepared.keys().filter(|name| name.text) {
						if let Some(track) = self.tracks.get_mut(name) {
							if !track.finished() {
								track.end();
								stopped = true;
							}
							draining |= !track.drained();
						}
					}
				}
				if stopped {
					continue;
				}
				if !draining {
					if let Some(update) = self.catalog.take() {
						self.update_catalog(update)?;
					}
					continue;
				}
			}
			if self.failed.is_some() && self.catalog.caught_up(waiter) {
				let reading = (self.tracks.values())
					.any(|track| track.text.is_none() && matches!(track.phase, Phase::Reading(_)));
				if let Some((_, err)) = self.failed.take()
					&& !reading
				{
					return Poll::Ready(Err(err));
				}
			}

			// 3. Emit the init segment once every track can be described, then the
			// fragments queued while it waited.
			let prepared = self.scan != Scan::Tracks || self.describe_prepared(waiter)?;
			// An update published meanwhile may end the listing of a track nothing describes yet.
			if self.timed()
				&& !self.init.written()
				&& !(prepared
					&& self.tracks.values().all(Fmp4Track::described)
					&& self.catalog.queued().all(|update| update.value.scanned))
				&& self.scan_later(waiter)?
			{
				continue;
			}
			if !self.init.written() {
				// A publisher may list captions before setting up its camera.
				// An idle listing alone need not commit the track set.
				let text_only = !self.late
					&& self.catalog.live()
					&& self.catalog.held().is_none()
					&& !self.tracks.is_empty()
					&& self
						.tracks
						.values()
						.all(|track| track.text.is_some() && track.buffer.is_empty() && !track.finished());
				if prepared && self.init_ready() && !text_only {
					if self.scan == Scan::Tracks {
						self.settle_prepared();
						self.scan = Scan::Done;
					}
					let init = self.build_init()?;
					self.init.write(self.next_track_id);
					return Poll::Ready(Ok(Some(Chunk::Init(init))));
				}
				if !self.catalog.live() && prepared && self.tracks.values().all(Fmp4Track::finished) {
					// Media was read but can't be written without every track's description.
					if matches!(&self.init, Init::Waiting { queued, .. } if !queued.is_empty())
						&& !self.catalog.stopped()
					{
						return Poll::Ready(Err(Error::TrackUndescribed(self.undescribed()).into()));
					}
					return Poll::Ready(Ok(None));
				}
				// Only audio or video starts the wait, including absorbed parameter sets.
				let read = self
					.tracks
					.values()
					.chain(
						self.catalog
							.queued()
							.flat_map(|update| update.value.prepared.values())
							.map(|prepared| &prepared.track),
					)
					.filter(|track| track.text.is_none())
					.filter_map(Fmp4Track::subscription)
					.any(|sub| sub.source.read());
				if !text_only && self.init.poll_expired(read, waiter) {
					return Poll::Ready(Err(Error::TrackUndescribed(self.undescribed()).into()));
				}
			} else if let Init::Written { queued, .. } = &mut self.init
				&& let Some(cut) = queued.pop_front()
			{
				return Poll::Ready(Ok(Some(self.write(cut))));
			}

			// 4. A closed group is complete even when the track remains live. Emit it
			// (or an ended track's tail) once no other track holds earlier content.
			if let Some(name) = self.completed_fragment() {
				let track = self.tracks.get_mut(&name).unwrap();
				let batch = track.buffer.take().unwrap();
				let cut = emit_fragment(&name, track, &mut self.sequence_number, batch, None)?;
				if let Some(chunk) = self.deliver(cut) {
					return Poll::Ready(Ok(Some(chunk)));
				}
				continue;
			}

			// 5. Pick the track whose pending frame starts earliest and decide whether
			// to flush its buffer before appending the new frame. Video leads on a tie
			// so the interleave does not depend on map order.
			let chosen = self
				.tracks
				.iter()
				.filter_map(|(name, t)| {
					let f = t.pending.front()?;
					Some((crate::container::time(f.timestamp)?, !t.is_video, name))
				})
				.min()
				.map(|(_, _, name)| name.clone());

			if let Some(name) = chosen {
				let frag = self.fragment_duration;
				let track = self.tracks.get_mut(&name).unwrap();
				let frame = track.pending.pop_front().unwrap();
				// A zero cap emits one sample at a time. Unknown video duration still
				// needs a successor timestamp or endpoint before it can be encoded.
				let cut = if frag == Some(Duration::ZERO) {
					if let Some(batch) = track.buffer.take() {
						// A catalog change can leave buffered frames behind. Drain them
						// first and retry this frame on the next poll.
						let cut = emit_fragment(&name, track, &mut self.sequence_number, batch, Some(&frame))?;
						track.pending.push_front(frame);
						cut
					} else if track.is_video && frame.duration.is_none() {
						track.buffer.push(frame);
						continue;
					} else {
						let batch = Batch {
							independent: frame.keyframe,
							frames: vec![frame],
						};
						emit_fragment(&name, track, &mut self.sequence_number, batch, None)?
					}
				} else if should_flush(&track.buffer, &frame, frag) {
					let batch = track.buffer.take().unwrap();
					let cut = emit_fragment(&name, track, &mut self.sequence_number, batch, Some(&frame))?;
					// The flushed run is done; the incoming frame opens the next buffer.
					track.buffer.push(frame);
					cut
				} else {
					track.buffer.push(frame);
					// Frame appended to buffer; go round again to look for more work or a flush.
					continue;
				};
				if let Some(chunk) = self.deliver(cut) {
					return Poll::Ready(Ok(Some(chunk)));
				}
				continue;
			}

			// 6. Nothing pending anywhere. Step 4 has already written every completed
			// fragment that was next in order, so what's left is one held back by a track
			// that stalled without ending. Write it anyway, earliest first, rather
			// than wait out a track that may never speak again.
			let flushable = self
				.tracks
				.iter()
				.filter_map(|(name, t)| {
					let first = crate::container::time(t.buffer.first()?.timestamp)?;
					(t.finished() || t.buffer.is_closed()).then_some((first, !t.is_video, name))
				})
				.min()
				.map(|(_, _, name)| name.clone());

			if let Some(name) = flushable {
				let track = self.tracks.get_mut(&name).unwrap();
				let batch = track.buffer.take().unwrap();
				let cut = emit_fragment(&name, track, &mut self.sequence_number, batch, None)?;
				if let Some(chunk) = self.deliver(cut) {
					return Poll::Ready(Ok(Some(chunk)));
				}
				continue;
			}

			// 7. If catalog is closed and every track is finished and drained, we're done.
			if self.init.written()
				&& !self.catalog.live()
				&& self.tracks.values().all(|t| t.finished() && t.buffer.is_empty())
			{
				return Poll::Ready(Ok(None));
			}

			return Poll::Pending;
		}
	}

	/// Hand a fragment to the caller, or queue it behind the init segment that has yet
	/// to go out.
	fn deliver(&mut self, cut: Cut) -> Option<Chunk> {
		match &mut self.init {
			Init::Written { .. } => Some(self.write(cut)),
			Init::Waiting { queued, .. } => {
				queued.push_back(cut);
				None
			}
		}
	}

	/// Hand a fragment to the caller, counting its samples as written.
	fn write(&mut self, cut: Cut) -> Chunk {
		let row = self.stats.entry(cut.track_id).or_default();
		row.rendition = cut.name;
		row.samples += cut.samples;
		Chunk::Fragment(cut.fragment)
	}

	/// The renditions holding up the init segment, by name.
	fn undescribed(&self) -> Vec<String> {
		let tracks = self.tracks.iter().filter(|(_, track)| !track.described());
		let prepared = self.catalog.queued().flat_map(|update| &update.value.prepared);
		let prepared = prepared.filter(|(_, prepared)| prepared.track.declaration.is_none());
		let tracks = tracks.map(|(name, _)| name);
		let mut names: Vec<String> = tracks
			.chain(prepared.map(|(name, _)| name))
			.map(ToString::to_string)
			.collect();
		names.sort();
		names.dedup();
		names
	}

	/// The earliest completed group or ended track tail, if no track holds earlier content.
	fn completed_fragment(&self) -> Option<Name> {
		let earliest = self.tracks.values().filter_map(Fmp4Track::next_start).min()?;
		self.tracks
			.iter()
			.filter_map(|(name, track)| {
				let first = crate::container::time(track.buffer.first()?.timestamp)?;
				// A stopped track's pending frame joins its buffer first.
				let complete = (track.finished() && track.pending.is_empty())
					|| track.buffer.is_closed()
					|| (self.fragment_duration == Some(Duration::ZERO)
						&& track.buffer.last().is_some_and(|frame| frame.duration.is_some()));
				complete.then_some((first, !track.is_video, name))
			})
			.filter(|(start, _, _)| *start <= earliest)
			.min()
			.map(|(_, _, name)| name.clone())
	}

	fn update_catalog(&mut self, update: Update<Listing>) -> Result<()> {
		let Update { value, since, at } = update;
		// Updates applied on arrival have no catalog time. End departing
		// captions where the audio/video playhead has reached.
		let at = at.or_else(|| {
			self.tracks
				.values()
				.filter(|track| track.text.is_none())
				.filter_map(|track| track.subscription()?.source.latest())
				.max()
		});
		let Listing {
			renditions,
			mut prepared,
			unread,
			continues,
			..
		} = value;
		self.size(renditions.iter().map(|(_, config)| config));
		let listed: HashSet<Name> = renditions.iter().map(|(name, _)| name.clone()).collect();
		if self.failed.as_ref().is_some_and(|(name, _)| !listed.contains(name)) {
			self.failed = None;
		}

		let timed = self.timed();
		let mut active = HashSet::new();
		let mut spares = HashMap::new();
		for (name, config) in renditions {
			// One that moved off the track that failed is worth reading again.
			if timed
				&& let Some(failed) = self.retired.get(&name)
				&& !failed.same_track(&name, &config)
			{
				self.retired.remove(&name);
			}
			if unread.contains(&name) {
				self.unread.insert(name.clone(), config.clone());
			}
			// One that held nothing to write is worth reading once its entry changes.
			let unread = self.unread.get(&name).is_some_and(|entry| entry.agrees(&config));
			if unread || self.retired.contains_key(&name) {
				continue;
			}
			self.unread.remove(&name);
			// A rendition written as a track of its own still starts right after the one it replaces.
			let read = since.and_then(|_| self.replaced(&name, &config, &listed));
			let placed = |source: ExportSource| match read {
				Some(read) => source.past(read).replacing(since),
				None => source.listed(since),
			};
			// A rendition the init declared a track of its own for leaves the one it had.
			let own = prepared.remove(&name);
			let medium = |track: &Fmp4Track| track.config.same_medium(&config);
			let refused = self.late
				&& (self.tracks.get(&name).or_else(|| self.departed.get(&name))).is_some_and(|track| !medium(track));
			if own.is_some() || refused {
				let had = [self.tracks.remove(&name), self.departed.remove(&name)];
				for track in had.into_iter().flatten() {
					self.close(&name, track)?;
				}
			}
			if let Some(Prepared { mut track, .. }) = own {
				if let Some(source) = config.subscribe(&self.source, &name, self.delay)? {
					track.phase = Phase::Reading(Subscription {
						source: placed(source),
						described: false,
					});
				}
				self.tracks.insert(name.clone(), track);
				active.insert(name);
				continue;
			}
			if !self.tracks.contains_key(&name)
				&& !self.departed.contains_key(&name)
				&& self.init.written()
				&& !self.late
			{
				if matches!(config, Rendition::Text(_)) && !continues.contains_key(&name) {
					continue;
				}
				if !self.spares.contains_key(&name) {
					tracing::warn!(track = %name, "rendition joined after the init; it waits to continue a failed one");
				}
				// It keeps the instant it was first listed at.
				let since = self.spares.get(&name).map_or(since, |spare| spare.since);
				let track_id = continues.get(&name).copied();
				spares.insert(
					name,
					Spare {
						config,
						since,
						track_id,
					},
				);
				continue;
			}
			if !self.tracks.contains_key(&name)
				&& let Some(track) = self.departed.remove(&name)
			{
				self.tracks.insert(name.clone(), track);
			}
			let moved = self
				.tracks
				.get(&name)
				.and_then(Fmp4Track::subscription)
				.is_some_and(|subscription| !config.read_by(&subscription.source, &self.source, &name));
			// Before the init nothing of a moved rendition went out, so it starts over as a new one.
			if moved && let Init::Waiting { queued, .. } = &mut self.init {
				self.tracks.remove(&name);
				queued.retain(|cut| cut.name != name);
			}
			match self.tracks.get_mut(&name) {
				Some(track) if track.subscription().is_some() && !moved => {
					// Finish held cues before replacing a decoder or changing the
					// language of a late track. A label alone leaves the cue open.
					if let (Rendition::Text(old), Rendition::Text(new)) = (&track.config, &config)
						&& (old.format != new.format
							|| (self.late
								&& crate::container::lang::terminology(old.lang.as_deref())
									!= crate::container::lang::terminology(new.lang.as_deref())))
					{
						track.close_group(at)?;
					}
					if !track.reconfigure(&name, config)? {
						self.change(&name)?;
					}
				}
				Some(track) => {
					let Some(source) = config.subscribe(&self.source, &name, self.delay)? else {
						continue;
					};
					// The publisher still caches the group the rendition left on, which a fresh
					// subscription would start at, so resume after what was read. A move is new
					// content, which continues past what was read under the declared track.
					let source = match std::mem::replace(&mut track.phase, Phase::Stopped) {
						Phase::Reading(previous) | Phase::Ended(previous) | Phase::Lost(previous) => {
							track.close_group(at)?;
							source.continuing(&previous.source).replacing(since)
						}
						Phase::Departed(resume) => track.returns(source.resuming(&resume), since),
						Phase::Stopped => source,
					};
					if !track.rejoin(&name, config, source)? {
						self.change(&name)?;
					}
				}
				None => {
					// Subscribe via ExportSource, which applies any per-codec transform
					// (Annex-B → length-prefixed) at pull time.
					let Some(source) = config.subscribe(&self.source, &name, self.delay)? else {
						continue;
					};
					let track_id = continues.get(&name).copied().unwrap_or(self.next_track_id);
					self.next_track_id = self.next_track_id.max(track_id + 1);
					let mut track = Fmp4Track::new(placed(source), config, track_id, self.late)?;
					track.describe()?;
					self.tracks.insert(name.clone(), track);
				}
			}
			active.insert(name);
		}

		match &mut self.init {
			Init::Written { first_late, .. } => {
				// The init declared these tracks, so keep them for a rendition that returns.
				// Ending the subscription writes out what was already read. A failed track stays
				// for a spare to continue, which may join as its rendition leaves.
				for (name, track) in &mut self.tracks {
					if !active.contains(name) && (!track.lost() || (self.late && name.text)) {
						track.depart(since, at)?;
					}
				}
				// A departed track still holding media waits for the next catalog to move.
				let drained = self
					.tracks
					.extract_if(|_, track| track.subscription().is_none() && track.drained());
				for (name, track) in drained {
					if track.decode_end.is_some() || track.track_id < *first_late {
						self.departed.insert(name, track);
					}
				}
			}
			Init::Waiting { queued, .. } => {
				self.tracks.retain(|name, _| active.contains(name));
				queued.retain(|cut| active.contains(&cut.name));
			}
		}
		self.retired.retain(|name, _| listed.contains(name));
		self.unread.retain(|name, _| listed.contains(name));
		let mut spare_order: Vec<Name> = spares.keys().cloned().collect();
		// By name, not the order they joined in.
		spare_order.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
		self.spares = spares;
		self.spare_order = spare_order;
		self.settle_spares()?;
		if let Some((failed, _)) = &self.failed
			&& self
				.tracks
				.values()
				.any(|track| (failed.text || track.text.is_none()) && matches!(track.phase, Phase::Reading(_)))
		{
			self.failed = None;
		}
		self.prune_names();
		Ok(())
	}

	/// Forget interned names no state in the export references anymore.
	fn prune_names(&mut self) {
		let (Init::Waiting { queued, .. } | Init::Written { queued, .. }) = &self.init;
		let mut referenced: HashSet<&Name> = HashSet::new();
		for cut in queued {
			referenced.insert(&cut.name);
		}
		for update in self.catalog.queued() {
			for (name, _) in &update.value.renditions {
				referenced.insert(name);
			}
			referenced.extend(update.value.prepared.keys());
			referenced.extend(&update.value.unread);
			referenced.extend(update.value.continues.keys());
		}
		self.names.retain(|key| {
			[false, true].into_iter().any(|text| {
				let name = &Name {
					name: key.clone(),
					text,
				};
				self.tracks.contains_key(name)
					|| self.departed.contains_key(name)
					|| self.spares.contains_key(name)
					|| self.retired.contains_key(name)
					|| self.unread.contains_key(name)
					|| self.failed.as_ref().is_some_and(|(failed, _)| failed == name)
					|| referenced.contains(name)
			})
		});
	}

	/// The latest time read of what rendition `name` takes over from in a snapshot naming `listed`:
	/// its own track, or else whichever track of its medium that leaves got least far.
	fn replaced(&self, name: &Name, config: &Rendition, listed: &HashSet<Name>) -> Option<Duration> {
		let read = |track: &Fmp4Track| match track.config.same_medium(config) {
			true => track.subscription()?.source.latest(),
			false => None,
		};
		match self.tracks.get(name) {
			Some(track) => read(track),
			None => {
				let left = self.tracks.iter().filter(|(name, _)| !listed.contains(*name));
				left.filter_map(|(_, track)| read(track)).min()
			}
		}
	}

	/// Whether the export outlives the failure of track `name`, which ended it.
	///
	/// A spare of its medium continues it at once. Otherwise, while another track still reads,
	/// only that rendition ends: a publisher that loses a source, such as a microphone, may list
	/// a replacement, which continues it then. With nothing left reading, the failure is the
	/// export's, as before.
	///
	/// Returns whether a spare continued a track, whose new source has yet to be polled.
	fn survive(&mut self, name: &Name, err: crate::Error, waiter: &kio::Waiter) -> Result<bool> {
		// Before the init a track that could not be described declares nothing, and its rendition
		// is not read again while the publisher keeps it listed.
		if !self.init.written()
			&& let Some(track) = self.tracks.get(name)
			&& !track.described()
			&& let Some(track) = self.tracks.remove(name)
		{
			self.retired.insert(name.clone(), track.config);
		}
		let continued = self.settle_spares()?;
		let media = self
			.tracks
			.values()
			.chain(self.departed.values())
			.any(|track| track.text.is_none());
		let survives = if name.text && media {
			// A failed caption never discards a recorded track's tail.
			true
		} else {
			self.tracks
				.values()
				.any(|track| (name.text || track.text.is_none()) && matches!(track.phase, Phase::Reading(_)))
		};
		if !survives {
			// The recording may go on without it: an update published since may replace or remove it.
			if self.timed() && !self.catalog.caught_up(waiter) {
				self.failed = Some((name.clone(), err));
				return Ok(continued);
			}
			return Err(err);
		}
		if self.tracks.get(name).is_some_and(Fmp4Track::lost) {
			tracing::warn!(track = %name, %err, "rendition failed; the export keeps its other media");
		}
		Ok(continued)
	}

	/// Continue each failed track with a spare of its medium, holding the other spares while a
	/// track of their medium still reads. Failing that, a spare continues a declared track of its
	/// medium that left the catalog, which may have failed unread as its rendition left: a
	/// publisher can retire the failed rendition in the snapshot that lists its replacement. A
	/// spare with none of these is a new rendition the init never declared, which fails the
	/// export. Returns whether a spare continued a track, whose new source has yet to be polled.
	fn settle_spares(&mut self) -> Result<bool> {
		if self.spares.is_empty() {
			return Ok(false);
		}
		let mut continued = false;
		let mut index = 0;
		while index < self.spare_order.len() {
			let name = self.spare_order[index].clone();
			let spare = &self.spares[&name];
			let medium = |track: &Fmp4Track| track.config.same_medium(&spare.config);
			// The catalog entry alone may already say which tracks its samples can go on under.
			let declaration = match self.timed() {
				true => self.declares(&name, &spare.config)?,
				false => None,
			};
			let settled = spare.track_id;
			let pick = |tracks: &HashMap<Name, Fmp4Track>, phase: fn(&Phase) -> bool| {
				tracks
					.iter()
					.filter(|(_, track)| medium(track) && phase(&track.phase))
					.map(|(key, track)| {
						let fits = (track.declaration.as_ref().zip(declaration.as_ref()))
							.is_none_or(|(declared, spare)| declared.fits(spare));
						((settled != Some(track.track_id), !fits, track.track_id), key.clone())
					})
					.min()
			};
			let reading = self
				.tracks
				.values()
				.any(|track| medium(track) && matches!(track.phase, Phase::Reading(_)));
			let lost = pick(&self.tracks, |phase| matches!(phase, Phase::Lost(_)));
			let departed = [
				pick(&self.tracks, |phase| matches!(phase, Phase::Departed(_))),
				pick(&self.departed, |_| true),
			];
			let picked = match self.timed() {
				// A recording goes on at once with a track that left, whatever else still plays.
				true => (lost.into_iter().chain(departed.into_iter().flatten()).min())
					.filter(|((_, misfit, _), _)| !(reading && *misfit)),
				false if lost.is_some() || reading => lost,
				false => departed.into_iter().flatten().next(),
			};
			if picked.is_none() && reading {
				index += 1;
				continue;
			}
			let track = picked.and_then(|(_, key)| {
				let track = self.tracks.remove(&key).or_else(|| self.departed.remove(&key));
				track.map(|track| (key, track))
			});
			let Some((previous, mut track)) = track else {
				return Err(Error::TrackAdded(name.to_string()).into());
			};
			let Spare { config, since, .. } = self.spares.remove(&name).expect("a listed spare");
			self.spare_order.remove(index);
			let Some(source) = config.subscribe(&self.source, &name, self.delay)? else {
				// The catalog entry names no track to read, so the declared track stays as it was.
				match track.phase {
					Phase::Departed(_) if track.drained() => self.departed.insert(previous, track),
					_ => self.tracks.insert(previous, track),
				};
				continue;
			};
			let source = match std::mem::replace(&mut track.phase, Phase::Stopped) {
				Phase::Lost(failed) => {
					self.retired.insert(previous.clone(), track.config.clone());
					source.continuing(&failed.source).replacing(since)
				}
				Phase::Departed(resume) => track.returns(source.resuming(&resume), since),
				_ => unreachable!("picked a lost or departed track"),
			};
			tracing::info!(track = %name, replaces = %previous, "continuing a declared rendition");
			track.close_group(since)?;
			if !track.rejoin(&name, config, source)? {
				return Err(Error::TrackChanged(name.to_string()).into());
			}
			self.tracks.insert(name, track);
			continued = true;
		}
		Ok(continued)
	}

	/// How the init would declare `config`, when the catalog entry says enough.
	fn declares(&self, name: &str, config: &Rendition) -> Result<Option<Declaration>> {
		let Some(source) = config.subscribe(&self.source, name, self.delay)? else {
			return Ok(None);
		};
		Fmp4Track::new(source, config.clone(), 0, false)?.declaration()
	}

	/// Whether the catalog update held is due: each track it changes was read up to it, or is live
	/// and idle once another track got there, or no other is left to. One of those others may stay
	/// silent, such as a muted microphone, without holding the rest at the update.
	fn reached(&mut self, waiter: &kio::Waiter) -> bool {
		let Some(update) = self.catalog.held() else {
			return false;
		};
		let Some(cutoff) = update.at else {
			return false;
		};
		let (mut passed, mut behind) = (false, false);
		let mut idle = Vec::new();
		for (name, track) in &self.tracks {
			let subscription = match &track.phase {
				Phase::Reading(subscription) => subscription,
				_ => continue,
			};
			let kept = update.value.keeps(name, track);
			// Unchanged captions may remain silent throughout a media switch.
			if kept && name.text {
				continue;
			}
			match (kept, subscription.source.gated(cutoff)) {
				(true, true) => passed = true,
				(true, false) => behind = true,
				(false, true) => {}
				(false, false) => idle.push(name.clone()),
			}
		}
		if behind && !passed && !idle.is_empty() {
			return false;
		}
		for name in idle {
			let caught_up = (self.tracks.get_mut(&name))
				.and_then(Fmp4Track::subscription_mut)
				.is_some_and(|subscription| subscription.source.caught_up(waiter));
			if !caught_up {
				return false;
			}
		}
		if self.init.written() || self.tracks.is_empty() {
			return true;
		}
		// The init declares the tracks first, except one that ends here with nothing to describe it, or
		// at a later update having published nothing by then.
		let mut silent = HashSet::new();
		for (name, track) in &mut self.tracks {
			let ends = (self.catalog.queued())
				.any(|update| !(update.value.get(name)).is_some_and(|config| config.agrees(&track.config)));
			if !track.described()
				&& ends && let Some(subscription) = track.subscription_mut()
				&& !subscription.source.read()
				&& subscription.source.caught_up(waiter)
			{
				silent.insert(name.clone());
			}
		}
		let held = self.catalog.held();
		let drop: Vec<_> = self
			.tracks
			.iter()
			.filter_map(|(name, track)| {
				if track.described() {
					return None;
				}
				let finished = track.finished() && !track.subscription().is_some_and(|s| s.source.read());
				let empty = finished || silent.contains(name);
				let kept = held.and_then(|update| update.value.get(name));
				(empty || !kept.is_some_and(|config| config.agrees(&track.config))).then(|| (name.clone(), empty))
			})
			.collect();
		for (name, empty) in drop {
			if let Some(track) = self.tracks.remove(&name)
				&& empty
			{
				tracing::warn!(track = %name, "omitting empty track from init");
				self.unread.insert(name, track.config);
			}
		}
		self.tracks.is_empty()
	}

	/// Read the updates published since the history was scanned, returning whether there are any.
	fn scan_later(&mut self, waiter: &kio::Waiter) -> Result<bool> {
		let source = &self.source;
		let names = &mut self.names;
		let listing = |catalog| Listing::new(source, names, catalog);
		// Those read so far count, whether or not more are on their way.
		let _ = (self.catalog).poll_scan(MAX_RENDITIONS, waiter, listing, Listing::merge)?;
		if self.catalog.queued().all(|update| update.value.scanned) {
			return Ok(false);
		}
		self.prepare()?;
		Ok(true)
	}

	/// Prepare a track for each rendition the updates not taken in yet add or change, for the init to
	/// declare.
	fn prepare(&mut self) -> Result<()> {
		let updates = self.catalog.queued();
		let listings: Vec<_> = updates
			.map(|update| (update.at, update.value.renditions.clone()))
			.collect();
		let lists = |listing: &[(Name, Rendition)], name: &Name, config: &Rendition| {
			(listing.iter()).any(|(listed, entry)| listed == name && entry.agrees(config))
		};
		// What the export reads as the first of them applies.
		let applied = self.tracks.iter().map(|(name, track)| (name, &track.config));
		let applied = applied.chain(&self.unread).chain(&self.retired);
		let applied: Vec<_> = applied.map(|(name, config)| (name.clone(), config.clone())).collect();
		let mut count = applied.len();
		for (index, update) in self.catalog.queued_mut().enumerate() {
			let listing = &mut update.value;
			let until = |name: &Name, config: &Rendition| {
				let mut later = listings[index + 1..].iter();
				later
					.find(|(_, later)| !lists(later, name, config))
					.and_then(|(at, _)| *at)
			};
			if std::mem::replace(&mut listing.scanned, true) {
				count += listing.prepared.len();
				for (name, prepared) in &mut listing.prepared {
					prepared.until = until(name, &prepared.track.config);
				}
				continue;
			}
			// Late tracks are declared as they are written.
			if self.late {
				continue;
			}
			// The first snapshot applies before the init is written, so its renditions need nothing ahead
			// of it. They still number first, so a player defaults to what the recording opens with.
			if update.at.is_none() {
				count += listing.renditions.len();
				for (name, _) in &listing.renditions {
					listing.continues.insert(name.clone(), self.next_track_id);
					self.next_track_id += 1;
				}
				continue;
			}
			let previous = match index.checked_sub(1) {
				Some(previous) => &listings[previous].1,
				None => &applied,
			};
			for (name, config) in &listing.renditions {
				if lists(previous, name, config) {
					continue;
				}
				// Whatever lies past the bound fails like one added after the init.
				if count >= MAX_RENDITIONS {
					break;
				}
				let Some(source) = config.subscribe(&self.source, name, self.delay)? else {
					continue;
				};
				let mut track = Fmp4Track::new(
					source.around(update.since),
					config.clone(),
					self.next_track_id,
					self.late,
				)?;
				track.describe()?;
				let prepared = Prepared {
					track,
					until: until(name, config),
					keyed: false,
				};
				listing.prepared.insert(name.clone(), prepared);
				self.next_track_id += 1;
				count += 1;
			}
		}
		Ok(())
	}

	/// Describe every prepared track, returning whether each one is. One with nothing to write is left
	/// out of the init, and its rendition unread.
	fn describe_prepared(&mut self, waiter: &kio::Waiter) -> Result<bool> {
		let mut ready = true;
		for update in self.catalog.queued_mut() {
			let listing = &mut update.value;
			let mut unread = Vec::new();
			for (name, prepared) in &mut listing.prepared {
				if prepared.track.declaration.is_some() {
					continue;
				}
				match prepared.poll_describe(name, waiter)? {
					Poll::Ready(Some(())) => {
						// Unsubscribe until its listing applies: a track left unread meanwhile may
						// expire from the cache it is read from.
						prepared.track.phase = Phase::Stopped;
					}
					Poll::Ready(None) => unread.push(name.clone()),
					Poll::Pending => ready = false,
				}
			}
			for name in unread {
				tracing::warn!(track = %name, "leaving out a rendition whose track held nothing to write");
				listing.prepared.remove(&name);
				listing.unread.insert(name);
			}
		}
		Ok(ready)
	}

	/// Keep only the prepared tracks the init must declare, now that every track is described: a
	/// rendition goes on with a declared track that is free by then and has its sample entry.
	fn settle_prepared(&mut self) {
		/// A declared track, and the rendition on it as the history plays out.
		struct Slot {
			name: Name,
			track_id: u32,
			is_video: bool,
			declaration: Declaration,
			free: bool,
		}
		impl Slot {
			fn new(name: &Name, track: &Fmp4Track) -> Option<Self> {
				Some(Self {
					name: name.clone(),
					track_id: track.track_id,
					is_video: track.is_video,
					declaration: track.declaration.clone()?,
					free: false,
				})
			}

			fn fits(&self, other: &Self) -> bool {
				self.is_video == other.is_video && self.declaration.fits(&other.declaration)
			}
		}

		let tracks = self.tracks.iter();
		let mut slots: Vec<Slot> = tracks.filter_map(|(name, track)| Slot::new(name, track)).collect();
		for update in self.catalog.queued_mut() {
			let listing = &mut update.value;
			for slot in &mut slots {
				slot.free = !listing.renditions.iter().any(|(name, _)| *name == slot.name);
			}
			let mut names: Vec<&Name> = listing.renditions.iter().map(|(name, _)| name).collect();
			names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
			// A rendition already on a track keeps it before any other may take it.
			let (kept, new): (Vec<_>, Vec<_>) =
				(names.into_iter()).partition(|name| slots.iter().any(|slot| slot.name == **name));
			for name in kept.into_iter().chain(new) {
				let Some(slot) = (listing.prepared.get(name)).and_then(|prepared| Slot::new(name, &prepared.track))
				else {
					continue;
				};
				match slots.iter().position(|old| old.name == *name) {
					Some(old) if slots[old].fits(&slot) => {
						listing.prepared.remove(name);
					}
					Some(old) => slots[old] = slot,
					None => match (slots.iter_mut())
						.filter(|old| old.free && old.fits(&slot))
						.min_by_key(|old| old.track_id)
					{
						Some(old) => {
							old.name = name.clone();
							old.free = false;
							listing.prepared.remove(name);
							listing.continues.insert(name.clone(), old.track_id);
						}
						None => slots.push(slot),
					},
				}
			}
		}
	}

	/// A rendition's sample entry changed on the track it is declared as, which only an export
	/// declaring late tracks elsewhere survives.
	fn change(&mut self, name: &Name) -> Result<()> {
		match self.late {
			true => self.split(name),
			false => Err(Error::TrackChanged(name.to_string()).into()),
		}
	}

	/// Go on with rendition `name` under a track of its own, writing out the one it had.
	fn split(&mut self, name: &Name) -> Result<()> {
		let Some(mut old) = self.tracks.remove(name) else {
			return Ok(());
		};
		let config = old.config.clone();
		if let Phase::Reading(Subscription { source, .. }) = std::mem::replace(&mut old.phase, Phase::Stopped) {
			// A source or language change already drained the old cues. Keep
			// the cursor so the new track cannot overlap them, and keep any
			// cue still open across a label-only change.
			let carried_text = old.text.take();
			old.close_group(None)?;
			let mut track = Fmp4Track::new(source, config, self.next_track_id, self.late)?;
			self.next_track_id += 1;
			if carried_text.is_some() {
				track.text = carried_text;
			}
			track.describe()?;
			self.tracks.insert(name.clone(), track);
		} else if old.text.is_some() {
			// No successor will inherit this writer.
			old.close_group(None)?;
		}
		self.close(name, old)
	}

	/// Write out what `track` holds and end it, keeping only its declaration.
	fn close(&mut self, name: &Name, mut track: Fmp4Track) -> Result<()> {
		track.clock.release(true, track.timescale, &mut track.pending)?;
		let (Init::Waiting { queued, .. } | Init::Written { queued, .. }) = &mut self.init;
		while let Some(frame) = track.pending.pop_front() {
			if should_flush(&track.buffer, &frame, self.fragment_duration)
				&& let Some(batch) = track.buffer.take()
			{
				let sequence = &mut self.sequence_number;
				queued.push_back(emit_fragment(name, &mut track, sequence, batch, Some(&frame))?);
			}
			track.buffer.push(frame);
		}
		if let Some(batch) = track.buffer.take() {
			let sequence = &mut self.sequence_number;
			queued.push_back(emit_fragment(name, &mut track, sequence, batch, None)?);
		}
		let declared = matches!(self.init, Init::Written { first_late, .. } if track.track_id < first_late);
		if (declared || track.decode_end.is_some())
			&& let Some(declaration) = track.declaration
		{
			self.closed.push((track.track_id, declaration));
		}
		Ok(())
	}

	/// The bytes of media the export holds between its sources and the output.
	#[cfg(test)]
	pub(super) fn held(&self) -> usize {
		let frames = self.tracks.values().flat_map(|track| {
			let buffered = track.buffer.batch().into_iter().flat_map(|batch| &batch.frames);
			buffered.chain(&track.pending)
		});
		let (Init::Waiting { queued, .. } | Init::Written { queued, .. }) = &self.init;
		frames.map(|frame| frame.payload.len()).sum::<usize>()
			+ queued.iter().map(|cut| cut.fragment.data.len()).sum::<usize>()
	}

	/// True once every track can be described, so the merged init segment can be built.
	fn init_ready(&self) -> bool {
		!self.tracks.is_empty() && self.tracks.values().all(Fmp4Track::described)
	}

	/// Build the merged ftyp + multi-track moov init segment, video first, each kind in
	/// the order its renditions joined.
	fn build_init(&self) -> Result<Bytes> {
		let prepared = self.catalog.queued().flat_map(|update| update.value.prepared.values());
		let mut tracks: Vec<&Fmp4Track> = self.tracks.values().collect();
		tracks.extend(prepared.map(|prepared| &prepared.track));
		tracks.sort_by_key(|track| (!track.is_video, track.track_id));

		let mut traks = Vec::new();
		let mut trexs = Vec::new();
		let mut ftyp = None;
		for track in tracks {
			let declaration = track.declaration.as_ref().expect("init_ready checked every track");
			ftyp = ftyp.or_else(|| declaration.ftyp.clone());
			traks.push(declaration.trak.clone());
			trexs.push(declaration.trex.clone());
		}

		Ok(crate::container::fmp4::encode_init(ftyp, traks, trexs)?)
	}
}

/// Pull ftyp + moov from a single-track CMAF init segment and merge into the
/// caller's accumulators, rewriting the track id to `track_id`.
///
/// The source init carries whatever id the track had in ITS broadcast (e.g. an
/// audio track that was second in the source is `2`), but our fragments are always
/// re-encoded with the exporter's own `track.track_id` (see [`encode_fragment`]) --
/// nothing is passed through. So the moov MUST adopt that same id, or a player
/// loads an init declaring track N and then a fragment claiming a different track
/// and rejects it ("no tfhd for track"). It also keeps a merged multi-track moov
/// from colliding when two single-track source inits both used id `1`.
///
/// The catalog's `lang` replaces the source's `mdhd` and `elng` language, which stands when the catalog
/// names none, unless it is no ISO 639-2 code: a zero one reads as English.
pub(crate) fn extract_init(
	init: &Bytes,
	track_id: u32,
	lang: Option<&str>,
	ftyp_data: &mut Option<mp4_atom::Ftyp>,
	traks: &mut Vec<mp4_atom::Trak>,
	trexs: &mut Vec<mp4_atom::Trex>,
) -> Result<()> {
	let mut cursor = std::io::Cursor::new(init.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).map_err(crate::Error::mp4)? {
		match atom {
			mp4_atom::Any::Ftyp(f) if ftyp_data.is_none() => {
				*ftyp_data = Some(f);
			}
			mp4_atom::Any::Moov(moov) => {
				for mut trak in moov.trak {
					trak.tkhd.track_id = track_id;
					// Import already applied the source edit to Hang timestamps. Drop
					// it here; encode_init restores only Opus priming's inverse mapping
					// after the output track timescales have been settled.
					trak.edts = None;
					// tkhd.duration is in the *movie* timescale, and the merged moov
					// picks its own (the first trak's media scale), so whatever the
					// source stated is now read at a scale it wasn't written in. A
					// merged multi-track moov can't hold one scale that suits every
					// source anyway, so declare it unknown like the rest of the init.
					trak.tkhd.duration = super::UNKNOWN_DURATION;
					if lang.is_some() || super::config::lang(&trak).is_none() {
						trak.mdia.mdhd.language = crate::container::lang::terminology(lang);
					}
					if lang.is_some() {
						// It supersedes `mdhd`, so the source's would hide the catalog's.
						trak.mdia.elng = None;
					}
					traks.push(trak);
				}
				if let Some(mvex) = moov.mvex {
					for mut trex in mvex.trex {
						trex.track_id = track_id;
						trexs.push(trex);
					}
				}
			}
			_ => {}
		}
	}
	Ok(())
}

/// Should we flush `buffer` before appending the incoming `frame`?
///
/// Triggers when `frame` opens a group, or on the duration cap. The keyframe bit is the
/// group boundary on every track: a video keyframe closes a GOP, and an audio frame
/// carries it only where the publisher cut a group, which is the boundary the file
/// should keep rather than one invented here. Per-frame output is handled before
/// this check.
fn should_flush(buffer: &Buffer, frame: &Frame, fragment_duration: Option<Duration>) -> bool {
	let batch = match buffer {
		Buffer::Empty => return false,
		Buffer::Closed(_) => return true,
		Buffer::Open(batch) => batch,
	};
	if frame.keyframe {
		return true;
	}
	let Some(cap) = fragment_duration else {
		return false;
	};
	// Frames within a track are in *decode* order; B-frames have non-monotonic
	// PTS, so the span of the buffer is min..max of all PTS.
	let mut ptss = std::iter::once(frame)
		.chain(&batch.frames)
		.filter_map(|f| crate::container::time(f.timestamp));
	let Some(first) = ptss.next() else {
		return false;
	};
	let (min, max) = ptss.fold((first, first), |(min, max), pts| (min.min(pts), max.max(pts)));
	max.saturating_sub(min) >= cap
}

/// Encode a buffered run of samples as a single CMAF moof+mdat fragment,
/// consuming the next `mfhd` sequence number of the file.
///
/// A declared run carries its own shifted decode time, bounded below by the previous decode end.
/// Otherwise a run that opens a GOP (and every audio run) anchors its `tfdt` at its first frame's
/// presentation time to preserve gaps, but never before the previous decode end. A sample
/// timed by its cadence can run past the next keyframe's presentation time. Inside a GOP
/// always continue from the previous end, even when a reference frame presents later.
fn encode_fragment(
	track: &mut Fmp4Track,
	sequence_number: &mut u32,
	frames: Vec<Frame>,
	opens_gop: bool,
) -> Result<Bytes> {
	let Some(first) = frames.first() else {
		return Err(Error::NoFrames.into());
	};
	let timescale = moq_net::Timescale::new(track.timescale)?;
	let base_dts = match (first.decode, track.decode_end) {
		// A late declaration or an explicit duration can leave less than
		// one tick per leading picture. Continue from the written end.
		(Some(decode), end) => decode.value().max(end.unwrap_or_default()),
		(None, Some(end)) if !opens_gop => end,
		(None, end) => super::base_ticks(first, timescale)?.max(end.unwrap_or_default()),
	};
	let info = crate::container::fmp4::FragmentInfo {
		track_id: track.track_id,
		timescale,
		sequence_number: *sequence_number,
		kind: if track.is_video {
			super::Kind::Video
		} else {
			super::Kind::Audio
		},
	};
	let (data, decode_end) = super::encode_at(info, base_dts, &frames)?;
	*sequence_number += 1;
	track.decode_end = Some(decode_end);
	Ok(data)
}

/// Recover each decode slot from this group's own cursor. A following keyframe
/// can shorten the tail, but a pause before it must never stretch the group.
pub(super) fn time_group(
	frames: &mut [Frame],
	base_override: Option<u64>,
	successor: Option<&Frame>,
	tail_end: Option<u64>,
	cadence: Option<u64>,
	scale: moq_net::Timescale,
	fallback: Duration,
) -> Result<()> {
	let first_decode = frames[0].decode.ok_or(Error::PtsOverflow)?.value();
	let mut cursor = base_override.unwrap_or(first_decode);
	let tail_gap = tail_end.and_then(|end| tail(frames, end));
	for i in 0..frames.len() {
		let next = frames.get(i + 1).or(successor);
		let duration = time_frame(&frames[i], next, cursor, tail_gap, cadence, scale, fallback)?;
		frames[i].duration = Some(duration);
		cursor = cursor
			.checked_add(u64::from(super::trun_duration(duration, scale)?))
			.ok_or(Error::PtsOverflow)?;
	}
	Ok(())
}

/// The ticks from a released group's last presented picture to `end`, when it ends later. The
/// clock releases PTS and DTS in output ticks, and the final decoded picture need not own the last
/// presentation slot.
pub(super) fn tail(frames: &[Frame], end: u64) -> Option<u64> {
	let max_pts = frames.iter().map(|frame| frame.timestamp.value()).max()?;
	end.checked_sub(max_pts).filter(|gap| *gap > 0)
}

/// One released frame's decode duration, as [`time_group`] times each: its own, else the gap from
/// its group's decode `cursor` to `next` in the same group, else, for a group's last frame, `tail`
/// or the catalog cadence, never past `next`.
pub(super) fn time_frame(
	frame: &Frame,
	next: Option<&Frame>,
	cursor: u64,
	tail: Option<u64>,
	cadence: Option<u64>,
	scale: moq_net::Timescale,
	fallback: Duration,
) -> Result<Timestamp> {
	let gap = next
		.and_then(|frame| frame.decode)
		.map(|decode| decode.value().saturating_sub(cursor).max(1));
	Ok(match frame.duration.filter(|time| !time.is_zero()) {
		Some(duration) => duration,
		None if next.is_some_and(|frame| !frame.keyframe) => Timestamp::new(gap.ok_or(Error::PtsOverflow)?, scale)?,
		None => {
			let ticks = if let Some(tail) = tail {
				tail
			} else {
				let fallback = fallback_duration(fallback, scale).ok_or(Error::PtsOverflow)?;
				let ticks = u64::from(super::trun_duration(fallback, scale)?);
				let tail = cadence.map_or(ticks, |step| step.min(ticks));
				gap.map_or(tail, |gap| gap.min(tail))
			};
			Timestamp::new(ticks, scale)?
		}
	})
}

/// Encode a buffered run and wrap it with the metadata a segmenting consumer needs.
///
/// A fragment that starts at a sync sample must start after everything the track already
/// wrote. A keyframe presents after every frame decoded before it, so only a source that
/// went back in time breaks this, such as a resubscription replaying cached groups.
fn emit_fragment(
	name: &Name,
	track: &mut Fmp4Track,
	sequence_number: &mut u32,
	batch: Batch,
	successor: Option<&Frame>,
) -> Result<Cut> {
	let Batch {
		mut frames,
		independent,
	} = batch;
	apply_codec_durations(&mut frames, track.opus);
	// A run that starts or ends inside a GOP sees only part of its reordering.
	let partial = !independent || successor.is_some_and(|next| !next.keyframe);
	let run = if partial && frames.first().is_some_and(|frame| frame.decode.is_none()) && track.config.may_reorder() {
		Run::PartialGop
	} else {
		Run::Whole
	};
	let fallback = track.fallback(&frames, successor, run)?;
	if let Some(decode) = frames.first().and_then(|frame| frame.decode) {
		time_group(
			&mut frames,
			Some(decode.value().max(track.decode_end.unwrap_or_default())),
			successor,
			None,
			track.clock.cadence(),
			moq_net::Timescale::new(track.timescale)?,
			fallback,
		)?;
	}
	// Every audio sample is independently decodable, so every audio fragment is
	// independent; video is only when its buffer opened on a keyframe (a GOP boundary).
	let independent = !track.is_video || independent;
	if !track.is_video {
		for (index, frame) in frames.iter().enumerate() {
			track.observe(name, frame.timestamp, index == 0)?;
		}
	}
	let timescale = moq_net::Timescale::new(track.timescale)?;
	infer_missing_durations(&mut frames, successor, fallback, timescale, run)?;
	let duration = fragment_duration(&frames, fallback, timescale)?;
	let samples = frames.len() as u64;
	let data = encode_fragment(track, sequence_number, frames, independent)?;
	Ok(Cut {
		name: name.clone(),
		track_id: track.track_id,
		samples,
		fragment: Fragment {
			data,
			independent,
			duration,
		},
	})
}

/// Presentation duration of a fragment.
///
/// When every sample carries a duration (the CMAF case) the per-sample durations
/// tile the timeline, so their sum is exact. Legacy / LOC sources carry none, so
/// fall back to the presentation span plus one `default_frame` for the trailing
/// sample (which has no successor to bound it).
fn fragment_duration(frames: &[Frame], default_frame: Duration, timescale: moq_net::Timescale) -> Result<Duration> {
	if frames.is_empty() {
		return Ok(Duration::ZERO);
	}
	if frames
		.iter()
		.all(|f| f.duration.is_some_and(|duration| !duration.is_zero()))
	{
		// Sum output ticks before converting once, so per-sample nanosecond rounding cannot accumulate.
		let ticks = frames.iter().try_fold(0u64, |sum, frame| -> Result<u64> {
			let ticks = super::trun_duration(frame.duration.unwrap(), timescale)?;
			sum.checked_add(u64::from(ticks))
				.ok_or_else(|| moq_net::TimeOverflow.into())
		})?;
		return Ok(Timestamp::new(ticks, timescale)?.try_into()?);
	}
	let mut min = Duration::MAX;
	let mut max = Duration::ZERO;
	for f in frames {
		let pts = Duration::try_from(f.timestamp)?;
		min = min.min(pts);
		max = max.max(pts);
	}
	Ok((max - min) + default_frame)
}

/// Fill in the durations the codec states outright, before anything has to be inferred
/// from a neighbouring frame.
///
/// Opus packets carry their duration in the TOC byte (at 48 kHz), so an Opus track never
/// has to look at its neighbours at all -- which matters most at a group boundary, where
/// the neighbour is off limits (see [`infer_missing_durations`]) and the fallback would
/// otherwise mis-time every packet of a one-packet-per-group audio track.
pub(crate) fn apply_codec_durations(frames: &mut [Frame], opus: bool) {
	if !opus {
		return;
	}
	for frame in frames {
		if frame.duration.is_none() {
			frame.duration = crate::codec::opus::packet_samples(&frame.payload)
				.and_then(|samples| Timestamp::from_scale(samples as u64, 48_000).ok());
		}
	}
}

/// Fill in the duration of every remaining frame from the timestamp of the frame that
/// follows it, as long as that frame is in the same group.
///
/// The gap between two frames is only a duration while they sit on one continuous
/// timeline, and a group boundary is where that stops holding. Groups are independently
/// decodable, so a publisher may pause and resume across one (moq-boy keeps its PTS on a
/// clock that runs through the pause), a subscriber may join mid-stream or skip to a
/// newer group, and a fetch may span a hole. Consecutive sequence numbers do not rule any
/// of that out, so the gap across a boundary is treated as a discontinuity, never a
/// duration. Reading it as one makes a single sample last as long as the gap: a recording
/// that woke a paused publisher got a 2405 second video sample, whose `EXTINF` put the HLS
/// video timeline 9620 seconds ahead of audio and stalled the player outright.
///
/// The last frame before a boundary falls back to `default_frame` (the catalog framerate /
/// sample rate, or in [`Export`] the spacing of the frames before it when the catalog has
/// none), which is what the gap works out to anyway on a continuous constant-rate source --
/// the two answers only diverge when there IS a gap.
///
/// The publisher is the one that actually knows where its group's content ends, and
/// [`Producer::cut`](crate::container::Producer::cut) is how it says so: the durations it
/// writes arrive already set and are left alone here.
///
/// Frames arrive in decode order, so a gap is a decode duration only when presentation order
/// matches it. A run whose timestamps go backwards is reordered video, and every frame takes
/// the catalog cadence. A [`Run::PartialGop`] cannot rule reordering out from its own frames,
/// since the B-frames that would reveal it may sit in a neighbouring run, so no gap there may
/// exceed the cadence: in reordered video the gap to the next frame decoded spans the frames
/// decoded after it, and a longer duration would push the decode timeline past the next GOP.
pub(crate) fn infer_missing_durations(
	frames: &mut [Frame],
	successor: Option<&Frame>,
	default_frame: Duration,
	timescale: moq_net::Timescale,
	run: Run,
) -> Result<()> {
	let infer_from_pts = pts_monotonic(frames, successor);
	let cadence = fallback_duration(default_frame, timescale);

	for i in 0..frames.len() {
		let successor = infer_from_pts
			.then(|| duration_bound(frames, successor, i))
			.flatten()
			.cloned();
		let stated = frames[i].duration.is_some_and(|duration| !duration.is_zero());
		infer_missing_duration(&mut frames[i], successor.as_ref(), default_frame, timescale)?;
		if run == Run::PartialGop
			&& !stated
			&& let (Some(inferred), Some(cadence)) = (frames[i].duration, cadence)
			&& let (Some(longer), Some(shorter)) = (crate::container::time(inferred), crate::container::time(cadence))
			&& longer > shorter
		{
			frames[i].duration = Some(cadence);
		}
	}

	Ok(())
}

/// How much of its reordering a run of frames passed to [`infer_missing_durations`] shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Run {
	/// Whole GOPs, or media that presents in decode order, so its own timestamps show
	/// whether it is reordered.
	Whole,
	/// Video that may reorder, cut inside a GOP, whose reordering may only show in a
	/// neighbouring run.
	PartialGop,
}

/// Infer one frame's duration from a known same-group successor, else the catalog cadence.
pub(crate) fn infer_missing_duration(
	frame: &mut Frame,
	successor: Option<&Frame>,
	default_frame: Duration,
	timescale: moq_net::Timescale,
) -> Result<()> {
	if frame.duration.is_some_and(|duration| !duration.is_zero()) {
		return Ok(());
	}

	frame.duration = match successor {
		Some(next) => timestamp_gap(frame.timestamp, next.timestamp, timescale)?,
		None => None,
	}
	.or_else(|| fallback_duration(default_frame, timescale))
	.filter(|duration| !duration.is_zero());
	Ok(())
}

/// Snap floating-point catalog cadence to an output tick only when the mismatch is no more
/// than the nanosecond precision used by `Duration`.
pub(super) fn fallback_duration(default_frame: Duration, timescale: moq_net::Timescale) -> Option<Timestamp> {
	if let Some(ticks) = super::rounded_duration_ticks(default_frame, timescale.as_u64()) {
		Timestamp::new(ticks, timescale).ok()
	} else {
		Timestamp::try_from(default_frame).ok()
	}
}

/// Quantize two absolute instants at the output scale, then subtract their tick positions.
///
/// Quantizing endpoints instead of each gap independently carries fractional ticks forward:
/// a microsecond clock alternating 33,333 and 33,334 microsecond steps at 30 kHz produces
/// consecutive 1,000-tick samples instead of either drifting or failing as inexact.
///
/// `None` when `end` does not land on a later tick: a backwards gap, or two instants this
/// scale cannot tell apart, which time nothing just as a repeated timestamp does.
pub(super) fn timestamp_gap(
	start: Timestamp,
	end: Timestamp,
	timescale: moq_net::Timescale,
) -> Result<Option<Timestamp>> {
	let start_ticks = super::timestamp_ticks(start, timescale)?;
	let end_ticks = super::timestamp_ticks(end, timescale)?;
	match end_ticks.checked_sub(start_ticks) {
		Some(ticks) if ticks > 0 => Ok(Some(Timestamp::new(ticks, timescale)?)),
		_ => Ok(None),
	}
}

fn pts_monotonic(frames: &[Frame], successor: Option<&Frame>) -> bool {
	let frames_monotonic = frames.windows(2).all(|pair| pair[1].timestamp >= pair[0].timestamp);
	// Only a successor we'd actually read from gets a say: one in the next group bounds
	// nothing here, so a rewind across that boundary must not veto inference either.
	let successor_monotonic = match (frames.last(), successor.filter(|next| !next.keyframe)) {
		(Some(last), Some(successor)) => successor.timestamp >= last.timestamp,
		_ => true,
	};
	frames_monotonic && successor_monotonic
}

/// The frame that bounds `frames[index]`'s duration, or `None` when the only candidate is
/// in the next group.
///
/// Every group starts with a keyframe -- the wire may carry the flag, and
/// [`Consumer`](crate::container::Consumer) asserts it on each group's first frame
/// regardless -- so a keyframe is where a group boundary can be. Video only ever meets one
/// as the successor (a keyframe flushes the fragment before it can be appended), but audio
/// has no keyframe roll, so a boundary can also fall interior to `frames`; both land here.
fn duration_bound<'a>(frames: &'a [Frame], successor: Option<&'a Frame>, index: usize) -> Option<&'a Frame> {
	frames.get(index + 1).or(successor).filter(|next| !next.keyframe)
}

pub(crate) fn catalog_timescale_video(config: &VideoConfig) -> Result<u64> {
	Ok(match &config.container {
		Container::Cmaf { init, .. } => {
			parse_timescale_from_init(init).unwrap_or_else(|_| crate::container::fmp4::default_video_timescale(config))
		}
		Container::Loc | Container::Legacy | Container::Raw | Container::Cts => {
			crate::container::fmp4::default_video_timescale(config)
		}
		other => return Err(crate::Error::unsupported_container(other)),
	})
}

pub(crate) fn catalog_timescale_audio(config: &hang::catalog::AudioConfig) -> Result<u64> {
	Ok(match &config.container {
		Container::Cmaf { init, .. } => parse_timescale_from_init(init).unwrap_or(config.sample_rate as u64),
		Container::Loc | Container::Legacy | Container::Raw | Container::Cts => config.sample_rate as u64,
		other => return Err(crate::Error::unsupported_container(other)),
	})
}

fn parse_timescale_from_init(init: &[u8]) -> Result<u64> {
	let mut cursor = std::io::Cursor::new(init);
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).map_err(crate::Error::mp4)? {
		if let mp4_atom::Any::Moov(moov) = atom {
			let trak = moov.trak.first().ok_or(Error::NoTracks)?;
			return Ok(trak.mdia.mdhd.timescale as u64);
		}
	}
	Err(Error::NoMoov.into())
}

#[cfg(test)]
mod test;
