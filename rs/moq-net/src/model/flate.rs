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

#[cfg(test)]
thread_local! {
	/// Bytes every [`Decoder`] on this thread inflated, kept or not.
	pub(super) static INFLATED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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
			#[cfg(test)]
			INFLATED.set(INFLATED.get() + produced as u64);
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
mod test;
