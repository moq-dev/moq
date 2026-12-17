//! AV1 sequence headers for unwrapped fMP4 samples.
//!
//! An fMP4 source may carry its sequence header only in `av1C`'s `configOBUs` and the first
//! keyframe. Every group the import publishes is joined on its own, so each sync sample without a
//! header gets the one held: the `av1C`'s, then the latest in band, since a new one starts a new
//! coded sequence.

use bytes::{Bytes, BytesMut};

use crate::codec::av1::{Lead, find_sequence_header, lead};

/// The most bytes a sync sample holds back to find its first picture OBU; one whose leading OBUs
/// run longer publishes as it is, as does one [`lead`] cannot read.
const MAX_LEAD: usize = 64 * 1024;

/// An AV1 track's held sequence header.
pub(super) struct Av1 {
	held: Option<Bytes>,
}

/// A sync sample's leading bytes, once they show where its header goes.
pub(super) struct Staged {
	/// The bytes held back, to write first.
	pub lead: Bytes,
	/// The header to write, and its offset into `lead`, when the sample lacks one.
	pub header: Option<(usize, Bytes)>,
}

impl Staged {
	/// The bytes the header adds to the sample.
	pub fn added(&self) -> usize {
		self.header.as_ref().map_or(0, |(_, header)| header.len())
	}
}

impl Av1 {
	/// Hold the sequence header in an `av1C`'s `configOBUs`, if there is a whole one.
	pub fn new(config_obus: &[u8]) -> Self {
		Self {
			held: find_sequence_header(config_obus).filter(|header| whole(header)),
		}
	}

	/// Hold `chunk` of a sync sample of `len` bytes behind the bytes `held` already has, until they
	/// show where its header goes, or return `None` while more are needed.
	pub fn stage(&mut self, held: &mut BytesMut, chunk: &mut &[u8], len: usize) -> Option<Staged> {
		let header = loop {
			match lead(held, len) {
				Lead::Short(need) if need <= MAX_LEAD => {
					if chunk.is_empty() {
						return None;
					}
					// The whole read, so a unit arriving in small reads is scanned once per read.
					let take = chunk.len().min(MAX_LEAD - held.len());
					held.extend_from_slice(&chunk[..take]);
					*chunk = &chunk[take..];
				}
				Lead::Carries(range) => {
					let header = &held[range];
					if whole(header) {
						self.held = Some(Bytes::copy_from_slice(header));
					}
					break None;
				}
				Lead::Lacks(at) => break self.held.clone().map(|header| (at, header)),
				Lead::Short(_) | Lead::Unreadable => break None,
			}
		};
		Some(Staged {
			lead: held.split().freeze(),
			header,
		})
	}
}

/// Whether `obu` is one sequence header that states its size and holds every byte it declares, so
/// it can go ahead of a sample's other OBUs.
fn whole(obu: &[u8]) -> bool {
	obu.first().is_some_and(|header| header & 0x02 != 0) && lead(obu, obu.len()) == Lead::Carries(0..obu.len())
}

#[cfg(test)]
mod tests {
	use super::Av1;

	/// An av1C whose sequence header declares more bytes than it holds restores nothing.
	#[test]
	fn a_truncated_config_header_is_not_held() {
		let header = &crate::codec::av1::fixtures::RESIZED_KEY[2..15];
		assert_eq!(Av1::new(header).held.as_deref(), Some(header));
		assert_eq!(Av1::new(&[0x0a, 0x7f, 0x00]).held, None);
		assert_eq!(Av1::new(&header[..header.len() - 1]).held, None);
	}
}
