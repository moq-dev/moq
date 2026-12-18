//! AV1 sequence headers for unwrapped fMP4 samples.
//!
//! An fMP4 source may carry its sequence header only in `av1C`'s `configOBUs` and the first
//! keyframe. Every group the import publishes is joined on its own, so each sync sample without a
//! header gets the one held: the `av1C`'s, then the latest in band, since a new one starts a new
//! coded sequence. When the latest in band can no longer be trusted (a sync sample whose header
//! cannot be read or held, or a rejoin across a gap), the held header falls back to the `av1C`'s,
//! the track's declared configuration, until a later sample carries one again.

use bytes::{Bytes, BytesMut};

use crate::codec::av1::{Lead, find_sequence_header, lead};

/// The most bytes a sync sample holds back to find its first picture OBU; one whose leading OBUs
/// run longer publishes as it is, as does one [`lead`] cannot read.
const MAX_LEAD: usize = 64 * 1024;

/// The largest sample a header is added to. moq-net refuses a frame past 32 MiB, its container
/// prefix included, so a sample that fits only as it came publishes as it came.
const MAX_RESTORED: usize = 32 * 1024 * 1024 - 1024;

/// The largest sequence header held to restore. A conformant one, with all 32 operating points and
/// their decoder models, stays well under this; a larger one is not repeated into later samples.
const MAX_HEADER: usize = 1024;

/// An AV1 track's held sequence header.
pub(super) struct Av1 {
	/// The `av1C`'s whole sequence header, the fallback when the one in band is unknown.
	config: Option<Bytes>,
	/// The header restored to sync samples that lack one.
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
		let config = find_sequence_header(config_obus).filter(|header| whole(header));
		Self {
			held: config.clone(),
			config,
		}
	}

	/// Fall back to the `av1C`'s header, after a gap that may have carried a new one in band.
	pub fn reset(&mut self) {
		self.held = self.config.clone();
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
					match whole(header) {
						true => self.held = Some(Bytes::copy_from_slice(header)),
						false => self.reset(),
					}
					break None;
				}
				Lead::Lacks(at) => {
					let fits = |header: &Bytes| len.checked_add(header.len()).is_some_and(|len| len <= MAX_RESTORED);
					break self.held.clone().filter(fits).map(|header| (at, header));
				}
				// Whatever header this sample carries, the one held from band may no longer be current.
				Lead::Short(_) | Lead::Unreadable => {
					self.reset();
					break None;
				}
			}
		};
		Some(Staged {
			lead: held.split().freeze(),
			header,
		})
	}
}

/// Whether `obu` is one sequence header, no longer than [`MAX_HEADER`], that states its size and
/// holds every byte it declares, so it can go ahead of a sample's other OBUs.
fn whole(obu: &[u8]) -> bool {
	obu.len() <= MAX_HEADER
		&& obu.first().is_some_and(|header| header & 0x02 != 0)
		&& lead(obu, obu.len()) == Lead::Carries(0..obu.len())
}

#[cfg(test)]
mod tests {
	use bytes::BytesMut;

	use super::{Av1, MAX_RESTORED};

	/// An av1C whose sequence header declares more bytes than it holds restores nothing.
	#[test]
	fn a_truncated_config_header_is_not_held() {
		let header = &crate::codec::av1::fixtures::RESIZED_KEY[2..15];
		assert_eq!(Av1::new(header).held.as_deref(), Some(header));
		assert_eq!(Av1::new(&[0x0a, 0x7f, 0x00]).held, None);
		assert_eq!(Av1::new(&header[..header.len() - 1]).held, None);
	}

	/// A sync sample whose lead cannot be read ends the use of the header held from band, falling
	/// back to the av1C's, and a sample that would outgrow a frame with it publishes as it came.
	#[test]
	fn a_header_is_added_only_while_current_and_fitting() {
		let key = crate::codec::av1::fixtures::RESIZED_KEY;
		let headerless = [&key[..2], &key[15..]].concat();
		let stage = |av1: &mut Av1, sample: &[u8], len: usize| {
			av1.stage(&mut BytesMut::new(), &mut &sample[..], len)
				.expect("staged")
				.header
		};

		let modelled_key = crate::codec::av1::fixtures::MODELLED_KEY;
		let modelled = &modelled_key[2..36];
		let mut av1 = Av1::new(&key[2..15]);
		assert!(stage(&mut av1, &headerless, MAX_RESTORED - 13).is_some());
		assert!(stage(&mut av1, &headerless, MAX_RESTORED - 12).is_none());
		assert!(stage(&mut av1, modelled_key, modelled_key.len()).is_none());
		assert_eq!(
			av1.held.as_deref(),
			Some(modelled),
			"a new header in band replaces the av1C's"
		);
		assert!(stage(&mut av1, &[0x80], 1).is_none());
		assert_eq!(
			av1.held.as_deref(),
			Some(&key[2..15]),
			"an unreadable lead falls back to the av1C's"
		);
		assert!(stage(&mut av1, &headerless, headerless.len()).is_some());

		let mut bare = Av1::new(&[]);
		assert!(stage(&mut bare, key, key.len()).is_none());
		assert!(stage(&mut bare, &[0x80], 1).is_none());
		assert!(
			stage(&mut bare, &headerless, headerless.len()).is_none(),
			"no av1C header, nothing to fall back to"
		);
	}
}
