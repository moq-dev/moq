//! Synthesize an FLV byte stream from RTMP audio/video messages.
//!
//! RTMP carries media as messages whose payloads are exactly FLV tag *bodies*:
//! an audio message (type 8) is an FLV AUDIODATA body, a video message (type 9)
//! is an FLV VIDEODATA body. moq-mux's [`flv::Import`](moq_mux::container::flv)
//! consumes a whole FLV byte stream (file header + framed tags), so to reuse it
//! we re-wrap each RTMP message in the FLV file/tag framing it expects rather
//! than demuxing RTMP ourselves. That demuxer handles both legacy (H.264 / AAC)
//! and enhanced-RTMP (HEVC / AV1 / VP9 / Opus / AC-3) payloads, so this framing
//! is codec-agnostic.
//!
//! See `moq-mux/src/container/flv` for the matching reader; the field layout
//! here mirrors what it parses (11-byte tag header, 24-bit + 8-bit extended
//! millisecond timestamp, trailing `PreviousTagSize`).
//!
//! The reverse direction (play / egress) uses [`TagReader`]: it splits the FLV
//! byte stream that [`moq_mux::container::flv::Export`] produces back into
//! individual tags, so each tag body can be sent to a player as an RTMP
//! audio/video message.
//!
//! [`Packet`] classifies a message body without demuxing it, for embedders that relay
//! messages as received. It reads the same framing as moq-mux's importer.

use bytes::{Buf, BufMut, Bytes, BytesMut};

/// FLV tag type for audio data (matches moq-mux's `TAG_AUDIO`).
pub const TAG_AUDIO: u8 = 8;
/// FLV tag type for video data (matches moq-mux's `TAG_VIDEO`).
pub const TAG_VIDEO: u8 = 9;
/// FLV tag type for script data (matches moq-mux's `TAG_SCRIPT`).
pub const TAG_SCRIPT: u8 = 18;

/// The 9-byte FLV file header plus its 4-byte `PreviousTagSize0`, emitted once
/// at the start of the synthesized stream before any tag.
///
/// `46 4C 56` = "FLV", version 1, flags `0x05` (audio + video present),
/// data offset 9, then a zero `PreviousTagSize0`. moq-mux only checks the
/// "FLV" magic and the data offset, but we emit a spec-correct header anyway.
pub fn file_header() -> Bytes {
	Bytes::from_static(&[
		b'F', b'L', b'V', // signature
		0x01, // version
		0x05, // flags: audio (bit 2) + video (bit 0)
		0x00, 0x00, 0x00, 0x09, // data offset (header length)
		0x00, 0x00, 0x00, 0x00, // PreviousTagSize0
	])
}

/// Frame one RTMP message body as an FLV tag: the 11-byte tag header (type,
/// 24-bit data size, 24-bit + 8-bit extended timestamp, 24-bit stream id = 0),
/// the body, then the 4-byte `PreviousTagSize` trailer (header + body length).
///
/// `timestamp` is the RTMP message timestamp in milliseconds; FLV splits it into
/// a low 24 bits and a high "extended" byte, exactly how moq-mux reassembles it.
pub fn tag(tag_type: u8, timestamp: u32, body: &[u8]) -> Bytes {
	let data_size = body.len();
	let mut buf = BytesMut::with_capacity(11 + data_size + 4);

	buf.put_u8(tag_type);
	// 24-bit data size, big-endian.
	buf.put_u8((data_size >> 16) as u8);
	buf.put_u8((data_size >> 8) as u8);
	buf.put_u8(data_size as u8);
	// Timestamp: low 24 bits big-endian, then the extended (most significant) byte.
	buf.put_u8((timestamp >> 16) as u8);
	buf.put_u8((timestamp >> 8) as u8);
	buf.put_u8(timestamp as u8);
	buf.put_u8((timestamp >> 24) as u8);
	// Stream id is always 0.
	buf.put_u8(0);
	buf.put_u8(0);
	buf.put_u8(0);

	buf.put_slice(body);

	// PreviousTagSize: the size of the tag header + body that precedes it.
	buf.put_u32(11 + data_size as u32);

	buf.freeze()
}

/// Import one whole tag, ending a restarted timeline while allowing isolated tag faults.
pub fn import(
	importer: &mut moq_mux::container::flv::Import,
	tag_type: u8,
	timestamp: u32,
	body: &[u8],
) -> anyhow::Result<()> {
	anyhow::ensure!(
		body.len() <= 0xFF_FFFF,
		"RTMP message body exceeds FLV's 24-bit tag size"
	);
	let Err(err) = importer.decode(&tag(tag_type, timestamp, body)) else {
		return Ok(());
	};
	// A publish failure, such as a restarted timeline, refuses all later input; a bad tag does not.
	importer.decode(&[])?;
	// A whole tag is consumed atomically; a bad frame cannot desynchronize the next tag.
	tracing::warn!(%err, "dropping RTMP frame that failed to demux");
	Ok(())
}

/// One FLV media tag pulled out of an [`Export`](moq_mux::container::flv::Export)
/// byte stream by [`TagReader`], ready to send as an RTMP message body.
pub struct Tag {
	/// FLV tag type: [`TAG_AUDIO`] or [`TAG_VIDEO`].
	pub tag_type: u8,
	/// Tag timestamp in milliseconds (the reassembled 24-bit + extended byte).
	pub timestamp: u32,
	/// The tag body, i.e. the bytes of the RTMP audio/video message to send.
	pub body: Bytes,
}

/// Splits an FLV byte stream back into its individual tags.
///
/// The inverse of [`file_header`] + [`tag`]: feed the chunks
/// [`Export`](moq_mux::container::flv::Export) yields via [`push`](Self::push),
/// then drain whole tags with [`next`](Self::next). The leading FLV file header
/// is consumed and discarded; only the audio/video tags surface, each carrying
/// the body to forward as an RTMP message.
#[derive(Default)]
pub struct TagReader {
	/// Bytes received but not yet parsed into a complete tag.
	buf: BytesMut,
	/// Set once the FLV file header has been consumed.
	header_done: bool,
}

impl TagReader {
	/// Create an empty reader.
	pub fn new() -> Self {
		Self::default()
	}

	/// Append a chunk of the FLV byte stream.
	pub fn push(&mut self, bytes: &[u8]) {
		self.buf.extend_from_slice(bytes);
	}

	/// Pop the next complete tag, or `None` if more bytes are needed first.
	///
	/// Errors only if the stream doesn't start with the FLV signature.
	pub fn next(&mut self) -> anyhow::Result<Option<Tag>> {
		if !self.header_done {
			// File header: a 9-byte header whose last 4 bytes are the DataOffset,
			// followed by the 4-byte PreviousTagSize0.
			if self.buf.len() < FILE_HEADER_LEN {
				return Ok(None);
			}
			anyhow::ensure!(&self.buf[0..3] == b"FLV", "not an FLV stream");
			let data_offset = u32::from_be_bytes([self.buf[5], self.buf[6], self.buf[7], self.buf[8]]) as usize;
			anyhow::ensure!(data_offset >= FILE_HEADER_LEN, "invalid FLV data offset");
			let skip = data_offset
				.checked_add(4)
				.ok_or_else(|| anyhow::anyhow!("FLV data offset overflow"))?;
			if self.buf.len() < skip {
				return Ok(None);
			}
			self.buf.advance(skip);
			self.header_done = true;
		}

		// Tag header (11 bytes), body (DataSize bytes), then the 4-byte PreviousTagSize.
		if self.buf.len() < TAG_HEADER_LEN {
			return Ok(None);
		}
		let tag_type = self.buf[0];
		let data_size = ((self.buf[1] as usize) << 16) | ((self.buf[2] as usize) << 8) | (self.buf[3] as usize);
		let timestamp = ((self.buf[4] as u32) << 16)
			| ((self.buf[5] as u32) << 8)
			| (self.buf[6] as u32)
			| ((self.buf[7] as u32) << 24);

		if self.buf.len() < TAG_HEADER_LEN + data_size + 4 {
			return Ok(None);
		}

		self.buf.advance(TAG_HEADER_LEN);
		let body = self.buf.split_to(data_size).freeze();
		self.buf.advance(4); // PreviousTagSize

		Ok(Some(Tag {
			tag_type,
			timestamp,
			body,
		}))
	}
}

/// Bytes in the FLV file header (signature, version, flags, DataOffset).
const FILE_HEADER_LEN: usize = 9;
/// Bytes in an FLV tag header (type, 24-bit size, timestamp, stream id).
const TAG_HEADER_LEN: usize = 11;

/// Set on a video body's first byte by enhanced RTMP, which names codecs by FourCC.
const VIDEO_EX_HEADER: u8 = 0x80;
/// Legacy video CodecID (low nibble) for H.264.
const VIDEO_CODEC_AVC: u8 = 7;
/// Video FrameType for a keyframe.
const FRAME_TYPE_KEY: u8 = 1;
/// AVCPacketType for the decoder configuration record.
const AVC_SEQUENCE_HEADER: u8 = 0;
/// AVCPacketType for coded NAL units.
const AVC_NALU: u8 = 1;

/// Legacy SoundFormat (high nibble) for AAC.
const AUDIO_FORMAT_AAC: u8 = 10;
/// SoundFormat by which enhanced RTMP names codecs by FourCC.
const AUDIO_FORMAT_EX: u8 = 9;
/// AACPacketType for the AudioSpecificConfig.
const AAC_SEQUENCE_HEADER: u8 = 0;

/// Enhanced packet types, whose shared values mean the same for audio and video.
const PACKET_SEQUENCE_START: u8 = 0;
const PACKET_CODED_FRAMES: u8 = 1;
/// Video metadata such as HDR color, or an audio channel layout.
const PACKET_CONFIG: u8 = 4;
/// Video only: coded frames without a composition time.
const PACKET_CODED_FRAMES_X: u8 = 3;
/// Audio only: 5 is an MPEG-2 TS sequence start for video.
const AUDIO_PACKET_MULTITRACK: u8 = 5;
const VIDEO_PACKET_MULTITRACK: u8 = 6;

/// `AvMultitrackType`: one track running to the end of the body, several of one codec, or several
/// each naming its own.
const MULTITRACK_ONE_TRACK: u8 = 0;
const MULTITRACK_MANY_TRACKS: u8 = 1;
const MULTITRACK_MANY_TRACKS_MANY_CODECS: u8 = 2;

/// The track a body without multitrack framing belongs to.
const DEFAULT_TRACK_ID: u8 = 0;

/// The parts of an audio or video stream a late joiner starts from.
#[derive(Clone, Debug)]
pub enum Packet<'a> {
	/// Codec configuration for each track.
	SequenceHeader(Tracks<'a>),
	/// Enhanced video metadata such as HDR color, or an audio channel layout, for each track.
	Config(Tracks<'a>),
	/// A coded video keyframe.
	Keyframe,
}

impl<'a> Packet<'a> {
	/// Classify a video message body, or `None` for anything else, malformed framing included.
	pub fn video(body: &'a [u8]) -> Option<Self> {
		let first = *body.first()?;
		if first & VIDEO_EX_HEADER == 0 {
			// The packet type and a composition time precede the data.
			let payload = body.get(5..)?;
			if first & 0x0f != VIDEO_CODEC_AVC {
				return None;
			}
			let tracks = Tracks::single(*b"avc1", payload);
			return match body[1] {
				AVC_SEQUENCE_HEADER => Some(Self::SequenceHeader(tracks)),
				AVC_NALU if first >> 4 == FRAME_TYPE_KEY => Some(Self::Keyframe),
				_ => None,
			};
		}

		let keyframe = (first >> 4) & 0x07 == FRAME_TYPE_KEY;
		let (packet_type, mut tracks) = Tracks::enhanced(body, VIDEO_PACKET_MULTITRACK)?;
		match packet_type {
			PACKET_SEQUENCE_START => Some(Self::SequenceHeader(tracks)),
			PACKET_CONFIG => Some(Self::Config(tracks)),
			PACKET_CODED_FRAMES if keyframe => {
				// These two codecs lead with a 3-byte composition time.
				let whole = |track: Track| !matches!(&track.fourcc, b"avc1" | b"hvc1") || track.payload.len() >= 3;
				tracks.all(whole).then_some(Self::Keyframe)
			}
			PACKET_CODED_FRAMES_X if keyframe => Some(Self::Keyframe),
			_ => None,
		}
	}

	/// Classify an audio message body, or `None` for anything else, malformed framing included.
	pub fn audio(body: &'a [u8]) -> Option<Self> {
		match body.first()? >> 4 {
			AUDIO_FORMAT_AAC if *body.get(1)? == AAC_SEQUENCE_HEADER => {
				Some(Self::SequenceHeader(Tracks::single(*b"mp4a", &body[2..])))
			}
			AUDIO_FORMAT_EX => match Tracks::enhanced(body, AUDIO_PACKET_MULTITRACK)? {
				(PACKET_SEQUENCE_START, tracks) => Some(Self::SequenceHeader(tracks)),
				(PACKET_CONFIG, tracks) => Some(Self::Config(tracks)),
				_ => None,
			},
			_ => None,
		}
	}
}

/// One track's share of a message body.
#[derive(Clone, Copy, Debug)]
pub struct Track<'a> {
	pub id: u8,
	pub fourcc: [u8; 4],
	pub payload: &'a [u8],
}

impl<'a> Track<'a> {
	/// Take a track that states its own size off the front of `body`, reading its codec too unless
	/// the body shares one.
	fn split(body: &'a [u8], shared: Option<[u8; 4]>) -> Option<(Self, &'a [u8])> {
		let (fourcc, body) = match shared {
			Some(fourcc) => (fourcc, body),
			None => {
				let (fourcc, body) = body.split_first_chunk()?;
				(*fourcc, body)
			}
		};
		let (&[id, a, b, c], body) = body.split_first_chunk()?;
		let (payload, rest) = body.split_at_checked(u32::from_be_bytes([0, a, b, c]) as usize)?;
		Some((Self { id, fourcc, payload }, rest))
	}

	/// A body for this track alone, given the first two bytes of the multitrack body it came from.
	pub fn alone(&self, first: u8, framing: u8) -> Bytes {
		let mut body = BytesMut::with_capacity(7 + self.payload.len());
		body.put_u8(first);
		body.put_u8((MULTITRACK_ONE_TRACK << 4) | (framing & 0x0f));
		body.put_slice(&self.fourcc);
		body.put_u8(self.id);
		body.put_slice(self.payload);
		body.freeze()
	}
}

/// The tracks of a message body whose framing was already checked, in order.
#[derive(Clone, Debug)]
pub enum Tracks<'a> {
	/// The only track, until it is taken.
	One(Option<Track<'a>>),
	/// Tracks that each state their size.
	Many {
		/// The codec of every track, or `None` when each names its own.
		shared: Option<[u8; 4]>,
		/// The tracks not taken yet.
		body: &'a [u8],
	},
}

impl<'a> Tracks<'a> {
	fn single(fourcc: [u8; 4], payload: &'a [u8]) -> Self {
		Self::One(Some(Track {
			id: DEFAULT_TRACK_ID,
			fourcc,
			payload,
		}))
	}

	/// Read an enhanced body's packet type and tracks, or `None` when its framing is malformed.
	/// `multitrack` is the packet type that marks several tracks.
	fn enhanced(body: &'a [u8], multitrack: u8) -> Option<(u8, Self)> {
		let (first, body) = body.split_first()?;
		let packet_type = first & 0x0f;
		if packet_type != multitrack {
			let (fourcc, payload) = body.split_first_chunk()?;
			return Some((packet_type, Self::single(*fourcc, payload)));
		}

		// A nested multitrack type is returned as is, and no caller takes it.
		let (framing, body) = body.split_first()?;
		let packet_type = framing & 0x0f;
		let tracks = match framing >> 4 {
			MULTITRACK_ONE_TRACK => {
				let (fourcc, body) = body.split_first_chunk()?;
				let (&id, payload) = body.split_first()?;
				Self::One(Some(Track {
					id,
					fourcc: *fourcc,
					payload,
				}))
			}
			MULTITRACK_MANY_TRACKS => {
				let (fourcc, body) = body.split_first_chunk()?;
				Self::many(Some(*fourcc), body)?
			}
			MULTITRACK_MANY_TRACKS_MANY_CODECS => Self::many(None, body)?,
			_ => return None,
		};
		Some((packet_type, tracks))
	}

	/// Check that `body` is at least one whole track and nothing else.
	fn many(shared: Option<[u8; 4]>, body: &'a [u8]) -> Option<Self> {
		let mut rest = body;
		loop {
			rest = Track::split(rest, shared)?.1;
			if rest.is_empty() {
				return Some(Self::Many { shared, body });
			}
		}
	}
}

impl<'a> Iterator for Tracks<'a> {
	type Item = Track<'a>;

	fn next(&mut self) -> Option<Self::Item> {
		match self {
			Self::One(track) => track.take(),
			Self::Many { shared, body } => {
				let (track, rest) = Track::split(body, *shared)?;
				*body = rest;
				Some(track)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An AVC sequence header whose PPS alone passes what a track may keep ends the publish, rather
	/// than being dropped like a malformed one, which would leave a session without video.
	#[tokio::test(start_paused = true)]
	async fn an_oversized_sequence_header_ends_the_import() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut importer = moq_mux::container::flv::Import::new(broadcast, catalog.reserve());
		importer.decode(&file_header()).unwrap();

		import(&mut importer, TAG_VIDEO, 0, &[0x17, 0, 0, 0, 0]).expect("a malformed header is dropped");
		let mut header = vec![
			0x17, 0, 0, 0, 0, 1, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x42, 0xc0, 0x1f,
		];
		header.extend_from_slice(&[1, 0xff, 0xff, 0x68]);
		header.resize(header.len() + 0xfffe, 0xff);
		let err = import(&mut importer, TAG_VIDEO, 0, &header).unwrap_err();
		assert!(err.to_string().contains("bytes of parameter sets"), "{err}");
	}

	#[test]
	fn tag_reader_splits_header_and_tags() {
		let mut reader = TagReader::new();
		reader.push(&file_header());
		// A header chunk often carries the sequence-header tag(s) too; feed two tags.
		reader.push(&tag(TAG_VIDEO, 0, &[0x17, 0x00]));
		reader.push(&tag(TAG_AUDIO, 0x01_02_03_04, &[0xaf, 0x00, 0x12]));

		let v = reader.next().unwrap().expect("video tag");
		assert_eq!(v.tag_type, TAG_VIDEO);
		assert_eq!(v.timestamp, 0);
		assert_eq!(&v.body[..], &[0x17, 0x00]);

		let a = reader.next().unwrap().expect("audio tag");
		assert_eq!(a.tag_type, TAG_AUDIO);
		assert_eq!(a.timestamp, 0x01_02_03_04);
		assert_eq!(&a.body[..], &[0xaf, 0x00, 0x12]);

		assert!(reader.next().unwrap().is_none());
	}

	#[test]
	fn tag_reader_waits_for_a_whole_tag() {
		let mut reader = TagReader::new();
		reader.push(&file_header());
		let full = tag(TAG_VIDEO, 7, &[1, 2, 3, 4, 5]);
		// Feed everything but the last byte: no complete tag yet.
		reader.push(&full[..full.len() - 1]);
		assert!(reader.next().unwrap().is_none());
		// The final byte completes it.
		reader.push(&full[full.len() - 1..]);
		let t = reader.next().unwrap().expect("tag once complete");
		assert_eq!(t.timestamp, 7);
		assert_eq!(&t.body[..], &[1, 2, 3, 4, 5]);
	}

	#[test]
	fn tag_reader_round_trips_export_style_framing() {
		// Mirrors how Export emits: header chunk, then one tag per chunk.
		let mut reader = TagReader::new();
		let mut header = BytesMut::new();
		header.extend_from_slice(&file_header());
		header.extend_from_slice(&tag(TAG_VIDEO, 0, b"seqhdr"));
		reader.push(&header);
		reader.push(&tag(TAG_VIDEO, 33, b"frame"));

		assert_eq!(&reader.next().unwrap().unwrap().body[..], b"seqhdr");
		assert_eq!(&reader.next().unwrap().unwrap().body[..], b"frame");
		assert!(reader.next().unwrap().is_none());
	}

	#[test]
	fn tag_layout_roundtrips_timestamp_and_size() {
		let body = [0x17, 0x00, 0x00, 0x00, 0x00, 0xde, 0xad];
		let ts = 0x01_02_03_04; // exercises the extended byte
		let t = tag(TAG_VIDEO, ts, &body);

		assert_eq!(t[0], TAG_VIDEO);
		// 24-bit data size.
		let size = ((t[1] as usize) << 16) | ((t[2] as usize) << 8) | (t[3] as usize);
		assert_eq!(size, body.len());
		// Timestamp = low 24 bits | extended byte << 24, matching the moq-mux reader.
		let read = ((t[4] as u32) << 16) | ((t[5] as u32) << 8) | (t[6] as u32) | ((t[7] as u32) << 24);
		assert_eq!(read, ts);
		// Stream id is zero.
		assert_eq!(&t[8..11], &[0, 0, 0]);
		// Body follows the 11-byte header.
		assert_eq!(&t[11..11 + body.len()], &body);
		// Trailing PreviousTagSize = header + body.
		let prev = u32::from_be_bytes([t[t.len() - 4], t[t.len() - 3], t[t.len() - 2], t[t.len() - 1]]);
		assert_eq!(prev, 11 + body.len() as u32);
	}

	#[test]
	fn file_header_has_flv_magic() {
		let h = file_header();
		assert_eq!(&h[0..3], b"FLV");
		assert_eq!(h.len(), 13);
	}

	#[test]
	fn tag_reader_rejects_data_offset_before_header() {
		let mut reader = TagReader::new();
		let mut header = file_header().to_vec();
		header[8] = 8;
		reader.push(&header);
		let error = match reader.next() {
			Err(error) => error,
			Ok(_) => panic!("invalid data offset was accepted"),
		};
		assert!(error.to_string().contains("invalid FLV data offset"));
	}
}
