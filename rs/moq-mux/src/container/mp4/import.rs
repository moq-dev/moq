//! Importing an MP4 fed in chunks.

use std::collections::VecDeque;

use bytes::{Bytes, BytesMut};
use hang::catalog::{AudioConfig, Container, VideoConfig};
use moq_net::Timestamp;
use mp4_atom::Atom;

use super::index::{self, Allowance, Config, Declared, Presented, Presenter, Sample};
use crate::Result;
use crate::catalog::hang::CatalogExt;
use crate::container::Frame;
use crate::container::fmp4;
use crate::container::isobmff::{Captioned, Error};
use crate::container::rotation::Shared;

/// Imports an MP4, fed in chunks split anywhere, into a MoQ broadcast.
///
/// Each sample becomes one [`Legacy`](Container::Legacy) frame, as the fMP4 import unwraps a
/// fragment's, published once its bytes and edit decision are available, as
/// [`Sample`] describes. The tracks, samples, and times are those a [`Reader`](super::Reader)
/// indexes, and a track it skips is skipped here too. A fragmented file publishes the samples its
/// `moov` lists, as ffmpeg's `frag_keyframe` without `empty_moov` writes them, then each
/// fragment's. Across fragments an edit can retain pictures from the preceding keyframe
/// (up to 1024) or up to 16 reordered pictures at the end. H.264 and H.265 video
/// keeps its SEI and also publishes each embedded CEA-608 channel as a text track in presentation order.
///
/// A regular MP4 says where its samples lie only in its `moov`. With the `moov` first, as a file
/// written for streaming has it, each sample publishes as it arrives and the import holds no more
/// than the sample arriving. With the `moov` last, as most recorders leave it, the import holds the
/// media until the `moov` arrives, up to 64 MiB, and refuses more with
/// [`MediaBeforeMoov`](Error::MediaBeforeMoov). A [`Reader`](super::Reader) reads such a file
/// from a seekable source instead, seeking to the `moov`. The import walks the `moov`'s sample
/// tables as it publishes rather than indexing them, so a table of identical sizes, which costs the
/// `moov` nothing per sample, costs the import nothing either.
///
/// Samples are read in file order, so one that starts before the previous one ends, such as a track
/// stored out of decode order or two samples sharing bytes, is refused with
/// [`BackwardsDataOffset`](Error::BackwardsDataOffset). Each sample must also arrive before
/// the next `moof`, which a fragment's media follows, or it is refused with
/// [`SampleOutsideMedia`](Error::SampleOutsideMedia). An empty sample carries nothing and is
/// dropped where it is listed, wherever it points, and one larger than a frame holds, 32 MiB, is
/// refused before its bytes are held.
///
/// The catalog clock is anchored when the first sample is ready to publish, on the earliest sample
/// queued then, so a pause after the `moov` doesn't make the first frame late.
///
/// An audio group opens at the first audio sample at or after each of the first video track's
/// keyframes, so audio and video group alike. The import looks ahead in the video's tables for
/// keyframes as far as the `moov`'s size allows a size table to list samples, which covers a whole
/// regular file's video wherever its samples lie. A fragment's keyframes count once its `moof`
/// arrived, as in the fMP4 import, so audio in a fragment stored before the video fragment of the
/// same time joins the group before, and the next audio fragment opens the group the video's
/// keyframe started. Fragmented audio that pauses keeps the video keyframes from its last sample
/// on, up to 16 past those the other audio follows, and audio that resumes at a keyframe dropped
/// beyond those is refused with [`AudioBehindKeyframes`](Error::AudioBehindKeyframes) rather
/// than grouped wrongly, until it catches up to a keyframe still kept.
///
/// Audio in a file without video, before the video's first keyframe, or past the last picture the
/// video queued or listed, opens a group each second, each of eight frames at least, so a short
/// video beside long audio still leaves a late joiner near the live edge, wherever the file stores
/// the two.
pub struct Import<E: CatalogExt = ()> {
	broadcast: moq_net::broadcast::Producer,
	catalog: crate::catalog::Producer<E>,

	/// Held until the first sample is published, so the catalog is withheld until every rendition
	/// is in and its root `clock` is final.
	initial_reservation: Option<crate::catalog::Reserved<E>>,

	/// The file's timestamp base: the earliest sample queued when the first one is ready anchors
	/// it, and every sample shifts by its offset onto the catalog clock.
	timebase: crate::catalog::Timebase<E>,

	/// Whether input is still accepted.
	input: crate::container::Input,

	file: File,
}

/// The top-level boxes of an MP4, read as they arrive.
#[derive(Default)]
struct File {
	/// The file offset of the next input byte.
	position: u64,
	/// The box being read.
	body: Body,
	/// The media held for samples still to publish, by file offset.
	held: VecDeque<Held>,
	/// The media held before the `moov` arrived.
	pending: usize,
	/// Every track the `moov` declared, once it arrived.
	tracks: Option<Vec<Output>>,
	/// The `moov`'s `mvex`, whose defaults the fragments of a track it skips take.
	trex: mp4_atom::Moov,
	/// Where the last sample read ends in the file, including undecided pictures.
	consumed: u64,
	/// The first video track, whose keyframes audio groups follow.
	video: Option<usize>,
	/// What the `moov` still allows its tables to list that no media byte bounds.
	allowance: Allowance,
	/// The most samples a track queues looking ahead for keyframes.
	lookahead: usize,
}

/// What the importer does with the box being read.
enum Body {
	/// Read a box header, of which these bytes arrived.
	Header(Vec<u8>),
	/// Hold a `moov` or `moof` that starts at file offset `start`, header included, until its `size`
	/// bytes arrived.
	Metadata {
		kind: mp4_atom::FourCC,
		start: u64,
		data: Vec<u8>,
		size: usize,
	},
	/// Hold media for samples, until the file offset where the box ends or the end of the input.
	Media(Option<u64>),
	/// Discard the box, which ends at this file offset or with the input.
	Skip(Option<u64>),
}

impl Default for Body {
	fn default() -> Self {
		Self::Header(Vec::new())
	}
}

/// Media bytes held from file offset `start`.
struct Held {
	start: u64,
	data: BytesMut,
}

impl Held {
	fn end(&self) -> u64 {
		self.start + self.data.len() as u64
	}
}

/// The most samples each track queues before the first one publishes, so the clock anchors on the
/// earliest even when a picture decoding after the first keyframe presents before it.
const ANCHOR_DEPTH: usize = 16;

/// One published track and the samples it has still to publish.
struct Output {
	media: Media,
	/// The samples its tables and fragments list, before its edit list.
	declared: Declared,
	presenter: Presenter,
	/// The samples to publish, in decode order. Empty only once its tables and fragments listed
	/// none more.
	samples: VecDeque<Sample>,
	/// Bytes already read for the prefix of the presenter's undecided pictures. Once
	/// released, those pictures lead `samples` until these bytes have been published.
	saved: VecDeque<Bytes>,
	/// Whether this is the video track audio groups follow, which notes its keyframes.
	followed: bool,
	/// The keyframes of a followed track, as each presents, from the latest at or before the
	/// earliest audio still to publish or to resume.
	keyframes: VecDeque<Timestamp>,
	/// Where the latest any sample of a followed track queued so far stops presenting, its
	/// presentation time plus its duration when the file gives one. Audio from there on has no
	/// video to group with.
	reached: Option<Timestamp>,
	/// The earliest video keyframe past an audio track's last sample, dropped while the track
	/// paused, until it publishes a sample at or after a keyframe still kept. Resuming at or
	/// after it, the track can't tell which group it belongs to.
	missed: Option<Timestamp>,
	/// The video keyframe an audio track's open group follows.
	follows: Option<Timestamp>,
	/// When an audio track's last published sample presents, which a later sample of it presents
	/// at or after.
	last: Option<Timestamp>,
	/// Where an audio track's open group starts, and the frames it holds.
	group: Option<(Timestamp, u32)>,
}

impl Output {
	/// Walk the next sample listed through the edit list, queueing what it presents, and return
	/// whether one was listed. A sample the edit list drops costs `allowance` unless its table or
	/// fragment paid for it already, as all but a table of one non-zero size do. An empty sample,
	/// which the edit list drops whatever its offset says, opens no group and anchors no clock.
	///
	/// A sample larger than a frame holds is refused as it is queued, before any of its bytes are
	/// held.
	fn pull(&mut self, allowance: &mut Allowance) -> Result<bool> {
		let Some(raw) = self.declared.next(None)? else {
			return Ok(false);
		};
		let queued = self.samples.len();
		if self.presenter.replaces_preroll(raw) {
			self.saved.clear();
		}
		let presented = self.presenter.present(raw, &mut self.samples)?;
		// Reaching either picture bound can discard the entire undecided prefix.
		if self.samples.is_empty() && self.presenter.undecided().is_empty() {
			self.saved.clear();
		}
		match presented {
			Presented::Ended => {
				// Nothing listed later presents, so a long fragmented stream holds none of it.
				self.declared.clear();
				return Ok(false);
			}
			Presented::Skipped if !raw.charged => allowance.take(1)?,
			Presented::Kept | Presented::Skipped => {}
		}
		if self
			.samples
			.range(queued..)
			.any(|sample| sample.size as usize > fmp4::MAX_HELD_BYTES)
		{
			return Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into());
		}
		if self.followed {
			let timescale = self.declared.timescale;
			for sample in self.samples.range(queued..) {
				if sample.keyframe {
					self.keyframes.push_back(sample.timestamp(timescale)?);
				}
				let end = sample
					.pts
					.checked_add(u64::from(sample.duration))
					.ok_or(Error::PtsOverflow)?;
				let end = Timestamp::new(end, timescale)?;
				if self.reached.is_none_or(|reached| at_or_before(reached, end)) {
					self.reached = Some(end);
				}
			}
		}
		Ok(true)
	}

	/// Pull samples until `depth` are queued or none more is listed.
	fn fill(&mut self, depth: usize, allowance: &mut Allowance) -> Result<()> {
		while self.samples.len() < depth && self.pull(allowance)? {}
		if self.samples.is_empty()
			&& self
				.presenter
				.undecided()
				.iter()
				.skip(self.saved.len())
				.any(|sample| sample.size as usize > fmp4::MAX_HELD_BYTES)
		{
			return Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into());
		}
		Ok(())
	}

	/// Pull samples until one queued presents after `until`, past which no keyframe at or before it
	/// follows, until `limit` are queued, or none more is listed.
	fn reach(&mut self, until: Timestamp, limit: usize, allowance: &mut Allowance) -> Result<()> {
		let timescale = self.declared.timescale;
		while self.samples.len() < limit
			&& self
				.samples
				.back()
				.is_none_or(|last| last.timestamp(timescale).is_ok_and(|last| at_or_before(last, until)))
			&& self.pull(allowance)?
		{}
		Ok(())
	}

	/// When the earliest sample still to publish presents, or `None` with none queued.
	fn earliest(&self) -> Option<Timestamp> {
		let timescale = self.declared.timescale;
		self.samples
			.iter()
			.filter_map(|sample| sample.timestamp(timescale).ok())
			.reduce(|a, b| if at_or_before(a, b) { a } else { b })
	}
}

/// Whether `a` presents at or before `b`, compared as instants. [`Timestamp`]'s own ordering
/// breaks a tie between two scales by the scale, which would place an audio frame starting
/// exactly on a video keyframe before it.
fn at_or_before(a: Timestamp, b: Timestamp) -> bool {
	match (a.scale(), b.scale()) {
		(Some(left), Some(right)) => {
			u128::from(a.value()) * u128::from(right.as_u64()) <= u128::from(b.value()) * u128::from(left.as_u64())
		}
		_ => false,
	}
}

/// The most video keyframes kept for paused audio to resume behind, past those queued audio
/// follows. Audio resuming behind all of them, at or past one dropped, is refused with
/// [`AudioBehindKeyframes`](Error::AudioBehindKeyframes).
const IDLE_KEYFRAMES: usize = 16;

/// How long an audio group spans without a video keyframe for the audio to follow.
const AUDIO_GROUP: std::time::Duration = std::time::Duration::from_secs(1);

/// The fewest frames an audio group holds without a video keyframe to follow, so tiny frames a
/// second apart cost no group per byte.
const AUDIO_GROUP_FRAMES: u32 = 8;

enum Media {
	Video(
		crate::container::Producer<crate::catalog::hang::Wire, VideoConfig>,
		Option<Box<Captioned>>,
	),
	Audio(crate::container::Producer<crate::catalog::hang::Wire, AudioConfig>),
}

impl Media {
	/// Whether no group is open, so the next frame opens one.
	fn needs_keyframe(&self) -> bool {
		match self {
			Self::Video(track, _) => track.needs_keyframe(),
			Self::Audio(track) => track.needs_keyframe(),
		}
	}

	/// Record a frame's reorder delay, which the catalog's jitter covers.
	fn reorder(&mut self, delay: std::time::Duration) {
		match self {
			Self::Video(track, _) => track.reorder(delay),
			Self::Audio(track) => track.reorder(delay),
		}
	}

	/// What the track presented so far.
	fn reach(&self) -> crate::catalog::Reach {
		match self {
			Self::Video(track, _) => track.reach(),
			Self::Audio(track) => track.reach(),
		}
	}

	/// End the track, after all that the `file` presented.
	fn end(&mut self, file: &crate::catalog::Reach) -> Result<()> {
		match self {
			Self::Video(track, captions) => {
				track.until(file);
				if let Some(source) = captions {
					source.captions.end(track.reach().span().end);
				}
				track.end()
			}
			Self::Audio(track) => {
				track.until(file);
				track.end()
			}
		}
	}
}

/// The size of a box header that starts with `header`: 16 bytes with a 64-bit size, else 8.
fn header_len(header: &[u8]) -> usize {
	match header.get(..4) {
		Some([0, 0, 0, 1]) => 16,
		_ => 8,
	}
}

impl<E: CatalogExt> Import<E> {
	/// Import a byte stream into the broadcast using its reserved catalog producer.
	pub fn new(broadcast: moq_net::broadcast::Producer, reserved: crate::catalog::Reserved<E>) -> Self {
		let catalog = reserved.producer();
		Self {
			broadcast,
			timebase: catalog.timebase(),
			catalog,
			initial_reservation: Some(reserved),
			input: crate::container::Input::Open,
			file: File::default(),
		}
	}

	/// Shift this input's timestamps through `timebase`, a timestamp base of the catalog `reserved`
	/// belongs to, instead of a fresh one: importers of one source share its offset.
	///
	/// Set it before the first [`decode`](Self::decode), which may anchor the timebase.
	pub fn with_timebase(mut self, timebase: crate::catalog::Timebase<E>) -> Self {
		self.timebase = timebase;
		self
	}

	/// Parse `data`, a chunk of the file split anywhere.
	///
	/// A refused chunk fails the import: later input is refused with the same error, and
	/// [`finish`](Self::finish) returns the same error and drops the tracks unfinished.
	pub fn decode(&mut self, data: &[u8]) -> Result<()> {
		self.input.check()?;
		let result = self.drain(data);
		if let Err(err) = &result {
			self.input = crate::container::Input::Refused(err.clone());
		}
		result
	}

	fn drain(&mut self, mut data: &[u8]) -> Result<()> {
		while !data.is_empty() {
			let file = &mut self.file;
			match &mut file.body {
				Body::Header(header) => {
					let count = (header_len(header) - header.len()).min(data.len());
					header.extend_from_slice(&data[..count]);
					data = &data[count..];
					file.position += count as u64;
					// The first 8 bytes may say that 8 more hold the size.
					if header.len() == header_len(header) {
						let header = std::mem::take(header);
						file.begin(&header)?;
					}
				}
				Body::Metadata {
					kind,
					start,
					data: held,
					size,
				} => {
					let count = (*size - held.len()).min(data.len());
					held.extend_from_slice(&data[..count]);
					data = &data[count..];
					file.position += count as u64;
					if held.len() == *size {
						let (kind, start, held) = (*kind, *start, std::mem::take(held));
						file.body = Body::default();
						match kind {
							mp4_atom::Moov::KIND => self.init(held)?,
							_ => self.fragment(start, &held)?,
						}
					}
				}
				Body::Media(end) | Body::Skip(end) => {
					let end = *end;
					let media = matches!(file.body, Body::Media(_));
					let start = file.position;
					let mut count = match end {
						Some(end) => usize::try_from(end - start).unwrap_or(usize::MAX).min(data.len()),
						None => data.len(),
					};
					// After the moov, take media up to the end of the next sample to publish, so a
					// large write is held a sample at a time rather than whole.
					if media && let Some(next) = file.next_end().filter(|&next| next > start) {
						count = count.min(usize::try_from(next - start).unwrap_or(usize::MAX));
					}
					let (bytes, rest) = data.split_at(count);
					data = rest;
					file.position += count as u64;
					if file.body.ended(file.position) {
						file.body = Body::default();
					}
					if media {
						file.hold(start, bytes)?;
						self.publish()?;
					}
				}
			}
		}
		Ok(())
	}

	/// Read the `moov`, header included: declare its tracks and publish the media already held.
	fn init(&mut self, data: Vec<u8>) -> Result<()> {
		let len = data.len() as u64;
		let mut moov = index::decode_moov(data)?;
		if moov.atom.trak.len() > fmp4::MAX_TRACKS {
			return Err(Error::TooManyTracks(moov.atom.trak.len()).into());
		}
		let reserved = self.initial_reservation.clone().ok_or(crate::Error::Finished)?;

		// The tables may list one sample no media byte bounds per byte of the moov past a small
		// base: a sample costs its size table at least four bytes, unless every sample has the
		// same size, and then only an empty one is charged.
		let mut allowance = Allowance(len + fmp4::FRAGMENT_SAMPLE_BASE);
		let (declared, skipped) = index::declare(&mut moov, &mut allowance, None)?;
		// A file with nothing to publish says why its tracks were skipped.
		if declared.is_empty()
			&& let Some(skipped) = skipped.into_iter().next()
		{
			return Err(skipped.error);
		}
		// The rotation goes first, so no catalog lists a track without it.
		let videos = declared
			.iter()
			.filter(|track| matches!(track.config, Config::Video(_)))
			.map(|track| &moov.atom.trak[track.index]);
		Shared::from_traks(videos)?.publish(&mut self.catalog)?;
		let video = declared
			.iter()
			.position(|track| matches!(track.config, Config::Video(_)));
		let mut tracks = Vec::new();
		for (index, declared) in declared.into_iter().enumerate() {
			let (suffix, kind, priority) = match &declared.config {
				Config::Video(_) => (".mp4-v", crate::container::Kind::Video, hang::catalog::PRIORITY.video),
				Config::Audio(_) => (".mp4-a", crate::container::Kind::Audio, hang::catalog::PRIORITY.audio),
			};
			let output = self.broadcast.unique_track(suffix, self.catalog.track_info(priority));
			let wire = crate::catalog::hang::Wire::new(&Container::Legacy, kind)?;
			let media = match declared.config.clone() {
				Config::Video(config) => Media::Video(
					reserved.video(output, wire, config)?,
					Captioned::new(&moov.atom.trak[declared.index], &self.catalog),
				),
				Config::Audio(config) => Media::Audio(reserved.audio(output, wire, config)?),
			};
			let mut output = Output {
				media,
				presenter: Presenter::new(declared.edit),
				declared,
				samples: VecDeque::new(),
				saved: VecDeque::new(),
				followed: video == Some(index),
				keyframes: VecDeque::new(),
				reached: None,
				missed: None,
				follows: None,
				last: None,
				group: None,
			};
			output.fill(1, &mut allowance)?;
			tracks.push(output);
		}

		// Without a sample to publish, nothing anchors the clock, so publish the track set now.
		// A fragmented file's first sample still anchors it.
		if moov.atom.mvex.is_none() && tracks.iter().all(|track| track.samples.is_empty()) {
			self.initial_reservation = None;
		}
		let file = &mut self.file;
		file.video = video;
		file.allowance = allowance;
		file.lookahead = usize::try_from(len / 4 + fmp4::FRAGMENT_SAMPLE_BASE).unwrap_or(usize::MAX);
		file.trex = mp4_atom::Moov {
			mvex: moov.atom.mvex,
			..Default::default()
		};
		file.tracks = Some(tracks);
		file.trim();
		self.publish()
	}

	/// Read a `moof` that starts at file offset `start`, header included, and queue its samples.
	fn fragment(&mut self, start: u64, data: &[u8]) -> Result<()> {
		let moof = index::decode_moof(data)?;
		let file = &mut self.file;
		let Some(tracks) = &mut file.tracks else {
			return Err(Error::NoMoov.into());
		};
		// A fragment's media follows it, so a sample listed earlier that has not arrived lies
		// elsewhere. Holding it would let fragments pointing past their media queue samples
		// without end.
		if let Some((_, sample)) = next(tracks) {
			return Err(Error::SampleOutsideMedia {
				offset: sample.offset,
				size: sample.size,
			}
			.into());
		}
		let mut allowance = Allowance(data.len() as u64 + fmp4::FRAGMENT_SAMPLE_BASE);
		index::fragment(
			&moof,
			start,
			&file.trex,
			None,
			&mut allowance,
			tracks.iter_mut().map(|track| &mut track.declared),
		)?;
		for track in tracks.iter_mut() {
			track.fill(1, &mut file.allowance)?;
		}
		self.publish()
	}

	/// Read samples in file order and publish each once its edit decision is known.
	fn publish(&mut self) -> Result<()> {
		let file = &mut self.file;
		let Some(tracks) = &mut file.tracks else {
			return Ok(());
		};
		while let Some((index, sample)) = next(tracks) {
			let track = &mut tracks[index];
			let payload = if !track.samples.is_empty()
				&& let Some(payload) = track.saved.pop_front()
			{
				payload
			} else {
				if sample.offset < file.consumed {
					return Err(Error::BackwardsDataOffset.into());
				}
				let end = sample
					.offset
					.checked_add(u64::from(sample.size))
					.ok_or(Error::InvalidDataOffset)?;
				if end > file.position {
					break;
				}
				file.consumed = end;
				// The held media is in file order, without overlaps.
				let at = file.held.partition_point(|held| held.end() <= sample.offset);
				let held = file
					.held
					.get(at)
					.filter(|held| held.start <= sample.offset && end <= held.end())
					.ok_or(Error::SampleOutsideMedia {
						offset: sample.offset,
						size: sample.size,
					})?;
				let start = (sample.offset - held.start) as usize;
				let payload = Bytes::copy_from_slice(&held.data[start..start + sample.size as usize]);

				if track.samples.is_empty() {
					track.saved.push_back(payload);
					continue;
				}
				payload
			};
			// The first sample is ready, so anchor the clock now rather than when the moov arrived,
			// on the earliest sample queued: a picture decoding after the first keyframe may present
			// before it.
			if self.timebase.offset().is_none() {
				for track in tracks.iter_mut() {
					track.fill(ANCHOR_DEPTH, &mut file.allowance)?;
				}
				let earliest = tracks
					.iter()
					.filter_map(Output::earliest)
					.reduce(|a, b| if at_or_before(a, b) { a } else { b });
				if let Some(earliest) = earliest {
					self.timebase.anchor(earliest)?;
				}
			}
			let track = &mut tracks[index];
			track.samples.pop_front();
			track.fill(1, &mut file.allowance)?;
			let timescale = track.declared.timescale;
			let source = sample.timestamp(timescale)?;
			let timestamp = self.timebase.shift(source)?;
			self.initial_reservation = None;
			let duration = match sample.duration {
				0 => None,
				duration => Some(Timestamp::new(u64::from(duration), timescale)?),
			};
			let keyframe = match (&track.media, file.video) {
				(Media::Video(..), _) => sample.keyframe,
				(Media::Audio(_), video) => {
					// The video keyframe the sample follows, `None` before the video's first one or in a
					// file without video, and whether no video queued or listed presents after it.
					let (follows, exhausted) = match video {
						Some(video) => {
							tracks[video].reach(source, file.lookahead, &mut file.allowance)?;
							let followed = &tracks[video];
							let keyframes = &followed.keyframes;
							let passed = keyframes.partition_point(|keyframe| at_or_before(*keyframe, source));
							let latest = passed.checked_sub(1).map(|at| keyframes[at]);
							// Judged by when the video presents rather than by what it has queued: video
							// stored after the audio is still queued past its end, and video stored before
							// it, as a fragment stores it, has published the rest of its group. A picture
							// of unknown duration ends where it starts, so audio on its instant is past it.
							let exhausted = passed == keyframes.len()
								&& followed.reached.is_none_or(|reached| at_or_before(reached, source));
							let track = &mut tracks[index];
							let follows = match latest {
								// It caught up to a keyframe still kept.
								Some(_) => {
									track.missed = None;
									latest
								}
								// The keyframe it follows was dropped, so which group it belongs to is
								// unknown.
								None if track.missed.is_some_and(|missed| at_or_before(missed, source)) => {
									return Err(Error::AudioBehindKeyframes.into());
								}
								// Audio resuming before the first keyframe dropped after its last sample
								// stays in the group it paused in.
								None => track.follows,
							};
							(follows, exhausted)
						}
						None => (None, true),
					};
					let track = &mut tracks[index];
					let spanned = |start| match (crate::container::time(start), crate::container::time(timestamp)) {
						(Some(start), Some(at)) => at.saturating_sub(start) >= AUDIO_GROUP,
						_ => false,
					};
					// An audio group opens at the first sample at or after each video keyframe. Before
					// the first, and past the last once the video has no more, it opens as in a file
					// without video.
					let opens = track.media.needs_keyframe()
						|| match follows {
							Some(_) if follows != track.follows => true,
							Some(_) if !exhausted => false,
							_ => track
								.group
								.is_none_or(|(start, frames)| frames >= AUDIO_GROUP_FRAMES && spanned(start)),
						};
					if follows.is_some() {
						track.follows = follows;
					}
					match &mut track.group {
						Some((_, frames)) if !opens => *frames += 1,
						group => *group = Some((timestamp, 1)),
					}
					track.last = Some(source);
					opens
				}
			};
			let track = &mut tracks[index];
			// Legacy frames carry no decode time, so the producer is told how far a B-frame
			// presents after it decodes. Nothing presents before the edit's start, so a picture
			// decoding earlier, such as one opening the presentation before the start, waits only
			// from there.
			let decodes = i128::from(sample.dts).max(i128::from(track.declared.edit.presentation_start()));
			if let Ok(delay) = u64::try_from(i128::from(sample.pts) - decodes)
				&& delay > 0
			{
				track.media.reorder(Timestamp::new(delay, timescale)?.try_into()?);
			}
			let frame = Frame {
				timestamp,
				decode: None,
				duration,
				payload,
				keyframe,
			};
			match &mut track.media {
				Media::Audio(output) => output.write(frame)?,
				Media::Video(output, captions) => {
					if let Some(source) = captions {
						source.scanner.push(&frame.payload);
					}
					output.write(frame)?;
					if let Some(source) = captions {
						// An edit can place the first decode before the start of the timeline.
						let decode = Timestamp::new(sample.dts.max(0) as u64, timescale)
							.ok()
							.and_then(|dts| self.timebase.shift(dts).ok());
						source
							.captions
							.push(timestamp, decode, keyframe, source.scanner.finish());
					}
				}
			}
		}
		file.trim();
		Ok(())
	}

	/// Finish every track and return the [`Finished`] import.
	///
	/// Input that ends before the `moov`, inside it or a `moof`, or before a sample they list is
	/// refused. On truncation or a refused [`decode`](Self::decode), this returns the error
	/// and drops the tracks unfinished so readers can distinguish an incomplete file.
	pub fn finish(self) -> Result<Finished<E>> {
		self.input.check()?;
		self.complete()?;
		self.finish_tracks()
	}

	/// Finish at the last decoded sample while cooperatively stopping an import.
	///
	/// This skips full-file validation, so unread indexed samples and an incomplete box are
	/// accepted. Every track already declared by the `moov` ends cleanly, and no group is aborted.
	pub fn finish_partial(self) -> Result<Finished<E>> {
		self.input.check()?;
		self.finish_tracks()
	}

	fn finish_tracks(mut self) -> Result<Finished<E>> {
		self.initial_reservation = None;
		let batch = self.catalog.batch();
		let mut file = crate::catalog::Reach::default();
		for track in self.file.tracks.iter().flatten() {
			file.merge(&track.media.reach());
		}
		for track in self.file.tracks.iter_mut().flatten() {
			track.media.end(&file)?;
		}
		drop(batch);
		let tracks = self
			.file
			.tracks
			.take()
			.into_iter()
			.flatten()
			.map(|track| track.media)
			.collect();
		Ok(Finished {
			_broadcast: self.broadcast.clone(),
			_catalog: self.catalog.clone(),
			_tracks: tracks,
		})
	}

	/// Check that the input held the whole file: its `moov`, and every sample listed.
	fn complete(&self) -> Result<()> {
		let file = &self.file;
		match &file.body {
			Body::Metadata { kind, .. } => return Err(Error::BoxPastEnd(kind.to_string()).into()),
			Body::Header(header) if !header.is_empty() => {
				// A header cut inside its 64-bit size already names its box.
				let kind = header
					.get(4..8)
					.map(|kind| mp4_atom::FourCC::new(kind.try_into().expect("four bytes")));
				if let Some(kind @ (mp4_atom::Moov::KIND | mp4_atom::Moof::KIND)) = kind {
					return Err(Error::BoxPastEnd(kind.to_string()).into());
				}
				tracing::debug!(bytes = header.len(), "skipping the bytes after the last box");
			}
			_ => {}
		}
		let tracks = file.tracks.as_ref().ok_or(Error::NoMoov)?;
		match next(tracks) {
			Some((_, sample)) => Err(Error::SampleOutsideMedia {
				offset: sample.offset,
				size: sample.size,
			}
			.into()),
			None => Ok(()),
		}
	}
}

impl File {
	/// Start the box whose whole `header` arrived.
	fn begin(&mut self, header: &[u8]) -> Result<()> {
		let kind = mp4_atom::FourCC::new(&[header[4], header[5], header[6], header[7]]);
		let total = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
			0 => None,
			1 => Some(u64::from_be_bytes(header[8..16].try_into().expect("eight bytes"))),
			size => Some(u64::from(size)),
		};
		// The body's size, or `None` for a box running to the end of the file.
		let body = match total {
			Some(total) => Some(
				total
					.checked_sub(header.len() as u64)
					.ok_or(Error::mp4(mp4_atom::Error::InvalidSize))?,
			),
			None => None,
		};
		let end = body.map(|body| self.position.saturating_add(body));
		let start = self.position - header.len() as u64;
		self.body = match kind {
			mp4_atom::Moov::KIND | mp4_atom::Moof::KIND => {
				if kind == mp4_atom::Moov::KIND && self.tracks.is_some() {
					return Err(Error::DuplicateMoov.into());
				}
				let total = total.ok_or(Error::mp4(mp4_atom::Error::InvalidSize))?;
				let limit = match kind {
					mp4_atom::Moov::KIND => fmp4::MAX_MOOV_BYTES,
					_ => fmp4::MAX_METADATA_BYTES as u64,
				};
				if total > limit {
					return Err(match kind {
						mp4_atom::Moov::KIND => Error::MoovTooLarge(total),
						_ => Error::MetadataTooLarge {
							kind: kind.to_string(),
							size: usize::try_from(total).unwrap_or(usize::MAX),
						},
					}
					.into());
				}
				// Grown as it arrives, so a header alone allocates nothing it declares.
				Body::Metadata {
					kind,
					start,
					data: header.to_vec(),
					size: total as usize,
				}
			}
			mp4_atom::Mdat::KIND => Body::Media(end),
			_ => Body::Skip(end),
		};
		if self.body.ended(self.position) {
			self.body = Body::default();
		}
		Ok(())
	}

	/// Hold the media in `bytes`, which start at file offset `start`, for the samples to publish.
	fn hold(&mut self, start: u64, bytes: &[u8]) -> Result<()> {
		let (start, bytes) = match &self.tracks {
			// Before the moov, any of it may be a sample.
			None => {
				self.pending += bytes.len();
				if self.pending > fmp4::MAX_PENDING_BYTES {
					return Err(Error::MediaBeforeMoov.into());
				}
				(start, bytes)
			}
			// After it, only what the next sample or a later one takes.
			Some(tracks) => match next(tracks) {
				Some((_, sample)) => {
					let floor = sample.offset;
					let skip = usize::try_from(floor.saturating_sub(start)).unwrap_or(usize::MAX);
					match bytes.get(skip..) {
						Some(bytes) => (start.max(floor), bytes),
						None => return Ok(()),
					}
				}
				None => return Ok(()),
			},
		};
		if bytes.is_empty() {
			return Ok(());
		}
		match self.held.back_mut() {
			Some(last) if last.end() == start => last.data.extend_from_slice(bytes),
			_ => self.held.push_back(Held {
				start,
				data: BytesMut::from(bytes),
			}),
		}
		Ok(())
	}

	/// Where the next sample to publish ends in the file, once the `moov` arrived.
	fn next_end(&self) -> Option<u64> {
		let tracks = self.tracks.as_ref()?;
		let (_, sample) = next(tracks)?;
		Some(sample.offset.saturating_add(u64::from(sample.size)))
	}

	/// Drop the held media before the next sample to publish, which no later one takes, and the
	/// keyframes no audio sample still to publish follows.
	fn trim(&mut self) {
		let Some(tracks) = &mut self.tracks else {
			return;
		};
		let floor = next(tracks).map_or(u64::MAX, |(_, sample)| sample.offset);
		while let Some(held) = self.held.front_mut() {
			if held.end() <= floor {
				self.held.pop_front();
				continue;
			}
			if held.start < floor {
				let _ = held.data.split_to((floor - held.start) as usize);
				held.start = floor;
			}
			break;
		}

		// An audio sample follows the latest keyframe at or before it, so only the latest one at or
		// before the earliest audio still to publish, and those after it, are still read. Audio
		// with nothing queued resumes with a later fragment, if any, at or after its last sample,
		// so the keyframes from that one are kept for it, but no more than a few past those queued
		// audio follows, however long it stays away. Audio that resumes behind those is refused.
		let Some(video) = self.video else {
			return;
		};
		let earlier = |a: Option<Timestamp>, b: Timestamp| match a {
			Some(a) if at_or_before(a, b) => Some(a),
			_ => Some(b),
		};
		// The earliest audio queued, and the earliest paused audio resumes at, where `Some(None)`
		// is audio that hasn't started.
		let mut queued = None;
		let mut paused: Option<Option<Timestamp>> = None;
		for track in tracks.iter().filter(|track| matches!(track.media, Media::Audio(_))) {
			match track.samples.front() {
				Some(first) => {
					if let Ok(at) = first.timestamp(track.declared.timescale) {
						queued = earlier(queued, at);
					}
				}
				None => {
					paused = Some(match (paused, track.last) {
						(Some(None), _) | (_, None) => None,
						(Some(Some(at)), Some(last)) => earlier(Some(at), last),
						(None, Some(last)) => Some(last),
					})
				}
			}
		}
		let keyframes = &tracks[video].keyframes;
		let from = |at: Timestamp| {
			keyframes
				.partition_point(|keyframe| at_or_before(*keyframe, at))
				.saturating_sub(1)
		};
		let followed = queued.map_or(keyframes.len(), from);
		let needed = match paused {
			None => followed,
			Some(None) => 0,
			Some(Some(at)) => from(at).min(followed),
		};
		let stale = needed.max(followed.saturating_sub(IDLE_KEYFRAMES));
		if stale == 0 {
			return;
		}
		// Paused audio resuming before the first keyframe dropped after its last sample still
		// belongs to the group it paused in, so only that keyframe marks where its refusal starts.
		let missed: Vec<Option<Timestamp>> = tracks
			.iter()
			.map(|track| match track.media {
				Media::Audio(_) if track.samples.is_empty() => keyframes
					.range(..stale)
					.find(|keyframe| track.last.is_none_or(|last| !at_or_before(**keyframe, last)))
					.copied(),
				_ => None,
			})
			.collect();
		for (track, missed) in tracks.iter_mut().zip(missed) {
			if let Some(missed) = missed {
				track.missed.get_or_insert(missed);
			}
		}
		tracks[video].keyframes.drain(..stale);
	}
}

impl Body {
	/// Whether the box ended at file offset `position`.
	fn ended(&self, position: u64) -> bool {
		matches!(self, Self::Media(Some(end)) | Self::Skip(Some(end)) if *end <= position)
	}
}

/// Read in file order, including pictures whose edit decision awaits another fragment.
fn next(tracks: &[Output]) -> Option<(usize, Sample)> {
	tracks
		.iter()
		.enumerate()
		.filter_map(|(index, track)| {
			let sample = track
				.samples
				.front()
				.or_else(|| track.presenter.undecided().get(track.saved.len()))?;
			Some((index, *sample))
		})
		.min_by_key(|(_, sample)| sample.offset)
}

/// An MP4 import that [finished](Import::finish): every track has ended, and they can still be
/// read, but it takes no more input.
///
/// It holds the ended tracks and the broadcast and catalog handles that keep them reachable,
/// none of the parser's state. Dropping it retires the tracks and their catalog renditions, as
/// dropping the [`Import`] does.
///
/// ```compile_fail,E0599
/// # fn cannot_decode(mut import: moq_mux::container::mp4::Finished) {
/// import.decode(b"").unwrap();
/// # }
/// ```
#[must_use = "dropping it retires the tracks and their catalog renditions"]
pub struct Finished<E: CatalogExt = ()> {
	/// Held so the finished tracks stay reachable.
	_broadcast: moq_net::broadcast::Producer,
	_catalog: crate::catalog::Producer<E>,
	_tracks: Vec<Media>,
}

impl<E: CatalogExt> Drop for Import<E> {
	/// Drop each track unfinished, unless [`Import::finish`] ended it, with its HLS records:
	/// every track takes a fresh name, so nothing publishes it again.
	fn drop(&mut self) {
		drop(self.file.tracks.take());
	}
}

#[cfg(test)]
mod tests {
	mod captions;
	use std::io::Cursor;

	use mp4_atom::Encode;

	use super::super::index::tests::{SIZE, mdat, moov, stbl};
	use super::*;

	fn import() -> (Import, crate::catalog::Producer, moq_net::broadcast::Consumer) {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		(Import::new(broadcast, catalog.reserve()), catalog, consumer)
	}

	/// One published frame: its timestamp in microseconds, whether it opens a group, its bytes.
	type Published = (u128, bool, Bytes);

	/// Every frame the broadcast published, video renditions then audio, as a consumer reads them.
	async fn published(
		consumer: &moq_net::broadcast::Consumer,
		catalog: &crate::catalog::Producer,
	) -> Vec<Vec<Published>> {
		let snapshot = catalog.snapshot();
		let renditions = snapshot
			.video
			.renditions
			.iter()
			.map(|(name, config)| (name, crate::catalog::hang::Wire::try_from(config).unwrap()))
			.chain(
				snapshot
					.audio
					.renditions
					.iter()
					.map(|(name, config)| (name, crate::catalog::hang::Wire::try_from(config).unwrap())),
			);
		let mut out = Vec::new();
		for (name, container) in renditions {
			let replay = crate::container::test_util::within(std::time::Duration::from_secs(3600));
			let track = consumer.track(name).unwrap().subscribe(replay).await.unwrap();
			let mut reader = crate::container::Consumer::new(track, container);
			let mut frames = Vec::new();
			while let Some(frame) = kio::clock::timeout(std::time::Duration::from_secs(5), reader.read_frame())
				.await
				.expect("the import finished its tracks")
				.unwrap()
			{
				frames.push((frame.timestamp.as_micros().unwrap(), frame.keyframe, frame.payload));
			}
			out.push(frames);
		}
		out
	}

	/// What a [`Reader`](super::super::Reader) indexes in `data`, as [`published`] reads it back
	/// with the timeline starting at zero.
	fn indexed(data: &[u8]) -> Vec<Vec<Published>> {
		let mut reader = super::super::Reader::new(Cursor::new(data)).unwrap();
		let tracks = reader.tracks().to_vec();
		tracks
			.iter()
			.map(|track| {
				track
					.samples
					.iter()
					.map(|sample| {
						let micros = sample.timestamp(track.timescale).unwrap().as_micros().unwrap();
						(micros, sample.keyframe, reader.read(sample).unwrap())
					})
					.collect()
			})
			.collect()
	}

	/// Shift each track's timestamps so the earliest frame of any presents at zero.
	fn from_zero(mut tracks: Vec<Vec<Published>>) -> Vec<Vec<Published>> {
		let earliest = tracks.iter().flatten().map(|frame| frame.0).min().unwrap_or(0);
		for frame in tracks.iter_mut().flatten() {
			frame.0 -= earliest;
		}
		tracks
	}

	/// Import `data` in writes of `chunk` bytes.
	async fn streamed(data: &[u8], chunk: usize) -> Vec<Vec<Published>> {
		let (mut import, catalog, consumer) = import();
		for chunk in data.chunks(chunk) {
			import.decode(chunk).unwrap();
		}
		let _finished = import.finish().unwrap();
		from_zero(published(&consumer, &catalog).await)
	}

	/// The times at which `track` opens a group, and its frames without the flag.
	fn groups(track: &mut [Published]) -> Vec<u128> {
		let mut starts = Vec::new();
		for frame in track {
			if std::mem::take(&mut frame.1) {
				starts.push(frame.0);
			}
		}
		starts
	}

	/// A file streamed in writes of any size publishes every sample the reader indexes, with the
	/// same bytes and times, whether its `moov` comes first or last. Video groups open at its
	/// keyframes, and audio groups follow them.
	#[tokio::test(start_paused = true)]
	async fn a_streamed_file_publishes_what_the_reader_indexes() {
		for data in [
			&include_bytes!("test_data/faststart.mp4")[..],
			&include_bytes!("test_data/bframes.mp4")[..],
			&include_bytes!("test_data/hybrid.mp4")[..],
		] {
			let mut expected = from_zero(indexed(data));
			assert!(expected.iter().all(|track| !track.is_empty()));
			let keyframes = groups(&mut expected[0]);
			for track in &mut expected[1..] {
				groups(track);
			}
			for chunk in [1, 7, 100, data.len()] {
				let mut tracks = streamed(data, chunk).await;
				assert_eq!(groups(&mut tracks[0]), keyframes, "writes of {chunk} bytes");
				for audio in &mut tracks[1..] {
					// The first audio frame at or after each video keyframe opens a group.
					let starts = keyframes
						.iter()
						.filter_map(|&keyframe| audio.iter().map(|frame| frame.0).find(|&at| at >= keyframe))
						.collect::<Vec<_>>();
					assert_eq!(groups(audio), starts, "writes of {chunk} bytes");
				}
				assert_eq!(tracks, expected, "writes of {chunk} bytes");
			}
		}
	}

	/// The audio `mdhd` language publishes as a BCP-47 tag, as `import fmp4` publishes it.
	#[tokio::test(start_paused = true)]
	async fn audio_publishes_its_mdhd_language() {
		// Patch each track's packed ISO 639-2 language in place (ISO/IEC 14496-12 8.4.2), so the
		// chunk offsets hold.
		let mut data = include_bytes!("test_data/faststart.mp4").to_vec();
		let ger = b"ger".iter().fold(0u16, |packed, c| packed << 5 | u16::from(c - 0x60));
		let boxes: Vec<_> = data
			.windows(4)
			.enumerate()
			.filter(|(_, w)| *w == b"mdhd")
			.map(|(at, _)| at)
			.collect();
		assert!(!boxes.is_empty());
		for at in boxes {
			// After the type: version and flags, then two times, timescale and duration, 32 or 64 bits.
			let language = at + 4 + 4 + if data[at + 4] == 1 { 28 } else { 16 };
			data[language..language + 2].copy_from_slice(&ger.to_be_bytes());
		}

		let (mut import, catalog, _consumer) = import();
		import.decode(&data).unwrap();
		let snapshot = catalog.snapshot();
		let audio = snapshot.audio.renditions.values().next().expect("the audio rendition");
		assert_eq!(audio.lang.as_deref(), Some("de"));
		let _finished = import.finish().unwrap();
	}

	/// With the `moov` last, nothing publishes until it arrives.
	#[tokio::test(start_paused = true)]
	async fn a_moov_last_file_holds_its_media_until_the_moov() {
		let data = include_bytes!("test_data/bframes.mp4");
		let moov = data.windows(4).position(|window| window == b"moov").unwrap() - 4;
		let (mut import, catalog, _consumer) = import();
		import.decode(&data[..moov]).unwrap();
		assert!(catalog.snapshot().video.renditions.is_empty());
		assert_eq!(
			import.file.held.iter().map(|held| held.data.len()).sum::<usize>(),
			1309 - 8
		);

		import.decode(&data[moov..]).unwrap();
		assert_eq!(catalog.snapshot().video.renditions.len(), 1);
		assert!(import.file.held.is_empty(), "every sample published");
		let _finished = import.finish().unwrap();
	}

	/// With the `moov` first, the import holds no more than the sample still arriving.
	#[tokio::test(start_paused = true)]
	async fn a_faststart_file_holds_only_the_arriving_sample() {
		let data = include_bytes!("test_data/faststart.mp4");
		let largest = super::super::Reader::new(Cursor::new(&data[..]))
			.unwrap()
			.tracks()
			.iter()
			.flat_map(|track| &track.samples)
			.map(|sample| sample.size as usize)
			.max()
			.unwrap();
		let (mut import, _catalog, _consumer) = import();
		for chunk in data.chunks(64) {
			import.decode(chunk).unwrap();
			let held: usize = import.file.held.iter().map(|held| held.data.len()).sum();
			assert!(held < largest + 64, "{held} bytes held");
		}
		let _finished = import.finish().unwrap();
	}

	/// More media ahead of the `moov` than the import holds is refused.
	#[test]
	fn media_past_the_bound_before_the_moov_is_refused() {
		let _clock = crate::clock::mock();
		let (mut import, _catalog, _consumer) = import();
		// An `mdat` running to the end of the file.
		import.decode(&[0, 0, 0, 0, b'm', b'd', b'a', b't']).unwrap();
		let chunk = vec![0; 1024 * 1024];
		for _ in 0..fmp4::MAX_PENDING_BYTES / chunk.len() {
			import.decode(&chunk).unwrap();
		}
		assert!(matches!(
			import.decode(&[0]),
			Err(crate::Error::Cmaf(Error::MediaBeforeMoov))
		));
	}

	/// A fragmented file publishes what the fMP4 import does.
	#[tokio::test(start_paused = true)]
	async fn a_fragmented_file_publishes_what_the_fmp4_import_does() {
		// The fixture ends on a moof without its mdat, so keep its first four whole fragments.
		let data = &include_bytes!("../fmp4/test_data/bbb.mp4")[..2035];
		let mp4 = streamed(data, 100).await;

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let mut fmp4 = fmp4::Import::new(broadcast, catalog.reserve());
		fmp4.decode(data).unwrap();
		let _finished = fmp4.finish().unwrap();
		let expected = from_zero(published(&consumer, &catalog).await);

		assert_eq!(mp4.len(), 2);
		assert_eq!(mp4, expected);
	}

	/// Input that ends before a sample it lists, or before the `moov`, fails the finish.
	#[test]
	fn a_truncated_file_fails_its_finish() {
		let _clock = crate::clock::mock();
		let data = include_bytes!("test_data/faststart.mp4");
		let (mut import, catalog, _consumer) = import();
		import.decode(&data[..data.len() - 100]).unwrap();
		assert_eq!(
			catalog.snapshot().video.renditions.len(),
			1,
			"the samples before the cut published"
		);
		assert!(matches!(
			import.finish(),
			Err(crate::Error::Cmaf(Error::SampleOutsideMedia { .. }))
		));

		let (import, ..) = self::import();
		assert!(matches!(import.finish(), Err(crate::Error::Cmaf(Error::NoMoov))));
	}

	/// A cooperative stop keeps the samples decoded from a fast-start file and ends its tracks.
	#[tokio::test(start_paused = true)]
	async fn a_partial_finish_accepts_unread_faststart_samples() {
		let data = include_bytes!("test_data/faststart.mp4");
		let (mut import, catalog, consumer) = import();
		import.decode(&data[..data.len() - 100]).unwrap();
		let snapshot = catalog.snapshot();
		let names = snapshot
			.video
			.renditions
			.keys()
			.chain(snapshot.audio.renditions.keys())
			.cloned()
			.collect::<Vec<_>>();
		assert!(!names.is_empty());
		let _finished = import.finish_partial().unwrap();
		for name in names {
			let mut track = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
			while let Some(mut group) = track.recv_group().await.unwrap() {
				while group.read_frame().await.unwrap().is_some() {}
			}
		}
	}

	/// The most samples a small `moov` may declare, each a byte of audio lasting two seconds,
	/// stay within the fuzz targets' allocation bound, which a group per sample would not.
	#[test]
	fn tiny_samples_stay_within_the_allocation_bound() {
		let mut tables = stbl(0);
		let count = 4096;
		tables.stts.entries[0] = mp4_atom::SttsEntry {
			sample_count: count,
			sample_delta: 2000,
		};
		tables.stsc.entries[0].samples_per_chunk = count;
		tables.stsz.samples = mp4_atom::StszSamples::Identical { count, size: 1 };
		let mut file = Vec::new();
		let moov = moov(tables, Vec::new());
		moov.encode(&mut file).unwrap();
		let start = file.len() as u32 + 8;
		let mut moov = moov;
		moov.trak[0].mdia.minf.stbl.stco = Some(mp4_atom::Stco { entries: vec![start] });
		file.clear();
		moov.encode(&mut file).unwrap();
		file.extend(super::super::index::tests::mp4_box(b"mdat", &vec![1; count as usize]));
		let input = [&[0][..], &file].concat();
		assert!(crate::fuzz::run(crate::fuzz::mp4, &input), "the file imports");
	}

	/// A `moov` header declaring the most a file reader holds allocates only what arrives of it.
	#[test]
	fn a_declared_moov_allocates_only_what_arrived() {
		let mut input = vec![0, 0, 0, 0, 1];
		input.extend_from_slice(b"moov");
		input.extend_from_slice(&fmp4::MAX_MOOV_BYTES.to_be_bytes());
		input.extend_from_slice(&[0; 64]);
		assert!(!crate::fuzz::run(crate::fuzz::mp4, &input), "the moov never ends");
	}

	/// An audio group in a file without video spans a second.
	#[tokio::test(start_paused = true)]
	async fn an_audio_only_file_groups_by_the_second() {
		let mut data = mdat(25);
		moov(stbl(25), Vec::new()).encode(&mut data).unwrap();
		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(groups(&mut tracks[0]), [0, 1_000_000, 2_000_000]);
	}

	/// The hybrid fixture, `faststart.mp4` copied with `-movflags frag_keyframe`, lists its first
	/// keyframe interval in its `moov` and the rest in fragments, and publishes all of it, as the
	/// regular file does.
	#[tokio::test(start_paused = true)]
	async fn a_fragmented_file_with_samples_in_its_moov_publishes_them_all() {
		let regular = streamed(include_bytes!("test_data/faststart.mp4"), 100).await;
		let hybrid = streamed(include_bytes!("test_data/hybrid.mp4"), 100).await;
		// ffmpeg drops the edit lists when it fragments, so the hybrid keeps the audio priming
		// packet the regular file trims, and stretches the first picture over it. The samples are
		// the same.
		assert_eq!(hybrid.iter().map(Vec::len).collect::<Vec<_>>(), [10, 17]);
		let samples = |track: &[Published]| track.iter().map(|frame| (frame.1, frame.2.clone())).collect::<Vec<_>>();
		assert_eq!(samples(&hybrid[0]), samples(&regular[0]));
		let payloads = |track: &[Published]| track.iter().map(|frame| frame.2.clone()).collect::<Vec<_>>();
		assert_eq!(payloads(&hybrid[1][1..]), payloads(&regular[1]));
	}

	/// Audio stored after all the video still groups at the video's keyframes.
	#[tokio::test(start_paused = true)]
	async fn audio_stored_after_the_video_follows_its_keyframes() {
		use super::super::index::tests::video;

		// Ten video samples with keyframes at 0 and 500 ms, then ten audio samples, each 100 ms.
		let mut file = video(moov(stbl(10), Vec::new()));
		file.trak[0].mdia.minf.stbl.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		let mut audio = moov(stbl(10), Vec::new()).trak.remove(0);
		audio.tkhd.track_id = 2;
		audio.mdia.minf.stbl.stco = Some(mp4_atom::Stco {
			entries: vec![8 + 10 * SIZE],
		});
		file.trak.push(audio);
		let mut data = mdat(20);
		file.encode(&mut data).unwrap();

		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(groups(&mut tracks[0]), [0, 500_000]);
		assert_eq!(groups(&mut tracks[1]), [0, 500_000]);
	}

	/// A file whose every track is skipped fails with why the first one was.
	#[test]
	fn a_file_of_skipped_tracks_says_why() {
		let _clock = crate::clock::mock();
		let mut tables = stbl(1);
		tables.stsd.codecs.push(tables.stsd.codecs[0].clone());
		let mut data = mdat(1);
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		let (mut import, ..) = import();
		assert!(matches!(
			import.decode(&data),
			Err(crate::Error::Cmaf(Error::MultipleCodecs))
		));
	}

	/// A sample stored before the one published ahead of it is refused, since the bytes went by.
	#[test]
	fn samples_out_of_file_order_are_refused() {
		let _clock = crate::clock::mock();
		let mut tables = stbl(2);
		tables.stsc.entries[0].samples_per_chunk = 1;
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![8 + SIZE, 8],
		});
		let mut data = mdat(2);
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		let (mut import, _catalog, _consumer) = import();
		assert!(matches!(
			import.decode(&data),
			Err(crate::Error::Cmaf(Error::BackwardsDataOffset))
		));
	}

	/// A `moov` listing no samples, of `traks`, whose `trex` defaults are sync samples of
	/// [`SIZE`] bytes lasting 100 ticks.
	fn empty_moov(traks: Vec<mp4_atom::Trak>) -> Vec<u8> {
		let mut init = moov(stbl(0), Vec::new());
		init.mvex = Some(mp4_atom::Mvex {
			trex: traks
				.iter()
				.map(|trak| mp4_atom::Trex {
					track_id: trak.tkhd.track_id,
					default_sample_description_index: 1,
					default_sample_duration: 100,
					default_sample_size: SIZE,
					default_sample_flags: 0,
				})
				.collect(),
			..Default::default()
		});
		init.trak = traks;
		let mut data = Vec::new();
		init.encode(&mut data).unwrap();
		data
	}

	/// A `moof` at file offset `start` with one sample of each of `tracks` decoding at `time`,
	/// then the `mdat` holding them. The data offsets count from a `base_data_offset` holding the
	/// `moof`'s file offset, as ffmpeg writes without `default_base_moof`.
	fn fragment(start: u64, tracks: &[u32], time: u64) -> Vec<u8> {
		let build = |len: i32| mp4_atom::Moof {
			traf: tracks
				.iter()
				.zip(0..)
				.map(|(&track_id, index)| mp4_atom::Traf {
					tfhd: mp4_atom::Tfhd {
						track_id,
						base_data_offset: Some(start),
						..Default::default()
					},
					tfdt: Some(mp4_atom::Tfdt {
						base_media_decode_time: time,
					}),
					trun: vec![mp4_atom::Trun {
						data_offset: Some(len + 8 + index * SIZE as i32),
						samples: mp4_atom::TrunSamples::Inherited {
							count: 1,
							first_flags: None,
						},
					}],
					..Default::default()
				})
				.collect(),
			..Default::default()
		};
		let mut data = Vec::new();
		build(0).encode(&mut data).unwrap();
		let len = data.len() as i32;
		data.clear();
		build(len).encode(&mut data).unwrap();
		data.extend(mdat(tracks.len() as u32));
		data
	}

	/// A `moof` at file offset `start` with `count` samples of track 1 of `size` bytes each decoding
	/// from `time`, then the `mdat` holding them.
	fn long_fragment(start: u64, count: u32, size: u32, time: u64) -> Vec<u8> {
		let build = |len: i32| mp4_atom::Moof {
			traf: vec![mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: 1,
					base_data_offset: Some(start),
					default_sample_size: Some(size),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: time,
				}),
				trun: vec![mp4_atom::Trun {
					data_offset: Some(len + 8),
					samples: mp4_atom::TrunSamples::Inherited {
						count,
						first_flags: None,
					},
				}],
				..Default::default()
			}],
			..Default::default()
		};
		let mut data = Vec::new();
		build(0).encode(&mut data).unwrap();
		let len = data.len() as i32;
		data.clear();
		build(len).encode(&mut data).unwrap();
		data.extend(super::super::index::tests::mp4_box(
			b"mdat",
			&vec![0; (count * size) as usize],
		));
		data
	}

	/// An edit list that skips more of a fragmented stream's samples than its `moov` has bytes
	/// still imports, as the reader indexes it: each `moof` paid for its samples, so skipping one
	/// costs nothing more.
	#[tokio::test(start_paused = true)]
	async fn an_edit_skipping_many_fragment_samples_imports() {
		let (fragments, count) = (6, 1000);
		let skipped = u64::from(fragments * count - 10);
		let mut trak = opus(1);
		trak.edts = Some(mp4_atom::Edts {
			elst: Some(mp4_atom::Elst {
				entries: vec![super::super::index::tests::edit(0, Some(skipped * 100))],
			}),
		});
		let mut data = empty_moov(vec![trak]);
		assert!(skipped > data.len() as u64 + fmp4::FRAGMENT_SAMPLE_BASE);
		for index in 0..fragments {
			data.extend(long_fragment(
				data.len() as u64,
				count,
				SIZE,
				u64::from(index * count) * 100,
			));
		}

		let mut expected = from_zero(indexed(&data));
		assert_eq!(expected[0].len(), 10);
		let mut tracks = streamed(&data, data.len()).await;
		groups(&mut expected[0]);
		groups(&mut tracks[0]);
		assert_eq!(tracks, expected);
	}

	/// A fragmented file of `traks` with `count` fragments, each one sample of every track.
	fn fragmented(traks: Vec<mp4_atom::Trak>, count: u64) -> Vec<u8> {
		let ids: Vec<u32> = traks.iter().map(|trak| trak.tkhd.track_id).collect();
		let mut data = empty_moov(traks);
		for index in 0..count {
			data.extend(fragment(data.len() as u64, &ids, index * 100));
		}
		data
	}

	/// An Opus track numbered `id`.
	fn opus(id: u32) -> mp4_atom::Trak {
		let mut trak = moov(stbl(0), Vec::new()).trak.remove(0);
		trak.tkhd.track_id = id;
		trak
	}

	/// A fragmented file whose `moov` lists no samples skips a track in a codec moq-mux doesn't
	/// carry, as the reader does, rather than refusing the file. Its fragments take their data
	/// offsets from the file's start.
	#[tokio::test(start_paused = true)]
	async fn a_fragmented_file_skips_an_unsupported_track() {
		let mut ac3 = opus(2);
		ac3.mdia.minf.stbl.stsd.codecs = vec![
			mp4_atom::Ac3 {
				audio: ac3.mdia.minf.stbl.stsd.codecs[0].audio().unwrap().clone(),
				dac3: mp4_atom::Ac3SpecificBox {
					fscod: 0,
					bsid: 8,
					bsmod: 0,
					acmod: 2,
					lfeon: false,
					bit_rate_code: 0,
				},
			}
			.into(),
		];
		let data = fragmented(vec![opus(1), ac3], 3);
		let mut expected = from_zero(indexed(&data));
		assert_eq!(expected.len(), 1);
		groups(&mut expected[0]);
		for chunk in [1, 7, 100, data.len()] {
			let mut tracks = streamed(&data, chunk).await;
			groups(&mut tracks[0]);
			assert_eq!(tracks, expected, "writes of {chunk} bytes");
		}
		assert_eq!(
			expected[0].iter().map(|frame| frame.0).collect::<Vec<_>>(),
			[0, 100_000, 200_000]
		);
	}

	/// On a long fragmented stream, the import keeps only the keyframes audio may still follow,
	/// not one per fragment, and the audio groups still open at each of them.
	#[tokio::test(start_paused = true)]
	async fn a_long_stream_keeps_only_the_keyframes_audio_follows() {
		use super::super::index::tests::video;

		let video = video(moov(stbl(0), Vec::new())).trak.remove(0);
		let data = fragmented(vec![video, opus(2)], 50);
		let (mut import, catalog, consumer) = import();
		import.decode(&data).unwrap();
		assert!(keyframes(&import) <= IDLE_KEYFRAMES, "{} keyframes", keyframes(&import));
		let _finished = import.finish().unwrap();
		let mut tracks = from_zero(published(&consumer, &catalog).await);
		let keyframes = groups(&mut tracks[0]);
		assert_eq!(keyframes.len(), 50);
		assert_eq!(groups(&mut tracks[1]), keyframes);
	}

	/// How many keyframes the import keeps for audio groups to follow.
	fn keyframes(import: &Import) -> usize {
		let file = &import.file;
		file.tracks.as_ref().unwrap()[file.video.unwrap()].keyframes.len()
	}

	/// A live fragmented stream whose audio stops keeps a few keyframes for it to resume behind,
	/// not one per fragment.
	#[tokio::test(start_paused = true)]
	async fn audio_that_stops_holds_few_keyframes_back() {
		use super::super::index::tests::video;

		let video = video(moov(stbl(0), Vec::new())).trak.remove(0);
		let mut data = empty_moov(vec![video, opus(2)]);
		for index in 0..50 {
			// Audio for the first five fragments, then video alone.
			let tracks: &[u32] = if index < 5 { &[1, 2] } else { &[1] };
			data.extend(fragment(data.len() as u64, tracks, index * 100));
		}
		let (mut import, _catalog, _consumer) = import();
		import.decode(&data).unwrap();
		assert!(keyframes(&import) <= IDLE_KEYFRAMES, "{} keyframes", keyframes(&import));
	}

	/// Audio that resumes in a later fragment behind the latest video keyframe still opens its
	/// group at the keyframe before it.
	#[tokio::test(start_paused = true)]
	async fn resumed_audio_follows_the_keyframe_before_it() {
		use super::super::index::tests::video;

		let video = video(moov(stbl(0), Vec::new())).trak.remove(0);
		let mut data = empty_moov(vec![video, opus(2)]);
		// Every video sample is a keyframe. The audio stops after the first fragment and resumes
		// at 1.5 s, after the keyframe at 2 s arrived.
		for (tracks, time) in [(&[1, 2][..], 0), (&[1], 1000), (&[1], 2000), (&[2], 1500)] {
			data.extend(fragment(data.len() as u64, tracks, time));
		}
		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(groups(&mut tracks[1]), [0, 1_500_000]);
	}

	/// Audio that resumes behind every keyframe kept for it, past one dropped, is refused rather
	/// than published in the group before its pause. Audio resuming before any dropped keyframe
	/// stays in that group, and audio resuming on the earliest kept one follows it.
	#[tokio::test(start_paused = true)]
	async fn audio_resuming_behind_the_kept_keyframes_is_refused() {
		use super::super::index::tests::video;

		// Where the audio resumes, and the groups it opens, or `None` where it is refused.
		let cases: [(u64, Option<&[u128]>); 4] = [
			(500, Some(&[0])),
			(1500, None),
			(2500, None),
			(3500, Some(&[0, 3_500_000])),
		];
		for (resume, opened) in cases {
			let video = video(moov(stbl(0), Vec::new())).trak.remove(0);
			let mut data = empty_moov(vec![video, opus(2)]);
			// Audio at 0 s, then video alone with keyframes at 1 to 18 s, then the audio again.
			// The last 16, from 3 s on, are kept.
			data.extend(fragment(data.len() as u64, &[1, 2], 0));
			for time in (1000..=18_000).step_by(1000) {
				data.extend(fragment(data.len() as u64, &[1], time));
			}
			data.extend(fragment(data.len() as u64, &[2], resume));
			if let Some(opened) = opened {
				let mut tracks = streamed(&data, data.len()).await;
				assert_eq!(groups(&mut tracks[1]), opened, "resuming at {resume} ms");
				continue;
			}
			let (mut import, _catalog, _consumer) = import();
			let err = import.decode(&data).unwrap_err();
			assert!(
				matches!(err, crate::Error::Cmaf(Error::AudioBehindKeyframes)),
				"resuming at {resume} ms: {err:?}"
			);
		}
	}

	/// A fragment's empty sample publishes without waiting for media, even when its `mdat` holds
	/// none.
	#[tokio::test(start_paused = true)]
	async fn an_empty_sample_in_an_empty_mdat_publishes() {
		let mut data = empty_moov(vec![opus(1)]);
		data.extend(long_fragment(data.len() as u64, 1, SIZE, 0));
		data.extend(long_fragment(data.len() as u64, 1, 0, 100));
		let (mut import, _catalog, _consumer) = import();
		import.decode(&data).unwrap();
		let _finished = import.finish().unwrap();
	}

	/// An empty sample before the first one with bytes doesn't anchor the clock, so a pause in
	/// the middle of the first sample with bytes doesn't make it late.
	#[tokio::test(start_paused = true)]
	async fn an_empty_first_sample_does_not_anchor_the_clock() {
		let mut tables = stbl(2);
		tables.stsz.samples = mp4_atom::StszSamples::Different { sizes: vec![0, SIZE] };
		let mut data = Vec::new();
		moov(tables.clone(), Vec::new()).encode(&mut data).unwrap();
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![data.len() as u32 + 8],
		});
		data.clear();
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		data.extend(mdat(1));

		let (mut import, catalog, consumer) = import();
		let (head, tail) = data.split_at(data.len() - 5);
		import.decode(head).unwrap();
		tokio::time::advance(std::time::Duration::from_secs(10)).await;
		import.decode(tail).unwrap();
		let now = catalog.clock().now().as_micros().unwrap();
		let _finished = import.finish().unwrap();
		let first = published(&consumer, &catalog).await[0][0].0;
		assert!(
			now < first + 1_000_000,
			"the first frame at {first} µs is stale at {now} µs"
		);
	}

	/// A constant-size table costs the `moov` nothing per sample, so a long constant-bitrate
	/// audio file declares far more samples than its `moov` has bytes. It streams as the reader
	/// indexes it.
	#[tokio::test(start_paused = true)]
	async fn constant_size_samples_stream_past_the_moov_size() {
		// Short enough that the track's cache keeps all of it.
		let count = 6_000;
		let mut tables = stbl(count);
		tables.stts.entries[0].sample_delta = 4;
		tables.stsz.samples = mp4_atom::StszSamples::Identical { count, size: 1 };
		let mut data = Vec::new();
		moov(tables.clone(), Vec::new()).encode(&mut data).unwrap();
		assert!(u64::from(count) > data.len() as u64 + fmp4::FRAGMENT_SAMPLE_BASE);
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![data.len() as u32 + 8],
		});
		data.clear();
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		data.extend(super::super::index::tests::mp4_box(b"mdat", &vec![1; count as usize]));

		let expected = from_zero(indexed(&data));
		assert_eq!(expected[0].len(), count as usize);
		let mut tracks = streamed(&data, 4096).await;
		let mut expected = expected;
		groups(&mut expected[0]);
		groups(&mut tracks[0]);
		assert_eq!(tracks, expected);
	}

	/// A `moov` declaring billions of one-byte samples and holding none allocates no index for
	/// them: the import walks its tables only as the media arrives.
	#[test]
	fn a_huge_constant_size_table_allocates_nothing_for_its_samples() {
		let mut tables = stbl(u32::MAX);
		tables.stsz.samples = mp4_atom::StszSamples::Identical {
			count: u32::MAX,
			size: 1,
		};
		let mut file = Vec::new();
		moov(tables.clone(), Vec::new()).encode(&mut file).unwrap();
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![file.len() as u32 + 8],
		});
		file.clear();
		moov(tables, Vec::new()).encode(&mut file).unwrap();
		file.extend_from_slice(&[0, 0, 0, 0, b'm', b'd', b'a', b't', 1, 2, 3]);
		let input = [&[0][..], &file].concat();
		assert!(!crate::fuzz::run(crate::fuzz::mp4, &input), "the samples never arrive");
	}

	/// A faststart file that pauses after its `moov` anchors the clock when its first sample is
	/// ready, so the first frame isn't stale by the length of the pause.
	#[tokio::test(start_paused = true)]
	async fn a_pause_after_the_moov_does_not_age_the_first_frame() {
		let data = include_bytes!("test_data/faststart.mp4");
		let media = data.windows(4).position(|window| window == b"mdat").unwrap() + 4;
		let (mut import, catalog, consumer) = import();
		import.decode(&data[..media]).unwrap();
		tokio::time::advance(std::time::Duration::from_secs(10)).await;
		import.decode(&data[media..]).unwrap();
		let now = catalog.clock().now().as_micros().unwrap();
		let _finished = import.finish().unwrap();
		let first = published(&consumer, &catalog)
			.await
			.iter()
			.flatten()
			.map(|frame| frame.0)
			.min()
			.unwrap();
		assert!(
			now < first + 1_000_000,
			"the first frame at {first} µs is stale at {now} µs"
		);
	}

	/// The finished import keeps only its ended tracks, none of the parser's state, such as
	/// the sample tables it walked.
	#[tokio::test(start_paused = true)]
	async fn the_finished_import_holds_only_its_tracks() {
		// The bytes still allocated once a file with a size table of `count` entries, all but
		// the first sample empty, finished importing.
		let live = |count: u32| {
			let mut sizes = vec![0; count as usize];
			sizes[0] = SIZE;
			let mut tables = stbl(count);
			tables.stsz.samples = mp4_atom::StszSamples::Different { sizes };
			let mut data = mdat(1);
			moov(tables, Vec::new()).encode(&mut data).unwrap();

			let (mut import, _catalog, _consumer) = import();
			let (finished, usage) = crate::fuzz::measure(|| {
				import.decode(&data).unwrap();
				import.finish().unwrap()
			});
			drop(finished);
			usage.allocated.saturating_sub(usage.freed)
		};
		// The walked table alone holds four bytes an entry.
		let (small, large) = (live(1), live(20_000));
		assert!(
			large < small + 20_000,
			"{large} bytes held, against {small} for one sample"
		);
	}

	/// An audio frame starting on the same instant as a video keyframe opens its group, though
	/// the two count different timescales.
	#[tokio::test(start_paused = true)]
	async fn audio_on_a_keyframe_instant_opens_its_group() {
		use super::super::index::tests::video;

		// Ten 100 ms video samples at 90 kHz with keyframes at 0 and 500 ms, then fifty 20 ms
		// audio samples at 48 kHz.
		let mut tables = stbl(10);
		tables.stts.entries[0].sample_delta = 9000;
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		let mut file = video(moov(tables, Vec::new()));
		file.trak[0].mdia.mdhd.timescale = 90_000;
		let mut audio = moov(stbl(50), Vec::new()).trak.remove(0);
		audio.tkhd.track_id = 2;
		audio.mdia.mdhd.timescale = 48_000;
		audio.mdia.minf.stbl.stts.entries[0].sample_delta = 960;
		audio.mdia.minf.stbl.stco = Some(mp4_atom::Stco {
			entries: vec![8 + 10 * SIZE],
		});
		file.trak.push(audio);
		let mut data = mdat(60);
		file.encode(&mut data).unwrap();

		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(groups(&mut tracks[0]), [0, 500_000]);
		assert_eq!(groups(&mut tracks[1]), [0, 500_000]);
	}

	/// B-frames decoding after a picture past the edit's end that present before it are
	/// published, with the pictures they decode against, as the reader indexes them, also when the
	/// edit starts between keyframes and that picture is the first at or after its start.
	#[tokio::test(start_paused = true)]
	async fn b_frames_before_the_edit_end_are_published() {
		for start in [0, 40] {
			let data = super::super::index::tests::b_frames_cut_by_an_edit(start);
			let mut expected = from_zero(indexed(&data));
			let mut tracks = streamed(&data, 7).await;
			assert_eq!(expected[0].len(), 4, "an edit from {start} ms");
			groups(&mut expected[0]);
			groups(&mut tracks[0]);
			assert_eq!(tracks, expected, "an edit from {start} ms");
		}
	}

	/// A `moof` arriving before the media of the one before it is refused, so fragments pointing
	/// past their media can't queue samples without end.
	#[test]
	fn a_fragment_before_the_last_ones_media_is_refused() {
		let _clock = crate::clock::mock();
		let mut data = empty_moov(vec![opus(1)]);
		let first = fragment(data.len() as u64, &[1], 0);
		// The first `moof` without its `mdat`.
		data.extend_from_slice(&first[..first.len() - mdat(1).len()]);
		data.extend(fragment(data.len() as u64, &[1], 100));
		let (mut import, _catalog, _consumer) = import();
		assert!(matches!(
			import.decode(&data),
			Err(crate::Error::Cmaf(Error::SampleOutsideMedia { .. }))
		));
		assert!(matches!(
			import.finish(),
			Err(crate::Error::Cmaf(Error::SampleOutsideMedia { .. }))
		));
	}

	/// An empty video keyframe publishes nothing, so audio doesn't open a group at it either.
	#[tokio::test(start_paused = true)]
	async fn an_empty_keyframe_opens_no_audio_group() {
		use super::super::index::tests::video;

		// Ten video samples with keyframes at 0 and 500 ms, the second empty, then ten audio
		// samples, each 100 ms.
		let mut tables = stbl(10);
		let mut sizes = vec![SIZE; 10];
		sizes[5] = 0;
		tables.stsz.samples = mp4_atom::StszSamples::Different { sizes };
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		let mut file = video(moov(tables, Vec::new()));
		let mut audio = moov(stbl(10), Vec::new()).trak.remove(0);
		audio.tkhd.track_id = 2;
		audio.mdia.minf.stbl.stco = Some(mp4_atom::Stco {
			entries: vec![8 + 9 * SIZE],
		});
		file.trak.push(audio);
		let mut data = mdat(19);
		file.encode(&mut data).unwrap();

		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(tracks[0].len(), 9);
		assert_eq!(groups(&mut tracks[0]), [0]);
		assert_eq!(groups(&mut tracks[1]), [0]);
	}

	/// An empty first keyframe doesn't open the presentation, so the picture decoding after it is
	/// skipped as before any keyframe, and the next keyframe publishes.
	#[tokio::test(start_paused = true)]
	async fn an_empty_first_keyframe_waits_for_the_next() {
		use super::super::index::tests::video;

		let mut tables = stbl(3);
		tables.stsz.samples = mp4_atom::StszSamples::Different {
			sizes: vec![0, SIZE, SIZE],
		};
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 3] });
		let mut data = mdat(2);
		video(moov(tables, Vec::new())).encode(&mut data).unwrap();

		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(tracks[0].len(), 1);
		let only = tracks[0][0].0;
		assert_eq!(groups(&mut tracks[0]), [only]);
	}

	/// An empty sample pointing at the end of a final `free` box, as the reader accepts, is
	/// dropped by both, and doesn't fail the finish.
	#[tokio::test(start_paused = true)]
	async fn an_empty_sample_at_the_end_of_the_file_is_dropped() {
		let mut tables = stbl(2);
		tables.stsz.samples = mp4_atom::StszSamples::Different { sizes: vec![SIZE, 0] };
		tables.stsc.entries[0].samples_per_chunk = 1;
		tables.stco = Some(mp4_atom::Stco { entries: vec![0, 0] });
		let mut data = Vec::new();
		moov(tables.clone(), Vec::new()).encode(&mut data).unwrap();
		let media = data.len() as u32 + 8;
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![media, media + SIZE + 12],
		});
		data.clear();
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		data.extend(mdat(1));
		data.extend(super::super::index::tests::mp4_box(b"free", &[0; 4]));

		assert_eq!(indexed(&data)[0].len(), 1);
		assert_eq!(streamed(&data, 7).await[0].len(), 1);
	}

	/// A fragment's keyframes count once its `moof` arrived, so audio stored ahead of the video
	/// fragment of its time joins the group before, and the next audio opens the new group.
	#[tokio::test(start_paused = true)]
	async fn audio_stored_ahead_of_its_video_fragment_groups_late() {
		use super::super::index::tests::video;

		let video = video(moov(stbl(0), Vec::new())).trak.remove(0);
		let mut data = empty_moov(vec![video, opus(2)]);
		for (tracks, time) in [(&[1, 2][..], 0), (&[2], 1000), (&[1], 1000), (&[2], 2000)] {
			data.extend(fragment(data.len() as u64, tracks, time));
		}
		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(groups(&mut tracks[0]), [0, 1_000_000]);
		assert_eq!(groups(&mut tracks[1]), [0, 2_000_000]);
	}

	/// Input ending inside the 64-bit size of a `moof` header fails the finish, since the header
	/// named the box, but a suffix too short to name one is skipped.
	#[test]
	fn a_metadata_header_cut_short_fails_the_finish() {
		let _clock = crate::clock::mock();
		let data = include_bytes!("test_data/faststart.mp4");
		for (suffix, refused) in [
			(&[0, 0, 0, 1, b'm', b'o', b'o', b'f', 0][..], true),
			(&[0, 0, 0, 1, b'm'], false),
		] {
			let (mut import, _catalog, _consumer) = import();
			import.decode(data).unwrap();
			import.decode(suffix).unwrap();
			let result = import.finish();
			assert_eq!(
				matches!(result, Err(crate::Error::Cmaf(Error::BoxPastEnd(_)))),
				refused,
				"{suffix:?}"
			);
			assert_eq!(result.is_ok(), !refused, "{suffix:?}");
		}
	}

	/// An edit starting between keyframes publishes from the keyframe before it, as the reader
	/// indexes it, and the pictures before the start add nothing to the reorder delay.
	#[tokio::test(start_paused = true)]
	async fn an_edit_between_keyframes_publishes_from_the_keyframe_before() {
		use super::super::index::tests::{edit, video};

		let mut tables = stbl(10);
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		let mut data = mdat(10);
		video(moov(tables, vec![edit(0, Some(200))])).encode(&mut data).unwrap();

		let mut expected = from_zero(indexed(&data));
		assert_eq!(expected[0].len(), 10);
		assert_eq!(groups(&mut expected[0]), [0, 300_000]);
		for chunk in [7, data.len()] {
			let mut tracks = streamed(&data, chunk).await;
			groups(&mut tracks[0]);
			assert_eq!(tracks, expected, "writes of {chunk} bytes");
		}

		let (mut import, catalog, _consumer) = import();
		import.decode(&data).unwrap();
		let _finished = import.finish().unwrap();
		let snapshot = catalog.snapshot();
		let config = snapshot.video.renditions.values().next().unwrap();
		assert_eq!(config.jitter, Some(std::time::Duration::from_millis(40)), "{config:?}");
	}

	/// One-byte video pictures, non-sync unless the run overrides their flags.
	fn gop_fragment(start: u64, time: u64, samples: mp4_atom::TrunSamples) -> Vec<u8> {
		let build = |len: i32| mp4_atom::Moof {
			traf: vec![mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: 1,
					base_data_offset: Some(start),
					default_sample_size: Some(1),
					// sample_is_non_sync_sample
					default_sample_flags: Some(0x0001_0000),
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: time,
				}),
				trun: vec![mp4_atom::Trun {
					data_offset: Some(len + 8),
					samples: samples.clone(),
				}],
				..Default::default()
			}],
			..Default::default()
		};
		let mut data = Vec::new();
		build(0).encode(&mut data).unwrap();
		let len = data.len() as i32;
		data.clear();
		build(len).encode(&mut data).unwrap();
		data.extend(super::super::index::tests::mp4_box(
			b"mdat",
			&vec![time as u8; samples.len()],
		));
		data
	}

	#[tokio::test(start_paused = true)]
	async fn edits_across_non_keyframe_fragments_match_the_reader() {
		use super::super::index::tests::{edit, video};
		// The first edit starts in the second fragment. For the second edit, the
		// picture at 400 ms is needed by the B-frame at 200 ms in the next fragment.
		for (entry, offset, count) in [(edit(0, Some(300)), 0, 5), (edit(300, Some(0)), 300, 3)] {
			let trak = video(moov(stbl(0), vec![entry])).trak.remove(0);
			let mut data = empty_moov(vec![trak]);
			let first = vec![
				mp4_atom::TrunEntry {
					flags: Some(0),
					cts: Some(0),
					..Default::default()
				},
				mp4_atom::TrunEntry {
					flags: Some(0x0001_0000),
					cts: Some(offset),
					..Default::default()
				},
			];
			data.extend(gop_fragment(data.len() as u64, 0, first.into()));
			data.extend(gop_fragment(
				data.len() as u64,
				200,
				mp4_atom::TrunSamples::Inherited {
					count: 3,
					first_flags: None,
				},
			));
			let expected = from_zero(indexed(&data));
			assert_eq!(expected[0].len(), count);
			assert_eq!(streamed(&data, 7).await, expected);
		}
	}

	/// A fragmented stream of one keyframe and then only pictures that aren't, all before an
	/// edit's start, holds no more for the presentation to open with the longer it streams: each
	/// `moof` pays for its own samples, not for those kept from the keyframe in earlier ones.
	#[tokio::test(start_paused = true)]
	async fn a_long_gop_before_an_edit_holds_a_bounded_preroll() {
		use super::super::index::tests::{edit, video};

		const COUNT: u32 = 1000;
		// The bytes still allocated after importing `fragments` fragments.
		let live = |fragments: u32| {
			let mut trak = video(moov(stbl(0), Vec::new())).trak.remove(0);
			trak.edts = Some(mp4_atom::Edts {
				elst: Some(mp4_atom::Elst {
					entries: vec![edit(0, Some(u64::from(u32::MAX)))],
				}),
			});
			let mut data = empty_moov(vec![trak]);
			for index in 0..fragments {
				let time = u64::from(index * COUNT) * 100;
				data.extend(gop_fragment(
					data.len() as u64,
					time,
					mp4_atom::TrunSamples::Inherited {
						count: COUNT,
						first_flags: (index == 0).then_some(0),
					},
				));
			}

			let (mut import, _catalog, _consumer) = import();
			let (result, usage) = crate::allocation::measure(|| import.decode(&data));
			result.unwrap();
			drop(import);
			usage.allocated.saturating_sub(usage.freed)
		};
		let (short, long) = (live(2), live(40));
		assert!(
			long < short + 64 * 1024,
			"{long} bytes held, against {short} for two fragments"
		);
	}

	/// Audio past the end of a shorter video, or before the video's first keyframe, opens a group
	/// each second rather than one for the rest of the file, whether the file stores the audio
	/// after the video or before it.
	#[tokio::test(start_paused = true)]
	async fn audio_without_a_keyframe_to_follow_groups_by_the_second() {
		use super::super::index::tests::{edit, video};

		// Ten 100 ms video samples with keyframes 500 ms apart, delayed by `delay` ms, and thirty
		// 100 ms audio samples, stored after the video or before it.
		for (delay, expected) in [
			(0, [0, 500_000, 1_500_000, 2_500_000]),
			(2000, [0, 1_000_000, 2_000_000, 2_500_000]),
		] {
			for audio_first in [false, true] {
				let edits = match delay {
					0 => Vec::new(),
					delay => vec![edit(delay, None), edit(0, Some(0))],
				};
				let (video_at, audio_at) = match audio_first {
					false => (8, 8 + 10 * SIZE),
					true => (8 + 30 * SIZE, 8),
				};
				let mut tables = stbl(10);
				tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
				tables.stco = Some(mp4_atom::Stco {
					entries: vec![video_at],
				});
				let mut file = video(moov(tables, edits));
				let mut audio = moov(stbl(30), Vec::new()).trak.remove(0);
				audio.tkhd.track_id = 2;
				audio.mdia.minf.stbl.stco = Some(mp4_atom::Stco {
					entries: vec![audio_at],
				});
				file.trak.push(audio);
				let mut data = mdat(40);
				file.encode(&mut data).unwrap();

				let mut tracks = streamed(&data, data.len()).await;
				assert_eq!(
					groups(&mut tracks[1]),
					expected,
					"video delayed by {delay} ms, audio first: {audio_first}"
				);
			}
		}
	}

	/// Audio beside a GOP longer than an audio group's second stays in the keyframe's group while
	/// the video presents, through the last picture's duration, whether the file stores the
	/// audio before the video or after it, as ffmpeg stores a fragment's tracks.
	#[tokio::test(start_paused = true)]
	async fn audio_beside_a_long_gop_stays_in_its_group() {
		use super::super::index::tests::video;

		// Fifty 40 ms pictures, one keyframe, and a hundred 20 ms audio samples, the last starting
		// after the last picture does.
		for audio_first in [false, true] {
			let (video_at, audio_at) = match audio_first {
				false => (8, 8 + 50 * SIZE),
				true => (8 + 100 * SIZE, 8),
			};
			let mut tables = stbl(50);
			tables.stts.entries[0].sample_delta = 40;
			tables.stss = Some(mp4_atom::Stss { entries: vec![1] });
			tables.stco = Some(mp4_atom::Stco {
				entries: vec![video_at],
			});
			let mut file = video(moov(tables, Vec::new()));
			let mut audio = moov(stbl(100), Vec::new()).trak.remove(0);
			audio.tkhd.track_id = 2;
			audio.mdia.minf.stbl.stts.entries[0].sample_delta = 20;
			audio.mdia.minf.stbl.stco = Some(mp4_atom::Stco {
				entries: vec![audio_at],
			});
			file.trak.push(audio);
			let mut data = mdat(150);
			file.encode(&mut data).unwrap();

			let mut tracks = streamed(&data, data.len()).await;
			assert_eq!(groups(&mut tracks[0]), [0], "audio first: {audio_first}");
			assert_eq!(groups(&mut tracks[1]), [0], "audio first: {audio_first}");
		}
	}

	/// Dropping an import before its input ended leaves every track unfinished, so a subscriber
	/// can't take what arrived for the whole file. Only [`Import::finish`] ends them.
	#[tokio::test(start_paused = true)]
	async fn truncated_import_leaves_its_tracks_unfinished() {
		for finish in [false, true] {
			unfinished(finish).await;
		}
	}

	async fn unfinished(finish: bool) {
		let data = include_bytes!("test_data/faststart.mp4");
		let (mut import, catalog, consumer) = import();
		import.decode(&data[..data.len() * 3 / 4]).unwrap();
		let snapshot = catalog.snapshot();
		let renditions = snapshot
			.video
			.renditions
			.iter()
			.map(|(name, config)| (name, crate::catalog::hang::Wire::try_from(config).unwrap()))
			.chain(
				snapshot
					.audio
					.renditions
					.iter()
					.map(|(name, config)| (name, crate::catalog::hang::Wire::try_from(config).unwrap())),
			)
			.collect::<Vec<_>>();
		assert_eq!(renditions.len(), 2, "both tracks published before the drop");
		let mut readers = Vec::new();
		for (name, container) in renditions {
			let replay = crate::container::test_util::within(std::time::Duration::from_secs(3600));
			let track = consumer.track(name).unwrap().subscribe(replay).await.unwrap();
			readers.push((name.clone(), crate::container::Consumer::new(track, container)));
		}
		if finish {
			assert!(import.finish().is_err());
		} else {
			drop(import);
		}
		for (name, mut reader) in readers {
			let end = loop {
				match kio::clock::timeout(std::time::Duration::from_secs(5), reader.read_frame())
					.await
					.expect("the dropped import ended its tracks")
				{
					Ok(Some(_)) => {}
					end => break end,
				}
			};
			assert!(end.is_err(), "{name} must end unfinished, not as a whole file: {end:?}");
		}
	}

	/// Audio that caught up to a kept keyframe after a pause, and then pauses again while the video
	/// runs on, resumes in its group: only a keyframe dropped during the latest pause refuses it.
	#[tokio::test(start_paused = true)]
	async fn audio_that_caught_up_resumes_in_its_group() {
		use super::super::index::tests::video;

		let video = video(moov(stbl(0), Vec::new())).trak.remove(0);
		let mut data = empty_moov(vec![video, opus(2)]);
		// Audio at 0 s, video alone with keyframes at 1 to 17 s, audio at 18 s with the video's
		// keyframe, video alone to 40 s, then audio again at 18.1 s.
		data.extend(fragment(data.len() as u64, &[1, 2], 0));
		for time in (1000..=17_000).step_by(1000) {
			data.extend(fragment(data.len() as u64, &[1], time));
		}
		data.extend(fragment(data.len() as u64, &[1, 2], 18_000));
		for time in (19_000..=40_000).step_by(1000) {
			data.extend(fragment(data.len() as u64, &[1], time));
		}
		data.extend(fragment(data.len() as u64, &[2], 18_100));
		let mut tracks = streamed(&data, data.len()).await;
		assert_eq!(groups(&mut tracks[1]), [0, 18_000_000]);
	}

	/// A fragment listing a sample larger than a frame holds is refused with its `moof`, before
	/// any of the sample's bytes arrive.
	#[test]
	fn a_fragment_sample_larger_than_a_frame_is_refused_with_its_moof() {
		let _clock = crate::clock::mock();
		let mut data = empty_moov(vec![opus(1)]);
		let start = data.len();
		let fragment = long_fragment(start as u64, 1, fmp4::MAX_HELD_BYTES as u32 + 1, 0);
		let moof = fragment.windows(4).position(|window| window == b"mdat").unwrap() - 4;
		data.extend_from_slice(&fragment[..moof]);
		let (mut import, _catalog, _consumer) = import();
		assert!(matches!(
			import.decode(&data),
			Err(crate::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::FrameTooLarge
			)))
		));
	}

	/// A sample larger than a frame holds is refused before its bytes are held.
	#[test]
	fn a_sample_larger_than_a_frame_is_refused() {
		let _clock = crate::clock::mock();
		let mut tables = stbl(1);
		tables.stsz.samples = mp4_atom::StszSamples::Identical {
			count: 1,
			size: fmp4::MAX_HELD_BYTES as u32 + 1,
		};
		let mut data = Vec::new();
		moov(tables.clone(), Vec::new()).encode(&mut data).unwrap();
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![data.len() as u32 + 8],
		});
		data.clear();
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		data.extend_from_slice(&[0, 0, 0, 0, b'm', b'd', b'a', b't', 0]);
		let (mut import, _catalog, _consumer) = import();
		assert!(matches!(
			import.decode(&data),
			Err(crate::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::FrameTooLarge
			)))
		));
	}
}
