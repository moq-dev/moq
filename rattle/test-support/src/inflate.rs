//! Inflates what goes to a peer whose version has no compression, which is all that a transport does besides carrying bytes.

use flate2::{Decompress, FlushDecompress, Status};

/// The last bytes of each frame, which don't go over the wire.
const TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// The frames of one stream.
pub struct Inflater {
	state: Decompress,
	/// How much of the frame that is on its way was inflated.
	len: u64,
}

impl Inflater {
	pub fn new() -> Self {
		Self {
			state: Decompress::new(false),
			len: 0,
		}
	}

	/// The MoQ host sends an empty frame without deflating it.
	pub fn next_or_empty(&mut self, bytes: &[u8], size: u32, is_last: bool) -> Option<Vec<u8>> {
		if bytes.is_empty() && size == 0 {
			return Some(Vec::new());
		}
		self.next(bytes, size, is_last)
	}

	/// What `bytes` of a frame inflate to, which has `size` once all of it is, and ends here if this `is_last`. `None` if it
	/// doesn't.
	pub fn next(&mut self, bytes: &[u8], size: u32, is_last: bool) -> Option<Vec<u8>> {
		let mut out = Vec::new();
		self.feed(bytes, size, &mut out)?;
		if is_last {
			self.feed(&TAIL, size, &mut out)?;
			if self.len != u64::from(size) {
				return None;
			}
			self.len = 0;
		}
		Some(out)
	}

	fn feed(&mut self, mut input: &[u8], size: u32, out: &mut Vec<u8>) -> Option<()> {
		let mut chunk = [0; 1 << 13];
		loop {
			let (before_in, before_out) = (self.state.total_in(), self.state.total_out());
			let status = self.state.decompress(input, &mut chunk, FlushDecompress::Sync).ok()?;
			input = &input[(self.state.total_in() - before_in) as usize..];
			let len = (self.state.total_out() - before_out) as usize;
			self.len += len as u64;
			if status == Status::StreamEnd || self.len > u64::from(size) {
				return None;
			}
			out.extend_from_slice(&chunk[..len]);
			if input.is_empty() && len < chunk.len() {
				return Some(());
			}
			if len == 0 && status == Status::BufError {
				return None;
			}
		}
	}
}
