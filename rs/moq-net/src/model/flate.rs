//! The DEFLATE codec behind compressed tracks ([`crate::track::Info::compression`]).
//!
//! Each group is one raw DEFLATE stream ([RFC 1951]) with a sync flush after every frame, so
//! each frame's slice is self-delimited while later frames compress against earlier ones.
//! A sync flush always ends in the marker `00 00 ff ff`, which [`Encoder::frame`] drops and
//! [`Decoder::frame`] re-appends, the same trick as [RFC 7692]. The format is
//! draft-lcurley-moq-flate.
//!
//! [RFC 1951]: https://www.rfc-editor.org/rfc/rfc1951.html
//! [RFC 7692]: https://www.rfc-editor.org/rfc/rfc7692.html#section-7.2.1

use bytes::Bytes;
use flate2::{Compress, Decompress, FlushCompress, FlushDecompress, Status};

use super::frame::{Payload, SEGMENT};
use crate::{Error, Result};

/// zlib's default level: a good size/speed balance for small, repetitive payloads.
const LEVEL: u32 = 6;

/// The trailing bytes of a DEFLATE sync flush, stripped on the wire and re-appended to decode.
const SYNC_FLUSH_TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// Scratch buffer size for the streaming (de)compress loops.
const CHUNK: usize = 8 * 1024;

/// The DEFLATE window, 2^15 bytes for raw DEFLATE at the default `windowBits`.
const WINDOW: u64 = 1 << 15;

/// Heap an [`Encoder`] holds with zlib-rs at the default `memLevel` of 8: 64 KiB each
/// for the doubled window, `prev` chain and pending buffer, a 128 KiB hash table and
/// a separate 48 KiB symbol buffer, plus the codec state and alignment rounded to 16 KiB.
pub(super) const ENCODER_HEAP: u64 = 12 * WINDOW;

/// Heap a [`Decoder`] holds: the window, plus its inflate state rounded up to 8 KiB.
pub(super) const DECODER_HEAP: u64 = WINDOW + 8 * 1024;

/// Compresses a group's frames into one shared window, one slice per frame.
// Boxed: zlib-rs keeps its stream header inline, which would bloat the group state.
pub(super) struct Encoder(Box<Compress>);

impl Encoder {
	/// A fresh encoder with a cold window.
	pub(super) fn new() -> Self {
		// `false`: raw DEFLATE, no zlib header/trailer, matching `deflate-raw` in browsers.
		Self(Box::new(Compress::new(flate2::Compression::new(LEVEL), false)))
	}

	/// Start another group with a cold window, retaining the codec's allocations.
	pub(super) fn reset(&mut self) {
		self.0.reset();
	}

	/// Compress the next frame, returning its slice minus the sync-flush marker. Empty in
	/// yields empty out, leaving the window untouched.
	pub(super) fn frame(&mut self, payload: &[u8]) -> Bytes {
		if payload.is_empty() {
			return Bytes::new();
		}

		let mut out = Vec::with_capacity(payload.len() / 2 + 16);
		let mut tmp = [0u8; CHUNK];
		let mut input = payload;

		// Keep going while the output buffer fills up: the classic zlib loop.
		loop {
			let before_in = self.0.total_in();
			let before_out = self.0.total_out();
			self.0.compress(input, &mut tmp, FlushCompress::Sync).expect("deflate");
			let consumed = (self.0.total_in() - before_in) as usize;
			let produced = (self.0.total_out() - before_out) as usize;
			out.extend_from_slice(&tmp[..produced]);
			input = &input[consumed..];
			if produced < tmp.len() {
				break;
			}
		}

		// A missing marker means the backend returned before finishing the flush; panic
		// rather than emit a truncated frame.
		assert!(
			out.ends_with(&SYNC_FLUSH_TAIL),
			"a sync flush must end in the deflate marker"
		);
		out.truncate(out.len() - SYNC_FLUSH_TAIL.len());
		Bytes::from(out)
	}
}

/// The most bytes [`Encoder::frame`] or any zlib-family deflate yields for `len` plain bytes,
/// at any level, window, and memory level, whatever the window already holds.
///
/// zlib's conservative `deflateBound` for non-default settings: fixed-Huffman blocks of 9-bit
/// literals cost about 13%, more than the 127-byte stored blocks of `memLevel` 1. The constant
/// covers the block headers and the sync flush, whose stripped marker only shrinks the slice.
/// A receiver refuses a slice past the bound of its declared inflated size, which bounds a
/// slice by the frame it carries rather than by a separate cap.
pub(crate) const fn bound(len: u64) -> u64 {
	len + (len >> 3) + (len >> 8) + (len >> 9) + 13
}

/// Inflates a group's slices back into frames, in order.
pub(super) struct Decoder(Box<Decompress>);

impl Decoder {
	/// A fresh decoder with a cold window.
	pub(super) fn new() -> Self {
		Self(Box::new(Decompress::new(false)))
	}

	/// Inflate the next frame's `slice`, which must produce exactly `size` bytes.
	///
	/// Inflates as a stream into [`SEGMENT`] segments, growing each only as output
	/// reaches it, and fails the moment output passes `size`: a slice that inflates past its
	/// declaration costs no more than the declaration, and one that falls short costs only
	/// what it produced. [`Error::WrongSize`] if the output differs from `size`,
	/// [`Error::MalformedTrack`] if the slice is not DEFLATE or ends the stream, which a group
	/// never does.
	pub(super) fn frame(&mut self, slice: &Payload, size: usize) -> Result<Payload> {
		if slice.is_empty() {
			return match size {
				0 => Ok(Payload::default()),
				_ => Err(Error::WrongSize),
			};
		}

		let mut out = Output::new(size);
		let mut at = 0;
		while at < slice.len() {
			let chunk = slice.chunk_at(at);
			at += chunk.len();
			self.feed(&chunk, &mut out)?;
		}
		// The re-appended marker ends the frame and flushes its last bytes out of the
		// inflate buffer.
		self.feed(&SYNC_FLUSH_TAIL, &mut out)?;
		out.finish()
	}

	/// Inflate all of `input` into `out`, failing once output passes its declared size.
	fn feed(&mut self, mut input: &[u8], out: &mut Output) -> Result<()> {
		loop {
			let before_in = self.0.total_in();
			let before_out = self.0.total_out();
			// Past the declared size, a one-byte probe shows whether any output is left
			// without allocating for it.
			let mut probe = [0u8; 1];
			let dst = out.spare().unwrap_or(&mut probe);
			let room = dst.len();
			let status = self
				.0
				.decompress(input, dst, FlushDecompress::Sync)
				.map_err(|_| Error::MalformedTrack)?;
			// A final block would let trailing bytes and every later frame go unread.
			if matches!(status, Status::StreamEnd) {
				return Err(Error::MalformedTrack);
			}
			let consumed = (self.0.total_in() - before_in) as usize;
			let produced = (self.0.total_out() - before_out) as usize;
			out.advance(produced)?;
			input = &input[consumed..];

			// Room left over means the inflater has flushed everything this input yields.
			if input.is_empty() && produced < room {
				return Ok(());
			}
			// No progress: the marker needed no further output.
			if consumed == 0 && produced == 0 {
				return Ok(());
			}
		}
	}
}

/// A frame's inflated bytes as they are produced, in [`SEGMENT`] segments.
struct Output {
	// The declared size, which output never passes.
	size: usize,
	sealed: Vec<Bytes>,
	// The segment being filled, grown as output reaches its end.
	open: Vec<u8>,
	// Bytes of `open` written.
	filled: usize,
}

impl Output {
	fn new(size: usize) -> Self {
		Self {
			size,
			sealed: Vec::new(),
			open: Vec::new(),
			filled: 0,
		}
	}

	/// Bytes written so far.
	fn written(&self) -> usize {
		self.sealed.len() * SEGMENT + self.filled
	}

	/// Room in the open segment, sealing a full one and growing the next, or none once every
	/// declared byte is written.
	///
	/// The open segment doubles from [`CHUNK`] as output fills it, so a slice that declares a
	/// large frame and produces little commits memory in what it produced, not what it declared.
	fn spare(&mut self) -> Option<&mut [u8]> {
		if self.filled == self.open.len() {
			if self.written() == self.size {
				return None;
			}
			if self.filled == self.segment_len() {
				self.sealed.push(Bytes::from(std::mem::take(&mut self.open)));
				self.filled = 0;
			}
			let full = self.segment_len();
			let len = (self.open.len() * 2).clamp(CHUNK.min(full), full);
			// `resize` alone may double capacity past `len`, slack `Bytes::from` would keep.
			self.open.reserve_exact(len - self.open.len());
			self.open.resize(len, 0);
		}
		Some(&mut self.open[self.filled..])
	}

	/// The open segment's length once full: [`SEGMENT`], or what is left of the frame.
	fn segment_len(&self) -> usize {
		(self.size - self.sealed.len() * SEGMENT).min(SEGMENT)
	}

	/// Count `produced` bytes the inflater just wrote into [`Self::spare`], or into the probe
	/// once nothing is spare.
	fn advance(&mut self, produced: usize) -> Result<()> {
		if produced == 0 {
			return Ok(());
		}
		// Nothing was spare, so this is the probe: output past the declared size.
		if self.filled == self.open.len() {
			return Err(Error::WrongSize);
		}
		self.filled += produced;
		Ok(())
	}

	fn finish(mut self) -> Result<Payload> {
		if self.written() != self.size {
			return Err(Error::WrongSize);
		}
		if self.filled > 0 {
			self.sealed.push(Bytes::from(self.open));
		}
		Ok(Payload::from_segments(self.sealed))
	}
}

#[cfg(test)]
mod test {
	use super::*;

	/// Inflate `slice` as one stored buffer, returning the frame in one.
	fn inflate(dec: &mut Decoder, slice: &[u8], size: usize) -> Result<Bytes> {
		let slice = Payload::from(Bytes::copy_from_slice(slice));
		dec.frame(&slice, size).map(|frame| frame.contiguous(0))
	}

	/// Deterministic high-entropy bytes: they barely compress, so slices outgrow `CHUNK`.
	fn noise(len: usize) -> Vec<u8> {
		let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
		(0..len)
			.map(|_| {
				state ^= state << 13;
				state ^= state >> 7;
				state ^= state << 17;
				(state >> 56) as u8
			})
			.collect()
	}

	#[test]
	fn frames_roundtrip_against_a_shared_window() {
		let frames: &[&[u8]] = &[b"the quick brown fox", b"", b"the quick brown dog", b"the lazy fox"];
		let mut enc = Encoder::new();
		let slices: Vec<Bytes> = frames.iter().map(|f| enc.frame(f)).collect();
		let mut dec = Decoder::new();
		for (frame, slice) in frames.iter().zip(&slices) {
			assert_eq!(inflate(&mut dec, slice, frame.len()).unwrap(), *frame);
		}
	}

	#[test]
	fn a_repeat_frame_reuses_the_window() {
		let payload = b"Media over QUIC delivers real-time latency at massive scale.".repeat(6);
		let mut enc = Encoder::new();
		let first = enc.frame(&payload);
		let second = enc.frame(&payload);
		assert!(second.len() < first.len());
	}

	/// High-entropy frames straddling a block boundary still round-trip byte for byte, and
	/// their slices outgrow the scratch buffer so both loops iterate.
	#[test]
	fn incompressible_frames_roundtrip() {
		let lens: Vec<usize> = (31 * 1024..32 * 1024 + 256).step_by(64).collect();
		let noise = noise(lens.iter().sum());
		let mut enc = Encoder::new();
		let mut dec = Decoder::new();
		let mut rest = noise.as_slice();
		for len in lens {
			let (frame, next) = rest.split_at(len);
			rest = next;
			let slice = enc.frame(frame);
			assert!(slice.len() > CHUNK);
			assert!(
				inflate(&mut dec, &slice, len).unwrap() == frame,
				"{len} byte frame corrupted"
			);
		}
	}

	/// The declared size bounds the output both ways.
	#[test]
	fn the_declared_size_must_match() {
		let payload = vec![0u8; 1024];
		let slice = Encoder::new().frame(&payload);
		assert!(matches!(
			inflate(&mut Decoder::new(), &slice, 512),
			Err(Error::WrongSize)
		));
		assert!(matches!(
			inflate(&mut Decoder::new(), &slice, 2048),
			Err(Error::WrongSize)
		));
		assert!(matches!(inflate(&mut Decoder::new(), b"", 1), Err(Error::WrongSize)));
	}

	/// A final block is malformed even when it inflates to the declared size.
	#[test]
	fn a_final_block_is_malformed() {
		let payload = b"the quick brown fox";
		let mut compress = Compress::new(flate2::Compression::new(LEVEL), false);
		let mut slice = Vec::with_capacity(64);
		let status = compress
			.compress_vec(payload, &mut slice, FlushCompress::Finish)
			.unwrap();
		assert!(matches!(status, Status::StreamEnd));
		assert!(matches!(
			inflate(&mut Decoder::new(), &slice, payload.len()),
			Err(Error::MalformedTrack)
		));
	}

	#[test]
	fn garbage_is_malformed() {
		assert!(matches!(
			inflate(&mut Decoder::new(), b"not a deflate stream at all", 64),
			Err(Error::MalformedTrack)
		));
	}

	/// A frame past one segment inflates from a segmented slice into full segments, the
	/// last one short.
	#[test]
	#[cfg_attr(miri, ignore = "inflates several MiB, past Miri's time budget")]
	fn a_large_frame_inflates_into_segments() {
		let size = 3 * SEGMENT + 5;
		// Half noise so the slice spans segments too, half repetition so it compresses.
		let mut frame = noise(size / 2);
		frame.extend(super::super::frame::pattern(7, size - frame.len()));
		let slice = Encoder::new().frame(&frame);
		assert!(slice.len() > SEGMENT, "the slice spans segments");
		let segments: Vec<Bytes> = slice.chunks(SEGMENT).map(Bytes::copy_from_slice).collect();
		let slice = Payload::from_segments(segments);
		assert!(matches!(slice, Payload::Chain(_)));

		let out = Decoder::new().frame(&slice, size).unwrap();
		let Payload::Chain(chain) = &out else {
			panic!("a frame past one segment is a chain");
		};
		assert_eq!(chain.len(), size);
		let mut at = 0;
		while at < size {
			let chunk = out.chunk_at(at);
			assert_eq!(chunk.len(), SEGMENT.min(size - at), "segment at {at}");
			assert!(chunk == frame[at..at + chunk.len()], "segment at {at} corrupted");
			at += chunk.len();
		}
	}

	/// A slice declaring a large frame commits memory as it produces output, not up front:
	/// one that produces nothing leaves only a `CHUNK` of room, which doubles as it fills.
	#[test]
	fn output_grows_with_what_is_produced() {
		let mut out = Output::new(32 << 20);
		assert_eq!(out.spare().unwrap().len(), CHUNK);
		out.advance(CHUNK).unwrap();
		assert_eq!(out.spare().unwrap().len(), CHUNK);
		assert_eq!(out.open.len(), 2 * CHUNK);

		// A short frame's only segment is no longer than the frame.
		let mut out = Output::new(5);
		assert_eq!(out.spare().unwrap().len(), 5);
	}

	/// A segment holds no capacity past its length, even where growth clamps short of doubling.
	#[test]
	fn output_capacity_matches_its_length() {
		let size = SEGMENT + 600 * 1024;
		let mut out = Output::new(size);
		while let Some(room) = out.spare().map(|room| room.len()) {
			assert_eq!(out.open.capacity(), out.open.len());
			out.advance(room).unwrap();
		}
		assert_eq!(out.open.capacity(), 600 * 1024);
		assert_eq!(out.finish().unwrap().len(), size);
	}

	/// A bomb stops inflating at its declared size: past it, the decoder produces at most
	/// the one-byte probe, so no output is allocated beyond the declaration.
	#[test]
	fn a_bomb_stops_at_its_declaration() {
		let real = if cfg!(miri) { 1 << 16 } else { 64 << 20 };
		let declared = 3 * real / 64 + 1;
		let slice = Encoder::new().frame(&vec![0; real]);
		assert!(slice.len() < real / 512, "zeros compress");
		let mut dec = Decoder::new();
		let result = dec.frame(&Payload::from(slice), declared);
		assert!(matches!(result, Err(Error::WrongSize)));
		assert!(
			dec.0.total_out() <= declared as u64 + 1,
			"inflated {} bytes for a {declared} byte declaration",
			dec.0.total_out()
		);
	}

	/// A slice falling short of its declaration fails without growing to it.
	#[test]
	fn a_short_slice_is_the_wrong_size() {
		let slice = Encoder::new().frame(&noise(1000));
		let mut dec = Decoder::new();
		assert!(matches!(
			dec.frame(&Payload::from(slice), 4 * SEGMENT),
			Err(Error::WrongSize)
		));
	}

	/// Every slice fits [`bound`] of its frame, compressible or not, from a cold or warm
	/// window, at sizes around zlib's 16 KiB stored blocks and past a segment.
	#[test]
	fn slices_fit_the_bound() {
		let big = if cfg!(miri) { 1 << 14 } else { 2 * SEGMENT + 3 };
		let mut sizes = vec![1, 2, 13, 255, 4096, 16383, 16384, 16385, 65535, 65536, 65537, big];
		if cfg!(miri) {
			sizes.retain(|size| *size <= big);
		}
		let noisy = noise(big);
		// The default encoder, and the smallest window at the fastest and smallest levels.
		let encoders = [
			Encoder::new(),
			Encoder(Box::new(Compress::new_with_window_bits(
				flate2::Compression::new(1),
				false,
				9,
			))),
			Encoder(Box::new(Compress::new_with_window_bits(
				flate2::Compression::new(9),
				false,
				9,
			))),
		];
		for mut enc in encoders {
			for &size in &sizes {
				for frame in [noisy[..size].to_vec(), vec![7; size], noisy[big - size..].to_vec()] {
					let slice = enc.frame(&frame);
					assert!(
						slice.len() as u64 <= bound(size as u64),
						"a {size} byte frame encoded to {} bytes, past its bound {}",
						slice.len(),
						bound(size as u64)
					);
				}
			}
		}
	}
}
