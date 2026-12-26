//! The sample index of an MP4 file: where each sample lies, and when it decodes and presents.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

use bytes::Bytes;
use hang::catalog::{AudioConfig, Container, VideoConfig};
use mp4_atom::{Atom, Decode, DecodeMaybe, Encode};

use crate::Result;
use crate::container::fmp4::{self, config, edit::Edit, metadata, sample};
use crate::container::isobmff::Error;

/// The sample index of an MP4 file, plain or fragmented, read through a seekable reader.
///
/// [`new`](Self::new) reads the boxes that describe the media and skips the media itself, so a
/// `moov` after the `mdat` costs a seek, not a read of the file. Each [`Track`] lists its samples
/// with where they lie and when they decode and present, so a caller can seek, loop, and pace
/// the file, fetching one sample at a time with [`read`](Self::read).
///
/// Every sample is checked to lie within one `mdat`, and the tracks may declare at most one sample
/// per byte of the file, so the index grows linearly with the file whatever sizes it declares. The
/// `moov` may hold up to 128 MiB, about a day of 30 fps video with 48 kHz AAC.
///
/// Audio and video tracks in a codec [`Import`](crate::container::fmp4::Import) reads are listed.
/// Other tracks are left out and listed by [`skipped`](Self::skipped): timecode, chapters,
/// subtitles, codecs moq-mux doesn't carry, and sample entries the catalog can't describe, such as
/// the several sample descriptions of a file joined from several encodes. A track whose media lies
/// in another file, or without a timescale, is left out too.
pub struct Reader<R> {
	reader: R,
	/// The file's length in bytes.
	len: u64,
	tracks: Vec<Track>,
	skipped: Vec<Skipped>,
}

/// One audio or video track of an MP4 file.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Track {
	/// The track's `track_id`.
	pub id: u32,
	/// The track's catalog entry, as the fMP4 import publishes it, with a
	/// [`Legacy`](Container::Legacy) container.
	pub config: Config,
	/// The ticks a second the samples' times count.
	pub timescale: moq_net::Timescale,
	/// The samples the track's edit list presents, in decode order.
	pub samples: Vec<Sample>,
}

/// A track's catalog entry.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Config {
	/// A video track.
	Video(VideoConfig),
	/// An audio track.
	Audio(AudioConfig),
}

/// One sample: where it lies in the file, and when it decodes and presents.
///
/// Times count the track's [`timescale`](Track::timescale), after its edit list: the edit's
/// start presents at zero, or later by the edit's leading empty time. An edit list other than
/// leading empty edits and one media edit at rate 1, such as a splice or a rate change, plays the
/// media whole from its first media edit's start, with a warning. The first sample is the first
/// keyframe at or after the edit's start or, when a picture that isn't one presents first, the
/// latest keyframe before the start, as `ffmpeg -ss` with `-c copy` cuts a file. Its pictures
/// before the start present at the start, so a decoder has what the first pictures reference,
/// unless more than 1024 samples from that keyframe present before the start, where the first
/// sample is the next keyframe instead.
/// The last sample is the last one in decode order that presents before the edit's end. The
/// pictures decoding before it that present at or after the end are kept, since it may reference
/// them, so a B-frame before the end still decodes. A leading picture that presents before both
/// the edit's start and the keyframe the presentation opens at is left out, as is an empty
/// sample. An Opus track keeps
/// the samples its OpusHead pre-skip covers, which a decoder given the catalog entry's description
/// trims, as the fMP4 import publishes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sample {
	/// Where the sample starts in the file.
	pub offset: u64,
	/// The sample's size in bytes.
	pub size: u32,
	/// When the sample presents.
	pub pts: u64,
	/// When the sample decodes, which for a stream with B-frames is earlier than any
	/// presentation, so it can be negative.
	pub dts: i64,
	/// How long the sample lasts, or zero when the file doesn't say.
	pub duration: u32,
	/// Whether a decoder can start at this sample: a sync sample, which every audio sample is.
	pub keyframe: bool,
}

impl Sample {
	/// The presentation time as a timestamp counting `timescale`, the track's.
	pub fn timestamp(
		&self,
		timescale: moq_net::Timescale,
	) -> std::result::Result<moq_net::Timestamp, moq_net::TimeOverflow> {
		moq_net::Timestamp::new(self.pts, timescale)
	}
}

impl<R: Read + Seek> Reader<R> {
	/// Read the sample index of the MP4 file `reader` holds.
	///
	/// Fails for a file without a `moov`, one whose metadata doesn't parse, or one with a sample
	/// outside its `mdat` boxes or a `moov` or `moof` running past its end. A few bytes after the
	/// last box, too few for a box header, are skipped. Another box that runs past the end, such as
	/// an `mdat` cut short, ends at the end of the file, so its samples before the end index and
	/// one past the end fails the index.
	pub fn new(mut reader: R) -> Result<Self> {
		let len = reader.seek(SeekFrom::End(0))?;
		let mut moov = None;
		let mut fragments = Vec::new();
		let mut layout = Layout {
			len,
			mdat: Vec::new(),
			media: 0,
		};
		let mut position = 0;
		while let Some(atom) = TopLevel::read(&mut reader, position, len)? {
			match atom.kind {
				mp4_atom::Moov::KIND => {
					if moov.is_some() {
						return Err(Error::DuplicateMoov.into());
					}
					let size = atom.end - atom.start;
					if size > fmp4::MAX_MOOV_BYTES {
						return Err(Error::MoovTooLarge(size).into());
					}
					moov = Some(decode_moov(read_range(&mut reader, atom.start..atom.end)?)?);
				}
				// Decoded once the moov says which tracks they belong to, so only one is held.
				mp4_atom::Moof::KIND => fragments.push(atom.start..atom.end),
				// An empty `mdat` holds no sample, so only one with a payload is kept.
				mp4_atom::Mdat::KIND if atom.payload < atom.end => {
					layout.media += atom.end - atom.payload;
					layout.mdat.push(atom.payload..atom.end);
				}
				_ => {}
			}
			position = atom.end;
		}
		let mut moov = moov.ok_or(Error::NoMoov)?;

		let mut allowance = Allowance(len);
		let (mut declared, skipped) = declare(&mut moov, &mut allowance, Some(&layout))?;
		let trex = mp4_atom::Moov {
			mvex: moov.atom.mvex.clone(),
			..Default::default()
		};
		for range in fragments {
			let size = range.end - range.start;
			if size > fmp4::MAX_METADATA_BYTES as u64 {
				return Err(Error::MetadataTooLarge {
					kind: mp4_atom::Moof::KIND.to_string(),
					size: usize::try_from(size).unwrap_or(usize::MAX),
				}
				.into());
			}
			let moof = decode_moof(&read_range(&mut reader, range.clone())?)?;
			fragment(&moof, range.start, &trex, Some(&layout), &mut allowance, &mut declared)?;
		}

		let tracks = declared
			.into_iter()
			.map(|track| track.present(&layout))
			.collect::<Result<_>>()?;
		Ok(Self {
			reader,
			len,
			tracks,
			skipped,
		})
	}

	/// Read the payload of `sample`, one of this file's.
	pub fn read(&mut self, sample: &Sample) -> Result<Bytes> {
		let end = sample.offset.checked_add(u64::from(sample.size));
		if end.is_none_or(|end| end > self.len) {
			return Err(Error::SampleOutsideMedia {
				offset: sample.offset,
				size: sample.size,
			}
			.into());
		}
		let mut data = vec![0; sample.size as usize];
		self.reader.seek(SeekFrom::Start(sample.offset))?;
		self.reader.read_exact(&mut data)?;
		Ok(data.into())
	}
}

impl<R> Reader<R> {
	/// The file's audio and video tracks, in the order its `moov` lists them.
	pub fn tracks(&self) -> &[Track] {
		&self.tracks
	}

	/// The tracks the file declares that [`tracks`](Self::tracks) leaves out, each with why.
	pub fn skipped(&self) -> &[Skipped] {
		&self.skipped
	}

	/// Take back the reader.
	pub fn into_inner(self) -> R {
		self.reader
	}
}

/// One top-level box in a file.
#[derive(Debug)]
struct TopLevel {
	kind: mp4_atom::FourCC,
	/// Where the box starts.
	start: u64,
	/// Where the box's payload starts, after its header.
	payload: u64,
	/// Where the box ends, or the end of the file for one cut short.
	end: u64,
}

impl TopLevel {
	/// The box at `start` of a file of `len` bytes, or `None` after the last box.
	///
	/// The boxes end at the end of the file, or at fewer bytes than a header after the last box,
	/// which some files carry as a stray line break. A box other than a `moov` or `moof` that runs
	/// past the end, such as an `mdat` cut short, ends at the end of the file, and its samples
	/// past the end fail on their own.
	fn read<R: Read + Seek>(reader: &mut R, start: u64, len: u64) -> Result<Option<Self>> {
		let available = len.saturating_sub(start);
		if available < 8 {
			if available > 0 {
				tracing::debug!(bytes = available, "skipping the bytes after the last box");
			}
			return Ok(None);
		}
		let mut header = [0u8; 16];
		reader.seek(SeekFrom::Start(start))?;
		reader.read_exact(&mut header[..8])?;
		let kind = mp4_atom::FourCC::new(&[header[4], header[5], header[6], header[7]]);
		let metadata = matches!(kind, mp4_atom::Moov::KIND | mp4_atom::Moof::KIND);
		let (size, payload) = match u32::from_be_bytes(header[..4].try_into().expect("four bytes")) {
			0 => (None, start + 8),
			1 if available < 16 && metadata => return Err(Error::BoxPastEnd(kind.to_string()).into()),
			1 if available < 16 => {
				tracing::debug!(%kind, start, len, "a box header runs past the end of the file, ending the boxes");
				return Ok(None);
			}
			1 => {
				reader.read_exact(&mut header[8..])?;
				match u64::from_be_bytes(header[8..].try_into().expect("eight bytes")) {
					size if size < 16 => return Err(Error::mp4(mp4_atom::Error::InvalidSize).into()),
					size => (Some(size), start + 16),
				}
			}
			size if size < 8 => return Err(Error::mp4(mp4_atom::Error::InvalidSize).into()),
			size => (Some(u64::from(size)), start + 8),
		};
		let end = match size {
			None => len,
			Some(size) => match start.checked_add(size).filter(|&end| end <= len) {
				Some(end) => end,
				None if metadata => return Err(Error::BoxPastEnd(kind.to_string()).into()),
				None => {
					tracing::debug!(%kind, start, size, len, "a box runs past the end of the file, ending the boxes");
					len
				}
			},
		};
		Ok(Some(Self {
			kind,
			start,
			payload,
			end,
		}))
	}
}

/// The bytes of `range` in the file, whose size the caller bounded.
fn read_range<R: Read + Seek>(reader: &mut R, range: Range<u64>) -> Result<Vec<u8>> {
	let mut data = vec![0; (range.end - range.start) as usize];
	reader.seek(SeekFrom::Start(range.start))?;
	reader.read_exact(&mut data)?;
	Ok(data)
}

/// Where a file holds its media: its length, and the payload of each `mdat` with one.
pub(super) struct Layout {
	len: u64,
	/// The `mdat` payloads in file order, a final one cut short ending at `len`.
	mdat: Vec<Range<u64>>,
	/// How many bytes the `mdat` payloads hold, summed as the boxes are read.
	media: u64,
}

impl Layout {
	/// Where a sample of `size` bytes at `offset` ends, checked to lie within one `mdat` payload.
	/// An empty sample may lie anywhere in the file.
	fn check(&self, offset: u64, size: u32) -> Result<u64> {
		let end = offset.checked_add(u64::from(size));
		let inside = end.is_some_and(|end| match size {
			0 => end <= self.len,
			_ => {
				let index = self.mdat.partition_point(|mdat| mdat.end <= offset);
				self.mdat
					.get(index)
					.is_some_and(|mdat| mdat.start <= offset && end <= mdat.end)
			}
		});
		match end {
			Some(end) if inside => Ok(end),
			_ => Err(Error::SampleOutsideMedia { offset, size }.into()),
		}
	}
}

/// A decoded `moov`, with the data reference flags mp4-atom doesn't keep.
pub(super) struct Moov {
	pub atom: mp4_atom::Moov,
	/// Whether each data reference of each `trak`, in order, marks the track's media as in this
	/// file.
	self_contained: Vec<Vec<bool>>,
}

/// Decode a `moov` box, header included, whose sample tables may be larger than the metadata a
/// stream sends. The box is filtered into one buffer and dropped, so no more than two copies are
/// held at once.
pub(super) fn decode_moov(data: Vec<u8>) -> Result<Moov> {
	let filtered = without_metadata(&data)?;
	drop(data);
	metadata::check_unbounded(&filtered)?;
	let atom = mp4_atom::Moov::decode(&mut filtered.as_slice()).map_err(Error::mp4)?;
	let self_contained = self_contained(&filtered)?;
	Ok(Moov { atom, self_contained })
}

/// Whether each data reference of each `trak` in `moov`, a `moov` box with its header, marks the
/// track's media as in this file, by its self-contained flag (bit 0 of its flags) whatever its
/// type.
///
/// mp4-atom 0.17.1 keeps no entry's flags and reads the `alis` entry QuickTime writes as an
/// unknown one, so the flags are read from the boxes, which already decoded.
fn self_contained(moov: &[u8]) -> Result<Vec<Vec<bool>>> {
	let mut input = moov;
	mp4_atom::Header::decode(&mut input).map_err(Error::mp4)?;
	let mut traks = Vec::new();
	each_child(input, |kind, trak| {
		if kind != mp4_atom::Trak::KIND {
			return Ok(());
		}
		let mut dref = Some(trak);
		for kind in [
			mp4_atom::Mdia::KIND,
			mp4_atom::Minf::KIND,
			mp4_atom::Dinf::KIND,
			mp4_atom::Dref::KIND,
		] {
			dref = match dref {
				Some(body) => first_child(body, kind)?,
				None => None,
			};
		}
		let mut flags = Vec::new();
		// The `dref`'s version and flags, then its entry count, precede the entries, each a full
		// box whose flags end four bytes into its body.
		if let Some((count, entries)) = dref.and_then(|dref| Some((dref.get(4..8)?, dref.get(8..)?))) {
			let count = u32::from_be_bytes(count.try_into().expect("four bytes")) as usize;
			each_child(entries, |_, entry| {
				if flags.len() < count {
					flags.push(entry.get(3).is_some_and(|flags| flags & 1 != 0));
				}
				Ok(())
			})?;
		}
		traks.push(flags);
		Ok(())
	})?;
	Ok(traks)
}

/// Call `each` with the kind and body of every child box in `body`.
fn each_child<'a>(mut body: &'a [u8], mut each: impl FnMut(mp4_atom::FourCC, &'a [u8]) -> Result<()>) -> Result<()> {
	while let Some(header) = mp4_atom::Header::decode_maybe(&mut body).map_err(Error::mp4)? {
		let size = header.size.unwrap_or(body.len());
		let (child, rest) = body
			.split_at_checked(size)
			.ok_or(Error::mp4(mp4_atom::Error::OutOfBounds))?;
		body = rest;
		each(header.kind, child)?;
	}
	Ok(())
}

/// The body of the first child box of `kind` in `body`.
fn first_child(body: &[u8], kind: mp4_atom::FourCC) -> Result<Option<&[u8]>> {
	let mut found = None;
	each_child(body, |child, data| {
		if child == kind && found.is_none() {
			found = Some(data);
		}
		Ok(())
	})?;
	Ok(found)
}

/// Decode a `moof` box, header included.
pub(super) fn decode_moof(data: &[u8]) -> Result<mp4_atom::Moof> {
	let data = without_metadata(data)?;
	metadata::check(&data)?;
	mp4_atom::Moof::decode(&mut data.as_slice()).map_err(|err| Error::mp4(err).into())
}

/// The box in `data`, header included, without the `udta` and `meta` boxes among its children
/// and those of each `trak` and `traf` in it.
///
/// No sample's place or time depends on them, and mp4-atom 0.17.1 refuses a repeated `ilst`
/// item, a second `chpl` or `meta` in a `udta`, and a second `udta` or `meta` in a `moov`,
/// `trak`, or `traf`, which players accept and some files carry.
fn without_metadata(data: &[u8]) -> Result<Vec<u8>> {
	let mut input = data;
	let header = mp4_atom::Header::decode(&mut input).map_err(Error::mp4)?;
	// Every box keeps or shrinks its size, so the filtered box fits what `data` holds.
	let mut out = Vec::with_capacity(data.len());
	boxed(&mut out, header.kind, |out| children(input, true, out))?;
	Ok(out)
}

/// Append to `out` a box of `kind` whose body `body` appends, behind an 8-byte header.
fn boxed(out: &mut Vec<u8>, kind: mp4_atom::FourCC, body: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> Result<()> {
	let start = out.len();
	out.extend_from_slice(&[0; 4]);
	out.extend_from_slice(kind.as_ref());
	body(out)?;
	// A `moov` or `moof` is held whole, well below 4 GiB, before it is filtered.
	let size = u32::try_from(out.len() - start).map_err(|_| Error::mp4(mp4_atom::Error::InvalidSize))?;
	out[start..start + 4].copy_from_slice(&size.to_be_bytes());
	Ok(())
}

/// Append to `out` the child boxes in `body` without their `udta` and `meta` boxes, descending
/// into each `trak` and `traf` when `descend` is set.
///
/// A `trak` or `traf` sits directly in a `moov` or `moof`, so only that level descends, and the
/// recursion is one level deep however the boxes nest.
fn children(mut body: &[u8], descend: bool, out: &mut Vec<u8>) -> Result<()> {
	while let Some(header) = mp4_atom::Header::decode_maybe(&mut body).map_err(Error::mp4)? {
		let size = header.size.unwrap_or(body.len());
		let (child, rest) = body
			.split_at_checked(size)
			.ok_or(Error::mp4(mp4_atom::Error::OutOfBounds))?;
		body = rest;
		match header.kind {
			mp4_atom::Udta::KIND | mp4_atom::Meta::KIND => {}
			mp4_atom::Trak::KIND | mp4_atom::Traf::KIND if descend => {
				boxed(out, header.kind, |out| children(child, false, out))?
			}
			kind => boxed(out, kind, |out| {
				out.extend_from_slice(child);
				Ok(())
			})?,
		}
	}
	// Keep what is too short for a box, such as the padding mp4-atom tolerates.
	out.extend_from_slice(body);
	Ok(())
}

/// The samples a file may still declare, so a table of billions of samples is refused before it
/// is walked.
///
/// A [`Reader`] allows one sample per byte of the file, which bounds its index. A streamed
/// [`Import`](super::Import) allows one per byte of the `moov` past a small base. It charges the
/// samples a size table lists, which cost the `moov` four bytes each, but of a table giving every
/// sample one size only the empty ones, and then each sample of such a table the edit list drops,
/// which no media byte bounds. A fragment's samples are charged to the `moof` instead. It walks the
/// tables as it publishes, holding no index, and publishes any other sample only once its bytes
/// arrived, so the input bounds those.
#[derive(Default)]
pub(super) struct Allowance(pub u64);

impl Allowance {
	pub(super) fn take(&mut self, count: u64) -> Result<()> {
		self.0 = self.0.checked_sub(count).ok_or(Error::TooManyFileSamples(count))?;
		Ok(())
	}
}

/// A sample as its tables list it, before the edit list.
#[derive(Clone, Copy, Debug)]
pub(super) struct Raw {
	pub offset: u64,
	pub size: u32,
	pub dts: i64,
	pub pts: i64,
	pub duration: u32,
	pub keyframe: bool,
	/// Whether the [`Allowance`] was charged for it when its table or fragment was read.
	pub charged: bool,
}

/// One audio or video track a `moov` declares, with the samples its tables and fragments list.
pub(super) struct Declared {
	/// Position in the original moov, including skipped tracks.
	pub index: usize,
	pub id: u32,
	pub config: Config,
	pub timescale: moq_net::Timescale,
	pub edit: Edit,
	defaults: sample::Defaults,
	/// The sample description its `trex` names for fragments whose `tfhd` names none.
	description: u32,
	/// Whether the track is audio, whose samples all decode alone whatever their flags say.
	audio: bool,
	/// The samples its sample tables list, walked as they are taken.
	table: Table,
	/// The samples its fragments list and not yet taken, in decode order.
	samples: VecDeque<Raw>,
	/// Where the last sample listed ends on the decode timeline, which a fragment without a
	/// `tfdt` continues from.
	next_dts: i64,
	/// The latest decode time listed, the last sample's or a later fragment's `tfdt`, which a
	/// fragment's `tfdt` must pass.
	last_dts: Option<i64>,
}

/// A track a file declares that a [`Reader`] or [`Import`](super::Import) skips.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Skipped {
	/// The track's `track_id`.
	pub id: u32,
	/// The track's handler, such as `vide`, `soun`, `text`, or `tmcd`.
	pub handler: [u8; 4],
	/// The four-character code of the track's first sample entry, such as `mp4v` or `ac-3`, when it
	/// has one.
	pub codec: Option<[u8; 4]>,
	/// Why the track is skipped.
	pub error: crate::Error,
}

/// The four-character code `codec` encodes with.
fn entry_kind(codec: &mp4_atom::Codec) -> Option<[u8; 4]> {
	if let mp4_atom::Codec::Unknown(kind, _) = codec {
		return Some((*kind).into());
	}
	let mut buf = Vec::new();
	codec.encode(&mut buf).ok()?;
	buf.get(4..8)?.try_into().ok()
}

/// The catalog entry of `trak`, a video or an audio track whose media lies in this file, by the
/// `self_contained` flag of each of its data references.
fn describe(trak: &mp4_atom::Trak, video: bool, self_contained: &[bool]) -> Result<Config> {
	let entry = config::sample_entry(trak)?;
	// A data reference without its self-contained flag points into another file, whose offsets
	// would read this one's bytes. A reference past the list is taken as this file.
	let reference = match video {
		true => entry.visual().map(|visual| visual.data_reference_index),
		false => entry.audio().map(|audio| audio.data_reference_index),
	};
	let external = reference
		.and_then(|index| usize::from(index).checked_sub(1))
		.and_then(|index| self_contained.get(index))
		.is_some_and(|this_file| !this_file);
	if external {
		return Err(Error::ExternalData.into());
	}
	Ok(match video {
		true => Config::Video(config::video(entry, Container::Legacy)?),
		false => Config::Audio(config::audio(trak, Container::Legacy)?),
	})
}

/// The audio and video tracks `moov` declares, with their sample tables, taken out of it, checked
/// against the file's `layout` when it is known, and the tracks it skips. Without a layout, as an import
/// streams the file, the tables are charged to `allowance` as [`Allowance`] describes.
///
/// A track that is neither audio nor video, in a codec moq-mux doesn't carry, whose sample entry
/// the catalog can't describe, whose media lies in another file, or without a timescale is
/// skipped, so one track can't refuse the file. A sample table that doesn't fit the file still
/// fails it.
pub(super) fn declare(
	moov: &mut Moov,
	allowance: &mut Allowance,
	layout: Option<&Layout>,
) -> Result<(Vec<Declared>, Vec<Skipped>)> {
	let Moov {
		atom: moov,
		self_contained,
	} = moov;
	let mut tracks = Vec::new();
	let mut skipped = Vec::new();
	for index in 0..moov.trak.len() {
		let trak = &moov.trak[index];
		let id = trak.tkhd.track_id;
		let handler = trak.mdia.hdlr.handler;
		let video = match handler.as_ref() {
			b"vide" => Ok(true),
			b"soun" => Ok(false),
			_ => Err(crate::Error::from(Error::UnknownTrackHandler(handler.into()))),
		};
		// A track without a timescale or with an edit list past any time is skipped as well.
		let described = video.and_then(|video| {
			let timescale = moq_net::Timescale::new(u64::from(trak.mdia.mdhd.timescale))?;
			let edit = Edit::lenient(trak, moov.mvhd.timescale)?;
			let references = self_contained.get(index).map_or(&[][..], Vec::as_slice);
			Ok((describe(trak, video, references)?, timescale, edit))
		});
		let (config, timescale, edit) = match described {
			Ok(described) => described,
			Err(error) => {
				tracing::warn!(track = id, %handler, %error, "skipping a track");
				skipped.push(Skipped {
					id,
					handler: handler.into(),
					codec: trak.mdia.minf.stbl.stsd.codecs.first().and_then(entry_kind),
					error,
				});
				continue;
			}
		};
		let audio = matches!(config, Config::Audio(_));
		let defaults = sample::Defaults::from_moov(moov, id);
		let table = Table::new(&mut moov.trak[index].mdia.minf.stbl, allowance, layout.is_none(), audio)?;
		tracks.push(Declared {
			index,
			id,
			config,
			timescale,
			edit,
			defaults,
			description: moov
				.mvex
				.iter()
				.flat_map(|mvex| &mvex.trex)
				.find(|trex| trex.track_id == id)
				.map_or(1, |trex| trex.default_sample_description_index),
			audio,
			next_dts: table.end,
			last_dts: table.last_dts(),
			table,
			samples: VecDeque::new(),
		});
	}
	Ok((tracks, skipped))
}

/// Append the samples of `moof`, which starts at file offset `start`, to the `tracks` it lists,
/// checked against the file's `layout` when it is known. `trex` holds the `moov`'s `mvex`, whose
/// defaults a track fragment for a skipped track takes.
pub(super) fn fragment<'a>(
	moof: &mp4_atom::Moof,
	start: u64,
	trex: &mp4_atom::Moov,
	layout: Option<&Layout>,
	allowance: &mut Allowance,
	tracks: impl IntoIterator<Item = &'a mut Declared>,
) -> Result<()> {
	let mut tracks: Vec<&mut Declared> = tracks.into_iter().collect();
	// Without a base offset, a track fragment's data follows the previous one's.
	let mut data_end = start;
	for traf in &moof.traf {
		let base = match traf.tfhd.base_data_offset {
			Some(base) => base,
			None if traf.tfhd.default_base_is_moof => start,
			None => data_end,
		};
		data_end = match tracks.iter_mut().find(|track| track.id == traf.tfhd.track_id) {
			Some(track) => track.fragment(traf, base, layout, allowance)?,
			// A skipped track's data still moves the next fragment's base.
			None => {
				let defaults = sample::Defaults::from_moov(trex, traf.tfhd.track_id);
				runs(traf, base, defaults, |_, _, _| Ok(()))?
			}
		};
	}
	Ok(())
}

/// Walk the samples of `traf`, whose data offsets count from `base`, with each one's offset,
/// resolved values, and composition offset, and return where its data ends.
fn runs(
	traf: &mp4_atom::Traf,
	base: u64,
	defaults: sample::Defaults,
	mut each: impl FnMut(u64, sample::Sample, i64) -> Result<()>,
) -> Result<u64> {
	let mut offset = base;
	for run in &traf.trun {
		if let Some(data_offset) = run.data_offset {
			offset = base
				.checked_add_signed(i64::from(data_offset))
				.ok_or(Error::InvalidDataOffset)?;
		}
		for entry in run.samples.iter() {
			let sample = defaults.resolve(&traf.tfhd, &entry);
			each(offset, sample, entry.cts.unwrap_or(0))?;
			offset = offset
				.checked_add(u64::from(sample.size))
				.ok_or(Error::InvalidDataOffset)?;
		}
	}
	Ok(offset)
}

/// Where a sample of `size` bytes at `offset` ends, checked against the file's `layout` when it
/// is known.
fn sample_end(offset: u64, size: u32, layout: Option<&Layout>) -> Result<u64> {
	match layout {
		Some(layout) => layout.check(offset, size),
		None => offset
			.checked_add(u64::from(size))
			.ok_or_else(|| Error::SampleOutsideMedia { offset, size }.into()),
	}
}

/// Whether a sample description `index` names the first one, the only one a track may have. An
/// index of zero names none, and is taken as the first, as the fMP4 import does.
fn first_description(index: u32) -> bool {
	matches!(index, 0 | 1)
}

/// How many samples the chunk at `chunk`, counting from zero, holds by the sample-to-chunk
/// `entries`, advancing `entry` to the entry covering it. Chunks are visited in order.
fn samples_in_chunk(entries: &[mp4_atom::StscEntry], entry: &mut usize, chunk: usize) -> u32 {
	// Each entry runs until the next one's first chunk, counting from one.
	let number = chunk as u64 + 1;
	while entries
		.get(*entry + 1)
		.is_some_and(|next| u64::from(next.first_chunk) <= number)
	{
		*entry += 1;
	}
	entries.get(*entry).map_or(0, |entry| entry.samples_per_chunk)
}

/// The next value a run-length table of `(count, value)` entries lists at `at`, the entry and how
/// many of its samples went by, or `None` past its end.
fn run_length<T, V>(entries: &[T], at: &mut (usize, u32), entry: impl Fn(&T) -> (u32, V)) -> Option<V> {
	loop {
		let (count, value) = entry(entries.get(at.0)?);
		if at.1 < count {
			at.1 += 1;
			return Some(value);
		}
		*at = (at.0 + 1, 0);
	}
}

/// A regular MP4 track's sample tables, walked one sample at a time in decode order.
///
/// The chunks must hold exactly the samples the sizes list, the durations cover every one of
/// them, a composition offset table cover every one too, and every chunk name the track's one
/// sample description, so a walk only meets samples the tables agree on.
pub(super) struct Table {
	sizes: mp4_atom::StszSamples,
	/// Each chunk's file offset.
	chunks: Vec<u64>,
	stsc: Vec<mp4_atom::StscEntry>,
	stts: Vec<mp4_atom::SttsEntry>,
	ctts: Vec<mp4_atom::CttsEntry>,
	sync: Option<Vec<u32>>,
	/// Whether every sample is a keyframe, as every audio sample is.
	audio: bool,
	/// Whether the samples were charged to the [`Allowance`] up front.
	charged: bool,
	/// How many samples the tables list, and the index of the next one.
	count: u32,
	index: u32,
	/// The index of the next chunk, the `stsc` entry covering the last one, the samples left in
	/// it, and where the next of them starts.
	chunk: usize,
	entry: usize,
	left: u32,
	offset: u64,
	/// The next sample's `stts` and `ctts` entries, each with how many of its samples went by.
	stts_at: (usize, u32),
	ctts_at: (usize, u32),
	/// When the next sample decodes.
	dts: i64,
	/// Where the last sample ends on the decode timeline.
	end: i64,
}

impl Table {
	/// The tables of `stbl`, taken out of it rather than copied, charged to `allowance`, every
	/// sample a keyframe for an `audio` track. When `streamed`, only the samples a size table
	/// lists, or that are empty, are charged.
	fn new(stbl: &mut mp4_atom::Stbl, allowance: &mut Allowance, streamed: bool, audio: bool) -> Result<Self> {
		let sizes = std::mem::take(&mut stbl.stsz).samples;
		let count = match &sizes {
			mp4_atom::StszSamples::Identical { count, .. } => *count,
			mp4_atom::StszSamples::Different { sizes } => {
				u32::try_from(sizes.len()).map_err(|_| Error::TooManyFileSamples(sizes.len() as u64))?
			}
		};
		let charged = !matches!(&sizes, mp4_atom::StszSamples::Identical { size, .. } if streamed && *size > 0);
		if charged {
			allowance.take(u64::from(count))?;
		}
		let chunks: Vec<u64> = match (&stbl.stco, &mut stbl.co64) {
			(Some(stco), _) => stco.entries.iter().copied().map(u64::from).collect(),
			(None, Some(co64)) => std::mem::take(&mut co64.entries),
			// A fragmented track's empty tables may leave the offsets out.
			(None, None) if count == 0 => Vec::new(),
			(None, None) => return Err(Error::InvalidSampleTable("samples without chunk offsets").into()),
		};
		let stsc = std::mem::take(&mut stbl.stsc.entries);
		if count > 0
			&& stsc
				.iter()
				.any(|entry| !first_description(entry.sample_description_index))
		{
			return Err(Error::InvalidSampleTable("a chunk names a sample description other than the first").into());
		}
		// Checked without samples too, where a fragmented track's chunks map none.
		let mut entry = 0;
		let mapped: u64 = (0..chunks.len())
			.map(|chunk| u64::from(samples_in_chunk(&stsc, &mut entry, chunk)))
			.sum();
		if mapped != u64::from(count) {
			return Err(Error::InvalidSampleTable(match mapped < u64::from(count) {
				true => "the chunks hold fewer samples than the sizes list",
				false => "the chunks hold more samples than the sizes list",
			})
			.into());
		}

		// The durations must cover exactly the samples listed, as ISO/IEC 14496-12 requires.
		let stts = std::mem::take(&mut stbl.stts.entries);
		let timed: u64 = stts.iter().map(|entry| u64::from(entry.sample_count)).sum();
		if timed != u64::from(count) {
			return Err(Error::InvalidSampleTable(match timed < u64::from(count) {
				true => "the durations list fewer samples than the sizes",
				false => "the durations list more samples than the sizes",
			})
			.into());
		}
		// The decode time past the last sample.
		let end: i128 = stts
			.iter()
			.map(|entry| i128::from(entry.sample_count) * i128::from(entry.sample_delta))
			.sum();
		let end = i64::try_from(end).map_err(|_| Error::PtsOverflow)?;
		// A sample past a present `ctts` would present as it decodes, so a B-frame there would be
		// mistimed.
		let ctts = stbl.ctts.take().map(|ctts| ctts.entries);
		if let Some(ctts) = &ctts
			&& ctts.iter().map(|entry| u64::from(entry.sample_count)).sum::<u64>() < u64::from(count)
		{
			return Err(Error::InvalidSampleTable("the composition offsets list fewer samples than the sizes").into());
		}

		Ok(Self {
			sizes,
			chunks,
			stsc,
			stts,
			ctts: ctts.unwrap_or_default(),
			sync: stbl.stss.take().map(|stss| stss.entries),
			audio,
			charged,
			count,
			index: 0,
			chunk: 0,
			entry: 0,
			left: 0,
			offset: 0,
			stts_at: (0, 0),
			ctts_at: (0, 0),
			dts: 0,
			end,
		})
	}

	/// How many samples the tables list.
	fn len(&self) -> usize {
		self.count as usize
	}

	/// When the last sample listed decodes, or `None` without samples.
	fn last_dts(&self) -> Option<i64> {
		// The durations cover exactly the samples listed, so the last entry with a sample is the
		// last sample's.
		let last = self.stts.iter().rev().find(|entry| entry.sample_count > 0)?;
		Some(self.end - i64::from(last.sample_delta))
	}

	/// The next sample in decode order, checked against the file's `layout` when it is known, or
	/// `None` after the last.
	fn next(&mut self, layout: Option<&Layout>) -> Result<Option<Raw>> {
		if self.index == self.count {
			return Ok(None);
		}
		while self.left == 0 {
			// The chunks hold exactly the listed samples, so one with samples follows.
			let offset = *self
				.chunks
				.get(self.chunk)
				.ok_or(Error::InvalidSampleTable("a chunk past the last"))?;
			self.left = samples_in_chunk(&self.stsc, &mut self.entry, self.chunk);
			self.offset = offset;
			self.chunk += 1;
		}
		let index = self.index;
		let size = match &self.sizes {
			mp4_atom::StszSamples::Identical { size, .. } => *size,
			mp4_atom::StszSamples::Different { sizes } => sizes[index as usize],
		};
		let duration = run_length(&self.stts, &mut self.stts_at, |entry| {
			(entry.sample_count, entry.sample_delta)
		})
		.unwrap_or(0);
		// A version 0 `ctts` holds unsigned offsets and a version 1 one signed, which mp4-atom
		// reads alike.
		let offset = run_length(&self.ctts, &mut self.ctts_at, |entry| {
			(entry.sample_count, entry.sample_offset)
		})
		.unwrap_or(0);
		let raw = Raw {
			offset: self.offset,
			size,
			dts: self.dts,
			pts: self.dts.checked_add(offset).ok_or(Error::PtsOverflow)?,
			duration,
			// Without an `stss`, every sample is a sync sample.
			keyframe: self.audio
				|| self
					.sync
					.as_ref()
					.is_none_or(|sync| sync.binary_search(&(index + 1)).is_ok()),
			charged: self.charged,
		};
		self.offset = sample_end(self.offset, size, layout)?;
		self.dts = self.dts.checked_add(i64::from(duration)).ok_or(Error::PtsOverflow)?;
		self.index += 1;
		self.left -= 1;
		Ok(Some(raw))
	}

	/// Skip the samples the walk hasn't reached.
	fn clear(&mut self) {
		self.index = self.count;
	}
}

impl Declared {
	/// Append the samples of one track fragment whose data offsets count from `base`, and return
	/// where its data ends. A fragment without a `tfdt` continues from where the track's last
	/// sample ends, and one with a `tfdt` must start after the last sample, or the previous
	/// `tfdt`, decodes, though it may start before the last sample ends.
	///
	/// The fragment must name the track's one sample description, in its `tfhd` or its `trex`.
	fn fragment(
		&mut self,
		traf: &mp4_atom::Traf,
		base: u64,
		layout: Option<&Layout>,
		allowance: &mut Allowance,
	) -> Result<u64> {
		if !first_description(traf.tfhd.sample_description_index.unwrap_or(self.description)) {
			return Err(Error::InvalidSampleTable("a fragment names a sample description other than the first").into());
		}
		allowance.take(sample::count(traf))?;
		let mut dts = match &traf.tfdt {
			Some(tfdt) => i64::try_from(tfdt.base_media_decode_time).map_err(|_| Error::PtsOverflow)?,
			None => self.next_dts,
		};
		// A stale `tfdt` lands two different samples on the same time or rewinds the decode order,
		// as the fMP4 import refuses. A live recording may start a fragment slightly before the
		// previous sample's stated duration ends, which the fMP4 import accepts too.
		if traf.tfdt.is_some() {
			if let Some(previous) = self.last_dts.filter(|&previous| dts <= previous) {
				return Err(Error::NonMonotonicDecodeTime {
					track: self.id,
					decode_time: moq_net::Timestamp::new(dts.unsigned_abs(), self.timescale)?,
					previous: moq_net::Timestamp::new(previous.unsigned_abs(), self.timescale)?,
				}
				.into());
			}
			self.last_dts = Some(dts);
		}
		let end = runs(traf, base, self.defaults, |offset, sample, cts| {
			let duration = sample.duration.unwrap_or(0);
			self.last_dts = Some(dts);
			self.samples.push_back(Raw {
				offset,
				size: sample.size,
				dts,
				pts: dts.checked_add(cts).ok_or(Error::PtsOverflow)?,
				duration,
				keyframe: self.audio || sample.is_sync(),
				charged: true,
			});
			sample_end(offset, sample.size, layout)?;
			dts = dts.checked_add(i64::from(duration)).ok_or(Error::PtsOverflow)?;
			Ok(())
		})?;
		self.next_dts = dts;
		Ok(end)
	}

	/// The next sample listed in decode order, its sample tables' before its fragments', checked
	/// against the file's `layout` when it is known.
	pub(super) fn next(&mut self, layout: Option<&Layout>) -> Result<Option<Raw>> {
		match self.table.next(layout)? {
			Some(raw) => Ok(Some(raw)),
			None => Ok(self.samples.pop_front()),
		}
	}

	/// Drop every sample listed and not yet taken.
	pub(super) fn clear(&mut self) {
		self.table.clear();
		self.samples = VecDeque::new();
	}

	/// The track with its edit list applied to its samples, checked against the file's `layout`.
	fn present(mut self, layout: &Layout) -> Result<Track> {
		let mut presenter = Presenter::new(self.edit);
		let mut samples = Vec::new();
		// Reserved for no more samples than the media has bytes, so a table declaring more than the
		// file holds reserves nothing for them before its walk fails. Empty samples, which hold no
		// bytes, grow it past that.
		let media = usize::try_from(layout.media).unwrap_or(usize::MAX);
		let listed = (self.table.len() + self.samples.len()).min(media);
		samples
			.try_reserve_exact(listed)
			.map_err(|_| Error::TooManyFileSamples(listed as u64))?;
		while let Some(raw) = self.next(Some(layout))? {
			if let Presented::Ended = presenter.present(raw, &mut samples)? {
				// The samples past the end present nothing, but are checked to lie within the file
				// all the same.
				while self.next(Some(layout))?.is_some() {}
				break;
			}
		}
		Ok(Track {
			id: self.id,
			config: self.config,
			timescale: self.timescale,
			samples,
		})
	}
}

/// The most pictures presenting past an edit's end held to see whether a picture decoding after
/// them presents before it: the most an H.264 or H.265 decoder holds back to reorder.
const MAX_REORDERED: usize = 16;

/// The most samples kept from the latest keyframe before an edit's start, for the presentation
/// to open with: a keyframe interval of 17 seconds at 60 fps. A longer one opens at the next
/// keyframe at or after the start instead, so a fragmented stream that never reaches its edit's
/// start holds no more the longer it streams.
const MAX_PREROLL: usize = 1024;

/// Applies a track's edit list to its samples in decode order.
pub(super) struct Presenter {
	edit: Edit,
	state: State,
}

/// How far a [`Presenter`] got through its track.
enum State {
	/// Nothing presents yet. `preroll` holds up to [`MAX_PREROLL`] samples from the latest
	/// keyframe before the edit's start, with that keyframe's media time, which open the
	/// presentation when the first sample at or after the start isn't a keyframe.
	Waiting { preroll: Option<(i64, Vec<Sample>)> },
	/// The presentation opened at the keyframe at media time `opening`. `held` are the pictures
	/// since the opening or the last one presenting before the edit's end, which present at or
	/// after it: a picture decoding after them may still present before the end and reference them.
	Presenting { opening: i64, held: Vec<Sample> },
	/// The presentation ended at the edit's end.
	Ended,
}

/// What [`Presenter::present`] made of a sample.
pub(super) enum Presented {
	/// The sample presents, and was added with the pictures held before it, or it presents at or
	/// after the edit's end and is held until a picture decoding after it presents before the end.
	Kept,
	/// The sample presents nothing yet: it is empty, a leading picture, or before the edit's start
	/// or the keyframe the presentation opens at, where it may still join the opening.
	Skipped,
	/// The presentation ended: no picture decoding after the held ones presents before the edit's
	/// end, so they are dropped, and every later sample is too.
	Ended,
}

impl Presenter {
	pub fn new(edit: Edit) -> Self {
		Self {
			edit,
			state: State::Waiting { preroll: None },
		}
	}

	/// A nonempty keyframe supersedes all pictures waiting for the edit to start.
	pub(super) fn replaces_preroll(&self, raw: Raw) -> bool {
		raw.keyframe && raw.size != 0 && matches!(self.state, State::Waiting { .. })
	}

	/// Pictures a later fragment may still bring into the presentation.
	pub(super) fn undecided(&self) -> &[Sample] {
		match &self.state {
			State::Waiting {
				preroll: Some((_, samples)),
			} => samples,
			State::Presenting { held, .. } => held,
			_ => &[],
		}
	}

	/// Place `raw`, the next sample in decode order, on the presentation timeline, adding to `out`
	/// the samples that present.
	///
	/// An empty sample carries nothing to decode, so it is dropped before it opens or joins the
	/// presentation. A decoder starts at a keyframe, so the presentation opens at the first one at
	/// or after the edit's start, or, when a picture that isn't one presents first, at the latest
	/// keyframe before the start, as `ffmpeg -ss` with `-c copy` cuts a file. The pictures from
	/// that keyframe that present before the start present at it, unless there are more than
	/// [`MAX_PREROLL`], where the presentation opens at the next keyframe instead, so a stream
	/// that never reaches the start holds no more the longer it streams. A leading picture
	/// presenting before both the start and the keyframe the presentation opened at references a
	/// picture before that keyframe, and is dropped.
	///
	/// A picture presenting at or after the edit's end is held, and published with the next one
	/// that presents before the end, which may reference it, so B-frames before the end are kept.
	/// That holds for the first picture at or after the start too, which opens the presentation
	/// as one before the end would. A keyframe past the end, or more held pictures than a decoder
	/// reorders, ends the presentation.
	pub fn present(&mut self, raw: Raw, out: &mut impl Extend<Sample>) -> Result<Presented> {
		if raw.size == 0 && !matches!(self.state, State::Ended) {
			return Ok(Presented::Skipped);
		}
		// A version 1 `ctts` can present a sample before zero, which precedes any edit.
		let presented = match u64::try_from(raw.pts) {
			Ok(pts) => self.edit.present(pts)?,
			Err(_) => None,
		};
		let sample = Sample {
			offset: raw.offset,
			size: raw.size,
			pts: presented.unwrap_or(self.edit.presentation_start()),
			dts: self.edit.decode(raw.dts)?,
			duration: raw.duration,
			keyframe: raw.keyframe,
		};
		let past_end = presented.is_some()
			&& self
				.edit
				.end()
				.is_some_and(|end| i128::from(raw.pts) >= i128::from(end));
		match &mut self.state {
			State::Ended => Ok(Presented::Ended),
			State::Waiting { preroll } if presented.is_none() => {
				match preroll {
					_ if raw.keyframe => *preroll = Some((raw.pts, vec![sample])),
					Some((_, samples)) if samples.len() == MAX_PREROLL => {
						tracing::warn!(
							samples = MAX_PREROLL,
							"the keyframe interval before the edit's start is too long, opening at the next keyframe"
						);
						*preroll = None;
					}
					Some((_, samples)) => samples.push(sample),
					None => {}
				}
				Ok(Presented::Skipped)
			}
			State::Waiting { preroll } => {
				let opening = match (raw.keyframe, preroll.take()) {
					(true, _) if past_end => {
						self.state = State::Ended;
						return Ok(Presented::Ended);
					}
					(true, _) => raw.pts,
					(false, Some((opening, samples))) => {
						out.extend(samples);
						opening
					}
					(false, None) if past_end => {
						self.state = State::Ended;
						return Ok(Presented::Ended);
					}
					(false, None) => return Ok(Presented::Skipped),
				};
				// A picture past the end opens the presentation held, as in `Presenting`, so the
				// B-frames decoding after it that present before the end still decode.
				let held = match past_end {
					true => vec![sample],
					false => {
						out.extend([sample]);
						Vec::new()
					}
				};
				self.state = State::Presenting { opening, held };
				Ok(Presented::Kept)
			}
			State::Presenting { opening, .. } if presented.is_none() && raw.pts < *opening => Ok(Presented::Skipped),
			State::Presenting { held, .. } if past_end => {
				if raw.keyframe || held.len() == MAX_REORDERED {
					self.state = State::Ended;
					return Ok(Presented::Ended);
				}
				held.push(sample);
				Ok(Presented::Kept)
			}
			State::Presenting { held, .. } => {
				out.extend(held.drain(..).chain([sample]));
				Ok(Presented::Kept)
			}
		}
	}
}

#[cfg(test)]
pub(super) mod tests {
	//! Index tests on files built in memory, each a `moov` and an `mdat` or `moof` boxes, and on
	//! the encodes in `test_data`.
	//!
	//! - `faststart.mp4`: 64x48 H.264 Baseline at 10 fps with a keyframe every 5 frames, and 16 kHz
	//!   mono AAC, one second each, `moov` first: `ffmpeg -f lavfi -i
	//!   testsrc2=size=64x48:rate=10:duration=1 -f lavfi -i sine=frequency=440:sample_rate=16000:duration=1
	//!   -c:v libx264 -profile:v baseline -crf 40 -g 5 -pix_fmt yuv420p -c:a aac -b:a 16k -ac 1
	//!   -fflags +bitexact -flags:v +bitexact -flags:a +bitexact -movflags +faststart faststart.mp4`.
	//!   The audio's edit list trims the encoder's priming packet.
	//! - `bframes.mp4`: the same video in High profile with two B-frames (`-profile:v high -bf 2
	//!   -g 10`), no audio, and the `moov` last. Its edit list starts the presentation two frames
	//!   into the decode timeline.

	use std::io::Cursor;

	use mp4_atom::{Decode, Encode};

	use super::*;

	/// The size of every test sample.
	pub(crate) const SIZE: u32 = 10;

	/// A box of `kind` around `body`.
	pub(crate) fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
		let mut data = (8 + body.len() as u32).to_be_bytes().to_vec();
		data.extend_from_slice(kind);
		data.extend_from_slice(body);
		data
	}

	/// An `mdat` of `samples` test samples.
	pub(crate) fn mdat(samples: u32) -> Vec<u8> {
		mp4_box(b"mdat", &vec![0; (samples * SIZE) as usize])
	}

	/// Sample tables of `count` samples of 100 ticks in one chunk, which an `mdat` at the start of
	/// the file holds.
	pub(crate) fn stbl(count: u32) -> mp4_atom::Stbl {
		mp4_atom::Stbl {
			stsd: mp4_atom::Stsd {
				codecs: vec![
					mp4_atom::Opus {
						audio: mp4_atom::Audio {
							data_reference_index: 1,
							channel_count: 2,
							sample_size: 16,
							sample_rate: mp4_atom::FixedPoint::from(48_000),
						},
						dops: mp4_atom::Dops {
							output_channel_count: 2,
							pre_skip: 0,
							input_sample_rate: 48_000,
							output_gain: 0,
							channel_mapping: None,
						},
						btrt: None,
					}
					.into(),
				],
			},
			stts: mp4_atom::Stts {
				entries: vec![mp4_atom::SttsEntry {
					sample_count: count,
					sample_delta: 100,
				}],
			},
			stsc: mp4_atom::Stsc {
				entries: vec![mp4_atom::StscEntry {
					first_chunk: 1,
					samples_per_chunk: count,
					sample_description_index: 1,
				}],
			},
			stsz: mp4_atom::Stsz {
				samples: mp4_atom::StszSamples::Identical { count, size: SIZE },
			},
			stco: Some(mp4_atom::Stco { entries: vec![8] }),
			..Default::default()
		}
	}

	/// A `moov` with one Opus track counting 1000 ticks a second, its tables `stbl`, and the edit
	/// list `edits`.
	pub(crate) fn moov(stbl: mp4_atom::Stbl, edits: Vec<mp4_atom::ElstEntry>) -> mp4_atom::Moov {
		let trak = mp4_atom::Trak {
			tkhd: mp4_atom::Tkhd {
				track_id: 1,
				..Default::default()
			},
			edts: (!edits.is_empty()).then_some(mp4_atom::Edts {
				elst: Some(mp4_atom::Elst { entries: edits }),
			}),
			mdia: mp4_atom::Mdia {
				mdhd: mp4_atom::Mdhd {
					timescale: 1000,
					language: "und".into(),
					..Default::default()
				},
				elng: None,
				hdlr: mp4_atom::Hdlr {
					handler: b"soun".into(),
					name: String::new(),
				},
				minf: mp4_atom::Minf {
					stbl,
					..Default::default()
				},
			},
			..Default::default()
		};
		mp4_atom::Moov {
			mvhd: mp4_atom::Mvhd {
				timescale: 1000,
				..Default::default()
			},
			trak: vec![trak],
			..Default::default()
		}
	}

	/// `moov` with its first track made an H.264 video track.
	pub(crate) fn video(mut moov: mp4_atom::Moov) -> mp4_atom::Moov {
		let trak = &mut moov.trak[0];
		trak.mdia.hdlr.handler = b"vide".into();
		let avcc =
			mp4_atom::Avcc::new(crate::codec::h264::fixtures::SPS_IPB, crate::codec::h264::fixtures::PPS).unwrap();
		trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Avc1(mp4_atom::Avc1 {
			avcc,
			visual: mp4_atom::Visual {
				width: 64,
				height: 64,
				..Default::default()
			},
			..Default::default()
		})];
		moov
	}

	fn index(data: Vec<u8>) -> Result<Vec<Track>> {
		Ok(Reader::new(Cursor::new(data))?.tracks().to_vec())
	}

	/// Index an `mdat` of `samples` test samples followed by `moov`.
	fn index_plain(samples: u32, moov: &mp4_atom::Moov) -> Result<Vec<Sample>> {
		let mut data = mdat(samples);
		moov.encode(&mut data).unwrap();
		Ok(index(data)?.remove(0).samples)
	}

	/// An edit list entry in the movie timescale of 1000.
	pub(crate) fn edit(segment_duration: u64, media_time: Option<u64>) -> mp4_atom::ElstEntry {
		mp4_atom::ElstEntry {
			segment_duration,
			media_time,
			media_rate: mp4_atom::FixedPoint::from(1),
		}
	}

	fn pts(samples: &[Sample]) -> Vec<u64> {
		samples.iter().map(|sample| sample.pts).collect()
	}

	/// An empty edit delays the track, and the media edit trims its start and its end.
	#[test]
	fn edits_delay_and_trim() {
		let delayed = moov(stbl(10), vec![edit(500, None), edit(0, Some(200))]);
		let samples = index_plain(10, &delayed).unwrap();
		assert_eq!(pts(&samples), [500, 600, 700, 800, 900, 1000, 1100, 1200]);
		assert_eq!(samples[0].offset, 8 + 2 * u64::from(SIZE));

		let trimmed = moov(stbl(10), vec![edit(300, Some(200))]);
		assert_eq!(pts(&index_plain(10, &trimmed).unwrap()), [0, 100, 200]);

		// A splice plays the media whole from the first edit's start.
		let spliced = moov(stbl(10), vec![edit(300, Some(200)), edit(300, Some(700))]);
		assert_eq!(index_plain(10, &spliced).unwrap().len(), 8);
	}

	/// The presentation starts at a keyframe at the edit's start.
	#[test]
	fn the_presentation_starts_at_a_keyframe() {
		let mut tables = stbl(10);
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		let samples = index_plain(10, &video(moov(tables, vec![edit(0, Some(500))]))).unwrap();
		assert_eq!(pts(&samples), [0, 100, 200, 300, 400]);
		assert!(samples[0].keyframe);
		assert_eq!(samples[0].offset, 8 + 5 * u64::from(SIZE));
	}

	/// An edit starting between keyframes, as `ffmpeg -ss` with `-c copy` writes, opens the
	/// presentation at the keyframe before its start, whose pictures before the start present at
	/// it, rather than dropping the pictures until the next keyframe.
	#[test]
	fn an_edit_between_keyframes_opens_at_the_keyframe_before() {
		let mut tables = stbl(10);
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		let samples = index_plain(10, &video(moov(tables, vec![edit(0, Some(200))]))).unwrap();
		assert_eq!(pts(&samples), [0, 0, 0, 100, 200, 300, 400, 500, 600, 700]);
		assert!(samples[0].keyframe);
		assert_eq!((samples[0].offset, samples[0].dts), (8, -200));

		// A trim shorter than the keyframe interval still presents its pictures.
		let mut tables = stbl(10);
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		let samples = index_plain(10, &video(moov(tables, vec![edit(200, Some(200))]))).unwrap();
		assert_eq!(pts(&samples), [0, 0, 0, 100]);
	}

	/// An edit starting more than [`MAX_PREROLL`] pictures past the keyframe before it opens the
	/// presentation at the next keyframe instead, as it would without that keyframe.
	#[test]
	fn a_long_preroll_opens_at_the_next_keyframe() {
		let count = MAX_PREROLL as u32 + 10;
		let mut tables = stbl(count);
		tables.stss = Some(mp4_atom::Stss {
			entries: vec![1, count - 5],
		});
		let start = u64::from(count - 8) * 100;
		let samples = index_plain(count, &video(moov(tables, vec![edit(0, Some(start))]))).unwrap();
		assert_eq!(pts(&samples), [200, 300, 400, 500, 600, 700]);
		assert!(samples[0].keyframe);
	}

	/// An empty keyframe holds nothing to decode against, so the presentation opens at the next
	/// keyframe with bytes rather than at a picture that references the empty one.
	#[test]
	fn an_empty_keyframe_opens_no_presentation() {
		let mut tables = stbl(3);
		tables.stsz.samples = mp4_atom::StszSamples::Different {
			sizes: vec![0, SIZE, SIZE],
		};
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 3] });
		let samples = index_plain(2, &video(moov(tables, Vec::new()))).unwrap();
		assert_eq!(pts(&samples), [200]);
		assert!(samples[0].keyframe);
	}

	/// A version 1 `ctts` presents samples before they decode, and one before zero precedes the
	/// presentation.
	#[test]
	fn negative_composition_offsets() {
		let mut tables = stbl(4);
		tables.ctts = Some(mp4_atom::Ctts {
			entries: [200, 200, -100, -100]
				.map(|sample_offset| mp4_atom::CttsEntry {
					sample_count: 1,
					sample_offset,
				})
				.into(),
		});
		let samples = index_plain(4, &moov(tables.clone(), Vec::new())).unwrap();
		assert_eq!(pts(&samples), [200, 300, 100, 200]);

		// An edit starting at the first presentation shifts every decode time below it.
		let samples = index_plain(4, &moov(tables, vec![edit(0, Some(100))])).unwrap();
		assert_eq!(pts(&samples), [100, 200, 0, 100]);
		let dts: Vec<i64> = samples.iter().map(|sample| sample.dts).collect();
		assert_eq!(dts, [-100, 0, 100, 200]);

		let mut before = stbl(2);
		before.ctts = Some(mp4_atom::Ctts {
			entries: vec![mp4_atom::CttsEntry {
				sample_count: 2,
				sample_offset: -100,
			}],
		});
		assert_eq!(pts(&index_plain(2, &moov(before, Vec::new())).unwrap()), [0]);
	}

	/// Six pictures 40 ms apart in decode order presenting at 0, 120, 40, 80, 240, and 160 ms, the
	/// first and the last of them keyframes, with an edit from `start` to 100 ms. The picture at
	/// 120 ms decodes before the B-frames at 40 and 80 ms, which reference it.
	pub(crate) fn b_frames_cut_by_an_edit(start: u64) -> Vec<u8> {
		let mut tables = stbl(6);
		tables.stts.entries[0].sample_delta = 40;
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 6] });
		tables.ctts = Some(mp4_atom::Ctts {
			entries: [0, 80, -40, -40, 80, -40]
				.map(|sample_offset| mp4_atom::CttsEntry {
					sample_count: 1,
					sample_offset,
				})
				.into(),
		});
		let mut data = mdat(6);
		video(moov(tables, vec![edit(100 - start, Some(start))]))
			.encode(&mut data)
			.unwrap();
		data
	}

	/// The B-frames before an edit's end are kept with the picture past the end they decode
	/// against, and the pictures past the end with none after them presenting before it are not.
	#[test]
	fn b_frames_before_the_edit_end_are_kept() {
		let tracks = index(b_frames_cut_by_an_edit(0)).unwrap();
		assert_eq!(pts(&tracks[0].samples), [0, 120, 40, 80]);
	}

	/// An edit shorter than a keyframe interval, starting between keyframes, whose first picture at
	/// or after its start presents past its end, opens with the keyframe before the start and keeps
	/// the B-frames that decode after that picture and present before the end.
	#[test]
	fn a_short_edit_between_keyframes_keeps_its_b_frames() {
		let tracks = index(b_frames_cut_by_an_edit(40)).unwrap();
		assert_eq!(pts(&tracks[0].samples), [0, 80, 0, 40]);
	}

	/// Durations for fewer or more samples than the sizes list are refused, as are composition
	/// offsets for fewer, and a sample past the edit's end must still lie within an `mdat`, though
	/// it presents nothing.
	#[test]
	fn tables_are_checked_past_what_presents() {
		for timed in [1, 4] {
			let mut tables = stbl(3);
			tables.stts.entries[0].sample_count = timed;
			assert!(matches!(
				index_plain(3, &moov(tables, Vec::new())),
				Err(crate::Error::Cmaf(Error::InvalidSampleTable(_)))
			));
		}
		for (offsets, ok) in [(2, false), (3, true), (4, true)] {
			let mut tables = stbl(3);
			tables.ctts = Some(mp4_atom::Ctts {
				entries: vec![mp4_atom::CttsEntry {
					sample_count: offsets,
					sample_offset: 100,
				}],
			});
			let result = index_plain(3, &moov(tables, Vec::new()));
			assert_eq!(result.is_ok(), ok, "{offsets} offsets: {result:?}");
			if !ok {
				assert!(matches!(result, Err(crate::Error::Cmaf(Error::InvalidSampleTable(_)))));
			}
		}

		// The second sample ends the edit, so the third is checked walking past its end.
		let trimmed = moov(stbl(3), vec![edit(100, Some(0))]);
		assert_eq!(pts(&index_plain(3, &trimmed).unwrap()), [0]);
		// The third sample lies where the `moov` does.
		assert!(matches!(
			index_plain(2, &trimmed),
			Err(crate::Error::Cmaf(Error::SampleOutsideMedia { .. }))
		));
	}

	/// Chunk offsets in 64 bits place the samples as 32-bit ones do, and each chunk's samples
	/// follow one another.
	#[test]
	fn co64_places_the_samples() {
		let mut tables = stbl(3);
		tables.stco = None;
		tables.co64 = Some(mp4_atom::Co64 { entries: vec![8] });
		let samples = index_plain(3, &moov(tables, Vec::new())).unwrap();
		let offsets: Vec<u64> = samples.iter().map(|sample| sample.offset).collect();
		assert_eq!(offsets, [8, 18, 28]);
	}

	/// Without an `stss` every sample is a keyframe, and with one only those it lists.
	#[test]
	fn sync_samples() {
		let all = index_plain(3, &video(moov(stbl(3), Vec::new()))).unwrap();
		assert!(all.iter().all(|sample| sample.keyframe));
		let mut tables = stbl(3);
		tables.stss = Some(mp4_atom::Stss { entries: vec![1, 3] });
		let listed = index_plain(3, &video(moov(tables.clone(), Vec::new()))).unwrap();
		let keyframes: Vec<bool> = listed.iter().map(|sample| sample.keyframe).collect();
		assert_eq!(keyframes, [true, false, true]);
		// Every audio sample decodes alone, whatever its `stss` says.
		let audio = index_plain(3, &moov(tables, Vec::new())).unwrap();
		assert!(audio.iter().all(|sample| sample.keyframe));
	}

	/// Counts and offsets past what the file holds fail the index instead of allocating.
	#[test]
	fn sizes_past_the_file_fail() {
		let mut huge = stbl(3);
		huge.stsz.samples = mp4_atom::StszSamples::Identical {
			count: u32::MAX,
			size: SIZE,
		};
		assert!(matches!(
			index_plain(3, &moov(huge, Vec::new())),
			Err(crate::Error::Cmaf(Error::TooManyFileSamples(_)))
		));
		let mut past = stbl(3);
		past.stco = Some(mp4_atom::Stco { entries: vec![1 << 30] });
		assert!(matches!(
			index_plain(3, &moov(past, Vec::new())),
			Err(crate::Error::Cmaf(Error::SampleOutsideMedia { .. }))
		));
		let mut short = stbl(3);
		short.stsc.entries[0].samples_per_chunk = 2;
		assert!(matches!(
			index_plain(3, &moov(short, Vec::new())),
			Err(crate::Error::Cmaf(Error::InvalidSampleTable(_)))
		));
	}

	/// A track with two sample descriptions is refused, since the catalog can't follow a switch.
	#[test]
	fn several_sample_descriptions_are_skipped() {
		let mut tables = stbl(1);
		tables.stsd.codecs.push(tables.stsd.codecs[0].clone());
		let mut data = mdat(1);
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		let reader = Reader::new(Cursor::new(data)).unwrap();
		assert!(reader.tracks().is_empty());
		assert!(matches!(
			reader.skipped(),
			[Skipped {
				id: 1,
				error: crate::Error::Cmaf(Error::MultipleCodecs),
				..
			}]
		));
	}

	/// A track that is not audio or video, in a codec moq-mux doesn't carry, or one the catalog
	/// can't describe is skipped and reported, and the others still index.
	#[test]
	fn other_tracks_are_skipped() {
		let mut file = moov(stbl(1), Vec::new());
		let mut text = file.trak[0].clone();
		text.tkhd.track_id = 2;
		text.mdia.hdlr.handler = b"text".into();
		let mut several = file.trak[0].clone();
		several.tkhd.track_id = 4;
		several
			.mdia
			.minf
			.stbl
			.stsd
			.codecs
			.push(several.mdia.minf.stbl.stsd.codecs[0].clone());
		let mut ac3 = file.trak[0].clone();
		ac3.tkhd.track_id = 3;
		ac3.mdia.minf.stbl.stsd.codecs = vec![
			mp4_atom::Ac3 {
				audio: file.trak[0].mdia.minf.stbl.stsd.codecs[0].audio().unwrap().clone(),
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
		let mut timeless = file.trak[0].clone();
		timeless.tkhd.track_id = 5;
		timeless.mdia.mdhd.timescale = 0;
		file.trak.extend([text, ac3, several, timeless]);
		let mut data = mdat(1);
		file.encode(&mut data).unwrap();
		let reader = Reader::new(Cursor::new(data)).unwrap();
		assert_eq!(reader.tracks().len(), 1);
		assert!(matches!(reader.tracks()[0].config, Config::Audio(_)));
		let skipped: Vec<_> = reader
			.skipped()
			.iter()
			.map(|track| (track.id, &track.handler, track.codec.as_ref()))
			.collect();
		assert_eq!(
			skipped,
			[
				(2, b"text", Some(b"Opus")),
				(3, b"soun", Some(b"ac-3")),
				(4, b"soun", Some(b"Opus")),
				(5, b"soun", Some(b"Opus"))
			]
		);
	}

	/// A `moof` with its `trun` sizes and durations left to the `trex` defaults.
	fn moof(count: u32, tfdt: Option<u64>) -> mp4_atom::Moof {
		mp4_atom::Moof {
			traf: vec![mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id: 1,
					default_base_is_moof: true,
					..Default::default()
				},
				tfdt: tfdt.map(|base_media_decode_time| mp4_atom::Tfdt { base_media_decode_time }),
				trun: vec![mp4_atom::Trun {
					data_offset: Some(0),
					samples: mp4_atom::TrunSamples::Inherited {
						count,
						first_flags: None,
					},
				}],
				..Default::default()
			}],
			..Default::default()
		}
	}

	/// A fragmented file's `moov`, whose `trex` defaults are non-sync samples of [`SIZE`] bytes
	/// lasting 100 ticks.
	fn fragmented_moov() -> Vec<u8> {
		let mut init = moov(stbl(0), Vec::new());
		init.mvex = Some(mp4_atom::Mvex {
			trex: vec![mp4_atom::Trex {
				track_id: 1,
				default_sample_description_index: 1,
				default_sample_duration: 100,
				default_sample_size: SIZE,
				default_sample_flags: 0x0001_0000,
			}],
			..Default::default()
		});
		let mut data = Vec::new();
		init.encode(&mut data).unwrap();
		data
	}

	/// Append to `data` a [`moof`] of `count` samples and the `mdat` holding them, and return where
	/// its samples start.
	fn append_fragment(data: &mut Vec<u8>, count: u32, tfdt: Option<u64>) -> u64 {
		let mut moof = moof(count, tfdt);
		let mut encoded = Vec::new();
		moof.encode(&mut encoded).unwrap();
		// The samples follow the `moof` and the `mdat` header.
		let start = data.len() as u64;
		moof.traf[0].trun[0].data_offset = Some(encoded.len() as i32 + 8);
		moof.encode(data).unwrap();
		data.extend(mdat(count));
		start + encoded.len() as u64 + 8
	}

	/// A fragment without a `tfdt` continues the track where the last one ended, and the samples
	/// take the `trex` defaults. Audio samples all decode alone, though the defaults flag them
	/// non-sync.
	#[test]
	fn fragments_without_tfdt_continue() {
		let mut data = fragmented_moov();
		for (count, tfdt) in [(3, Some(0)), (2, None)] {
			let media = append_fragment(&mut data, count, tfdt);
			let samples = index(data.clone()).unwrap().remove(0).samples;
			assert_eq!(samples.last().unwrap().offset, media + u64::from(SIZE * (count - 1)));
		}
		let samples = index(data).unwrap().remove(0).samples;
		assert_eq!(pts(&samples), [0, 100, 200, 300, 400]);
		assert!(samples.iter().all(|sample| sample.keyframe));
	}

	/// A fragment whose `tfdt` doesn't pass the last sample's decode time on its track is refused,
	/// whether that sample's fragment stated its own or continued the one before. One starting
	/// after the last sample decodes but before it ends, as a live recording's may, is not.
	#[test]
	fn a_stale_tfdt_is_refused() {
		for fragments in [
			&[Some(0), Some(0)][..],
			&[Some(0), None, Some(200)],
			&[Some(500), Some(300)],
			&[Some(0), Some(100)],
			&[Some(0), None, Some(300)],
		] {
			let mut data = fragmented_moov();
			for &tfdt in fragments {
				append_fragment(&mut data, 2, tfdt);
			}
			assert!(
				matches!(
					index(data),
					Err(crate::Error::Cmaf(Error::NonMonotonicDecodeTime { .. }))
				),
				"{fragments:?}"
			);
		}
		// A `tfdt` before the last sample ends, where it ends, or past it, is not stale.
		let mut data = fragmented_moov();
		for tfdt in [Some(0), Some(150), Some(350), Some(600)] {
			append_fragment(&mut data, 2, tfdt);
		}
		let samples = index(data).unwrap().remove(0).samples;
		assert_eq!(pts(&samples), [0, 100, 150, 250, 350, 450, 600, 700]);
	}

	/// Without base offsets, a track fragment's data follows the previous one's, a skipped
	/// track's included.
	#[test]
	fn a_skipped_track_fragment_moves_the_next_base() {
		let mut init = moov(stbl(0), Vec::new());
		let mut text = init.trak[0].clone();
		text.tkhd.track_id = 2;
		text.mdia.hdlr.handler = b"text".into();
		init.trak.push(text);
		let trex = |track_id, size| mp4_atom::Trex {
			track_id,
			default_sample_description_index: 1,
			default_sample_duration: 100,
			default_sample_size: size,
			default_sample_flags: 0,
		};
		init.mvex = Some(mp4_atom::Mvex {
			trex: vec![trex(1, SIZE), trex(2, 7)],
			..Default::default()
		});
		let mut data = Vec::new();
		init.encode(&mut data).unwrap();
		let start = data.len() as u64;

		let traf = |track_id, count, data_offset| mp4_atom::Traf {
			tfhd: mp4_atom::Tfhd {
				track_id,
				..Default::default()
			},
			tfdt: Some(mp4_atom::Tfdt {
				base_media_decode_time: 0,
			}),
			trun: vec![mp4_atom::Trun {
				data_offset,
				samples: mp4_atom::TrunSamples::Inherited {
					count,
					first_flags: None,
				},
			}],
			..Default::default()
		};
		let mut moof = mp4_atom::Moof {
			traf: vec![traf(2, 2, Some(0)), traf(1, 3, None)],
			..Default::default()
		};
		let mut encoded = Vec::new();
		moof.encode(&mut encoded).unwrap();
		let media = start + encoded.len() as u64 + 8;
		moof.traf[0].trun[0].data_offset = Some((media - start) as i32);
		moof.encode(&mut data).unwrap();
		data.extend(mp4_box(b"mdat", &vec![0; 14 + 3 * SIZE as usize]));

		let tracks = index(data).unwrap();
		let offsets: Vec<u64> = tracks[0].samples.iter().map(|sample| sample.offset).collect();
		let first = media + 14;
		assert_eq!(offsets, [first, first + 10, first + 20]);
	}

	/// A `udta` whose `meta/ilst` repeats its copyright item, as some encoders write.
	fn repeated_metadata() -> Vec<u8> {
		// A `data` box of text: type 1 for UTF-8, then the locale.
		let data = mp4_box(b"data", &[0, 0, 0, 1, 0, 0, 0, 0, b'x']);
		let item = mp4_box(b"cprt", &data);
		let ilst = mp4_box(b"ilst", &[item.clone(), item].concat());
		let hdlr = mp4_box(b"hdlr", &[&[0; 8][..], b"mdir", &[0; 13]].concat());
		// `meta` is a full box: version and flags precede its children.
		let meta = mp4_box(b"meta", &[&[0; 4][..], &hdlr, &ilst].concat());
		mp4_box(b"udta", &meta)
	}

	/// Repeated metadata in the `moov` and a `trak`, which mp4-atom refuses, is skipped.
	#[test]
	fn repeated_metadata_is_skipped() {
		let mp4_atom::Moov { mvhd, trak, .. } = moov(stbl(3), Vec::new());
		let mut mvhd_box = Vec::new();
		mvhd.encode(&mut mvhd_box).unwrap();
		let mut trak_box = Vec::new();
		trak[0].encode(&mut trak_box).unwrap();
		let trak = mp4_box(b"trak", &[&trak_box[8..], &repeated_metadata()].concat());
		let moov = mp4_box(b"moov", &[mvhd_box, trak, repeated_metadata()].concat());
		// When this starts failing, mp4-atom accepts repeated metadata, and the reader can decode
		// the `moov` as it is.
		assert!(matches!(
			mp4_atom::Moov::decode(&mut moov.as_slice()),
			Err(mp4_atom::Error::DuplicateBox(_))
		));
		let tracks = index([mdat(3), moov].concat()).unwrap();
		assert_eq!(pts(&tracks[0].samples), [0, 100, 200]);

		// The same in a `traf`.
		let mut mfhd = Vec::new();
		mp4_atom::Mfhd::default().encode(&mut mfhd).unwrap();
		let mut traf = Vec::new();
		mp4_atom::Traf::default().encode(&mut traf).unwrap();
		let traf = mp4_box(b"traf", &[&traf[8..], &repeated_metadata()].concat());
		let moof = mp4_box(b"moof", &[mfhd, traf].concat());
		assert!(matches!(
			mp4_atom::Moof::decode(&mut moof.as_slice()),
			Err(mp4_atom::Error::DuplicateBox(_))
		));
		assert_eq!(decode_moof(&moof).unwrap().traf.len(), 1);
	}

	/// Bytes after the last box, too few for a box header, are skipped; a longer tail is a box,
	/// and one claiming a `moov` past the end fails.
	#[test]
	fn trailing_bytes() {
		let mut data = mdat(3);
		moov(stbl(3), Vec::new()).encode(&mut data).unwrap();
		let tracks = index([&data[..], b"\r\n"].concat()).unwrap();
		assert_eq!(pts(&tracks[0].samples), [0, 100, 200]);

		data.extend_from_slice(&[0, 0, 1, 0, b'm', b'o', b'o', b'v', 0, 0]);
		assert!(matches!(index(data), Err(crate::Error::Cmaf(Error::BoxPastEnd(_)))));
	}

	/// A `moov` declaring more than the file holds is refused before any of it is read.
	#[test]
	fn a_huge_moov_is_refused() {
		let mut data = mp4_box(b"moov", &[]);
		data[..4].copy_from_slice(&[0, 0, 0, 1]);
		data.extend_from_slice(&(fmp4::MAX_MOOV_BYTES + 17).to_be_bytes());
		assert!(matches!(index(data), Err(crate::Error::Cmaf(Error::BoxPastEnd(_)))));
	}

	/// Where the box `kind` starts in `data`, at or after `from`.
	fn find(data: &[u8], from: usize, kind: &[u8; 4]) -> usize {
		from + data[from..]
			.windows(4)
			.position(|window| window == kind)
			.expect("the file has the box")
	}

	/// `faststart.mp4` with its `avc1` sample entry declaring a height of 47.
	fn declares_height_47() -> Vec<u8> {
		let mut data = include_bytes!("test_data/faststart.mp4").to_vec();
		// The width and height follow the `avc1` kind after 24 bytes of reserved fields, data
		// reference index, and pre-defined fields. The `ftyp` names `avc1` as a brand too, so
		// the search starts at the `stsd`.
		let height = find(&data, find(&data, 0, b"stsd"), b"avc1") + 4 + 26;
		assert_eq!(data[height..height + 2], 48u16.to_be_bytes());
		data[height..height + 2].copy_from_slice(&47u16.to_be_bytes());
		data
	}

	fn video_config(tracks: &[Track]) -> &VideoConfig {
		tracks
			.iter()
			.find_map(|track| match &track.config {
				Config::Video(config) => Some(config),
				Config::Audio(_) => None,
			})
			.expect("a video track")
	}

	/// An H.264 track takes its picture size from the SPS rather than a sample entry that
	/// disagrees, and from the entry when no SPS parses.
	#[test]
	fn the_sps_sets_the_picture_size() {
		let tracks = index(declares_height_47()).unwrap();
		let config = video_config(&tracks);
		assert_eq!((config.coded_width, config.coded_height), (Some(64), Some(48)));

		let mut data = declares_height_47();
		// After the `avcC` kind come 6 bytes of fields, the 2-byte length of the first SPS, and
		// its NAL header. Zeros then fail its first Exp-Golomb code.
		let avcc = find(&data, 0, b"avcC");
		let len = usize::from(u16::from_be_bytes([data[avcc + 10], data[avcc + 11]]));
		data[avcc + 13..avcc + 12 + len].fill(0);
		let tracks = index(data).unwrap();
		let config = video_config(&tracks);
		assert_eq!((config.coded_width, config.coded_height), (Some(64), Some(47)));
	}

	/// A `moov`-first file lists both tracks, with the audio's priming trimmed, and reads each
	/// sample back from where it lies.
	#[test]
	fn a_faststart_file_reads_back() {
		let data = include_bytes!("test_data/faststart.mp4");
		let mut reader = Reader::new(Cursor::new(&data[..])).unwrap();
		let tracks = reader.tracks().to_vec();
		assert_eq!(tracks.len(), 2);

		let video = &tracks[0];
		assert!(matches!(&video.config, Config::Video(config) if config.codec.to_string().starts_with("avc1")));
		let step = video.timescale.as_u64() / 10;
		assert_eq!(
			pts(&video.samples),
			(0..10).map(|frame| frame * step).collect::<Vec<_>>()
		);
		let keyframes: Vec<bool> = video.samples.iter().map(|sample| sample.keyframe).collect();
		assert_eq!(keyframes, (0..10).map(|frame| frame % 5 == 0).collect::<Vec<_>>());

		let audio = &tracks[1];
		let Config::Audio(config) = &audio.config else {
			panic!("the second track is audio");
		};
		assert_eq!((config.sample_rate, config.channel_count), (16_000, 1));
		// 17 AAC frames, the first of which the edit list trims as the encoder's priming.
		assert_eq!(audio.samples.len(), 16);
		assert_eq!(audio.samples[0].pts, 0);
		assert!(audio.samples.iter().all(|sample| sample.duration == 1024));

		for sample in video.samples.iter().chain(&audio.samples) {
			let payload = reader.read(sample).unwrap();
			let at = sample.offset as usize;
			assert_eq!(payload, data[at..at + sample.size as usize]);
		}
	}

	/// A `moov`-last file with B-frames decodes two frames ahead of its presentation.
	#[test]
	fn a_moov_last_file_with_b_frames() {
		let tracks = index(include_bytes!("test_data/bframes.mp4").to_vec()).unwrap();
		let samples = &tracks[0].samples;
		assert_eq!(samples.len(), 10);
		let step = tracks[0].timescale.as_u64() as i64 / 10;
		let dts: Vec<i64> = samples.iter().map(|sample| sample.dts).collect();
		assert_eq!(dts, (-2..8).map(|frame| frame * step).collect::<Vec<_>>());
		let mut presented = pts(samples);
		presented.sort();
		assert_eq!(presented, (0..10).map(|frame| frame * step as u64).collect::<Vec<_>>());
	}

	/// Chunks mapping more samples than the sizes list are refused, whether the extra samples
	/// fall in the last chunk or a later one, before the index is reserved for them.
	#[test]
	fn chunks_must_hold_exactly_the_listed_samples() {
		let mut one_chunk = stbl(1);
		one_chunk.stsc.entries[0].samples_per_chunk = 2;
		let mut later_chunk = stbl(1);
		later_chunk.stco = Some(mp4_atom::Stco { entries: vec![8, 18] });
		later_chunk.stsc.entries[0].samples_per_chunk = 1;
		// A count the file allows, which the chunks map only three of.
		let mut huge = stbl(3);
		huge.stsz.samples = mp4_atom::StszSamples::Identical {
			count: 100_000,
			size: 1,
		};
		// A chunk mapping a sample when the sizes list none.
		let mut no_sizes = stbl(0);
		no_sizes.stsc.entries[0].samples_per_chunk = 1;
		for (tables, samples) in [(one_chunk, 2), (later_chunk, 2), (huge, 10_000), (no_sizes, 1)] {
			let result = index_plain(samples, &moov(tables, Vec::new()));
			assert!(
				matches!(result, Err(crate::Error::Cmaf(Error::InvalidSampleTable(_)))),
				"{result:?}"
			);
		}

		// A fragmented track's empty tables pass, with or without chunk offsets.
		let mut unlisted = stbl(0);
		unlisted.stsc.entries.clear();
		unlisted.stco = None;
		for mut tables in [stbl(0), unlisted] {
			assert!(Table::new(&mut tables, &mut Allowance(0), false, true).is_ok());
		}
	}

	/// A chunk or fragment naming a sample description the track doesn't have is refused. A
	/// fragment's `tfhd` overrides its `trex`. An index of zero names none, and is taken as the
	/// first, as the fMP4 import takes it.
	#[test]
	fn samples_must_name_the_first_description() {
		let mut tables = stbl(3);
		tables.stsc.entries[0].sample_description_index = 2;
		assert!(matches!(
			index_plain(3, &moov(tables.clone(), Vec::new())),
			Err(crate::Error::Cmaf(Error::InvalidSampleTable(_)))
		));
		tables.stsc.entries[0].sample_description_index = 0;
		assert_eq!(index_plain(3, &moov(tables, Vec::new())).unwrap().len(), 3);

		for (trex, tfhd, ok) in [
			(1, None, true),
			(0, None, true),
			(2, None, false),
			(1, Some(2), false),
			(2, Some(1), true),
			(2, Some(0), true),
		] {
			let mut init = moov(stbl(0), Vec::new());
			init.mvex = Some(mp4_atom::Mvex {
				trex: vec![mp4_atom::Trex {
					track_id: 1,
					default_sample_description_index: trex,
					default_sample_duration: 100,
					default_sample_size: SIZE,
					default_sample_flags: 0,
				}],
				..Default::default()
			});
			let mut data = Vec::new();
			init.encode(&mut data).unwrap();
			let mut moof = moof(1, Some(0));
			moof.traf[0].tfhd.sample_description_index = tfhd;
			let mut encoded = Vec::new();
			moof.encode(&mut encoded).unwrap();
			moof.traf[0].trun[0].data_offset = Some(encoded.len() as i32 + 8);
			moof.encode(&mut data).unwrap();
			data.extend(mdat(1));
			assert_eq!(index(data).is_ok(), ok, "trex {trex}, tfhd {tfhd:?}");
		}
	}

	/// A sample must lie within one `mdat` payload: not across two, nor in another box. A sample
	/// complete within an `mdat` cut short still indexes.
	#[test]
	fn samples_lie_within_one_mdat() {
		// Two `mdat` boxes of two samples each, with the second chunk starting in the first box and
		// running into the second.
		let mut data = [mdat(2), mdat(2)].concat();
		let second = 8 + 2 * u64::from(SIZE) + 8;
		let mut tables = stbl(4);
		tables.stsc.entries[0].samples_per_chunk = 2;
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![8, second as u32 - 8 - SIZE / 2],
		});
		moov(tables.clone(), Vec::new()).encode(&mut data).unwrap();
		assert!(matches!(
			index(data),
			Err(crate::Error::Cmaf(Error::SampleOutsideMedia { .. }))
		));

		// The same samples in a `free` box.
		let mut data = mp4_box(b"free", &[0; 4 * SIZE as usize]);
		moov(stbl(4), Vec::new()).encode(&mut data).unwrap();
		assert!(matches!(
			index(data),
			Err(crate::Error::Cmaf(Error::SampleOutsideMedia { .. }))
		));

		// The `moov` first and an `mdat` declaring four samples of which three arrived.
		let mut tables = stbl(3);
		let mut data = Vec::new();
		moov(tables.clone(), Vec::new()).encode(&mut data).unwrap();
		tables.stco = Some(mp4_atom::Stco {
			entries: vec![data.len() as u32 + 8],
		});
		data.clear();
		moov(tables, Vec::new()).encode(&mut data).unwrap();
		let mut cut = mdat(4);
		cut.truncate(8 + 3 * SIZE as usize);
		data.extend(cut);
		assert_eq!(pts(&index(data).unwrap()[0].samples), [0, 100, 200]);
	}

	/// A track nested in a track, however deep, is refused rather than recursed into.
	#[test]
	fn nested_tracks_are_refused() {
		let depth = 100_000u32;
		let mut data = Vec::with_capacity(8 * depth as usize + 8);
		data.extend_from_slice(&(8 * (depth + 1)).to_be_bytes());
		data.extend_from_slice(b"moov");
		for level in (1..=depth).rev() {
			data.extend_from_slice(&(8 * level).to_be_bytes());
			data.extend_from_slice(b"trak");
		}
		assert!(decode_moov(data).is_err());
	}

	/// A track whose data reference points into another file is skipped.
	#[test]
	fn external_media_is_skipped() {
		let mut file = moov(stbl(1), Vec::new());
		file.trak[0].mdia.minf.dinf.dref.entries = vec![
			mp4_atom::Url {
				location: "elsewhere.mov".into(),
			}
			.into(),
		];
		let mut data = mdat(1);
		file.encode(&mut data).unwrap();
		let reader = Reader::new(Cursor::new(data)).unwrap();
		assert!(reader.tracks().is_empty());
		assert!(matches!(
			reader.skipped(),
			[Skipped {
				error: crate::Error::Cmaf(Error::ExternalData),
				..
			}]
		));
	}

	/// A data reference is in this file when its self-contained flag is set, whatever its type:
	/// QuickTime's `alis` entry with the flag, as an iPhone writes it, and a `url ` entry with the
	/// flag and a location. Without the flag, an `alis` entry points elsewhere.
	#[test]
	fn self_contained_references_are_this_file() {
		let alis = |flags: u8| mp4_atom::DrefEntry::Unknown(mp4_atom::FourCC::new(b"alis"), vec![0, 0, 0, flags]);
		for (entry, this_file) in [(alis(1), true), (alis(0), false)] {
			let mut file = moov(stbl(1), Vec::new());
			file.trak[0].mdia.minf.dinf.dref.entries = vec![entry];
			let mut data = mdat(1);
			file.encode(&mut data).unwrap();
			let reader = Reader::new(Cursor::new(data)).unwrap();
			assert_eq!(reader.tracks().len(), usize::from(this_file));
		}

		let mut file = moov(stbl(1), Vec::new());
		file.trak[0].mdia.minf.dinf.dref.entries = vec![
			mp4_atom::Url {
				location: "here.mov".into(),
			}
			.into(),
		];
		let mut data = mdat(1);
		file.encode(&mut data).unwrap();
		// mp4-atom writes a `url ` with a location without the flag, so set it: the flags end four
		// bytes past the kind.
		let flags = find(&data, 0, b"url ") + 7;
		assert_eq!(data[flags], 0);
		data[flags] = 1;
		assert_eq!(index(data).unwrap().len(), 1);
	}
}
