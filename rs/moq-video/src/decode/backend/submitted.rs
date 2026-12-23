//! Exact timestamps for codecs that carry only whole microseconds.
//!
//! A hardware decoder copies a timestamp from each access unit onto the picture
//! it becomes, but as an integer of microseconds. A [`Timestamp`] is an instant
//! at its own scale, and a 90 kHz or nanosecond tick is usually not a whole
//! microsecond, so rebuilding one from what the codec returns names a different
//! instant: it truncates, and a frame can land below its group's start.
//!
//! [`Submitted`] keeps the real timestamps beside the codec, keyed by the
//! microseconds that ride through it, so each picture gets back the exact one its
//! access unit went in with.

use std::collections::VecDeque;

use moq_net::{TimeOverflow, Timestamp};

use super::Codec;
use crate::Error;
use crate::decode::decoder::owes_picture;

/// How many access units may be waiting for a picture before the oldest is
/// forgotten.
///
/// Bounded by design, not by the deepest reordering any codec holds: an access
/// unit that never produces a picture (a dropped or corrupt one) costs a slot,
/// not the stream, and a peer cannot grow it.
const REMEMBERED: usize = 64;

/// The access units a codec has taken whose pictures are not out yet.
pub(super) struct Submitted {
	codec: Codec,
	/// Oldest first.
	units: VecDeque<Unit>,
	/// The first unit since open or a clear, the keyframe decoding started at.
	start: Option<Timestamp>,
	/// Units forgotten over [`REMEMBERED`] since then that [`Unit::missing`] would count.
	evicted: usize,
	/// Pictures since then that named no unit owing one, each of which some such unit still became.
	unmatched: usize,
	undecoded: u64,
}

struct Unit {
	/// The microseconds it rides the codec under.
	key: u64,
	timestamp: Timestamp,
	/// It should come out as a picture, and nothing has said otherwise yet.
	owed: bool,
}

impl Unit {
	/// Whether ending without this unit's picture loses one, for a codec that started at `start`.
	///
	/// A picture presented before the first keyframe leads it, and may reference a GOP the codec
	/// never saw, so a codec that skips it lost nothing.
	fn missing(&self, start: Option<Timestamp>) -> bool {
		self.owed && Some(self.timestamp) >= start
	}
}

impl Submitted {
	pub(super) fn new(codec: Codec) -> Self {
		Self {
			codec,
			units: VecDeque::new(),
			start: None,
			evicted: 0,
			unmatched: 0,
			undecoded: 0,
		}
	}

	/// The microseconds an access unit rides the codec under, refused for an
	/// [unscaled](Timestamp::unscaled) timestamp, which has no time to carry.
	///
	/// Unique among the access units outstanding: one that would share its whole
	/// microsecond with another goes a microsecond later, so a picture always
	/// finds its own access unit, at the cost of at most a bounded handful of
	/// microseconds the codec sees and no caller does.
	pub(super) fn key(&self, timestamp: Timestamp) -> Result<u64, TimeOverflow> {
		let mut key = u64::try_from(timestamp.as_micros()?).map_err(|_| TimeOverflow)?;
		while self.units.iter().any(|unit| unit.key == key) {
			key = key.checked_add(1).ok_or(TimeOverflow)?;
		}
		Ok(key)
	}

	/// Record an access unit handed to the codec under `key`, forgetting the
	/// oldest once [`REMEMBERED`] are outstanding.
	///
	/// A keyframe owes a picture even when damage left it no slice.
	pub(super) fn remember(&mut self, key: u64, timestamp: Timestamp, access_unit: &[u8], keyframe: bool) {
		self.start.get_or_insert(timestamp);
		if self.units.len() == REMEMBERED
			&& let Some(unit) = self.units.pop_front()
		{
			self.evicted += usize::from(unit.missing(self.start));
		}
		self.units.push_back(Unit {
			key,
			timestamp,
			owed: keyframe || owes_picture(self.codec, access_unit),
		});
	}

	/// The timestamp the access unit behind a picture went in with, given the
	/// microseconds the codec returned with it.
	///
	/// Falls back to those microseconds when the codec stamped a picture with
	/// nothing that was submitted, which is the best that can be said of it.
	pub(super) fn restore(&mut self, key: u64) -> Result<Timestamp, Error> {
		// Searched rather than popped: a decoder is free to hand pictures back in
		// presentation order, which is not the order they went in.
		let found = self.units.iter().position(|unit| unit.key == key);
		match found.and_then(|at| self.take(at)) {
			Some(timestamp) => Ok(timestamp),
			None => {
				self.unmatched += 1;
				Ok(Timestamp::from_micros(key)?)
			}
		}
	}

	/// Like [`restore`](Self::restore) for a codec whose keys are no time of their own: a picture
	/// that names no unit takes the oldest owing one, or `None` when nothing is outstanding.
	#[cfg(any(test, target_os = "windows"))]
	pub(super) fn restore_or_oldest(&mut self, key: Option<u64>) -> Option<Timestamp> {
		let named = key.and_then(|key| self.units.iter().position(|unit| unit.key == key));
		let at = named.or_else(|| self.units.iter().position(|unit| unit.owed));
		let taken = at.and_then(|at| self.take(at));
		self.unmatched += usize::from(taken.is_none());
		taken
	}

	/// Remove the unit at `at`, whose picture came out.
	fn take(&mut self, at: usize) -> Option<Timestamp> {
		let unit = self.units.remove(at)?;
		// The codec stamped another unit's picture with this one, such as SEI sent ahead of it.
		self.unmatched += usize::from(!unit.owed);
		Some(unit.timestamp)
	}

	/// Forget an access unit the codec refused, which its error already reported.
	#[cfg(all(target_os = "linux", any(feature = "nvidia", feature = "vaapi")))]
	pub(super) fn forget(&mut self, key: u64) {
		self.units.retain(|unit| unit.key != key);
	}

	/// Count the unit under `key` no further, returning whether it still owed a picture. It stays
	/// for [`restore`](Self::restore), as its picture may come out despite the damage.
	pub(super) fn settle(&mut self, key: u64) -> bool {
		let unit = self.units.iter_mut().find(|unit| unit.key == key);
		unit.is_some_and(|unit| std::mem::take(&mut unit.owed))
	}

	/// Leave `pictures` the codec decoded, but the backend counted lost itself, out of
	/// [`undecoded`](Self::undecoded).
	#[cfg(any(test, all(target_os = "android", feature = "mediacodec")))]
	pub(super) fn settle_unnamed(&mut self, pictures: usize) {
		self.unmatched += pictures;
	}

	/// Forget everything outstanding, once the codec has dropped or drained it. Whatever had no
	/// picture by then never will, which [`undecoded`](Self::undecoded) reports.
	pub(super) fn clear(&mut self) {
		let start = self.start.take();
		let outstanding = self.units.drain(..).filter(|unit| unit.missing(start)).count();
		let missing = outstanding + std::mem::take(&mut self.evicted);
		self.undecoded += missing.saturating_sub(std::mem::take(&mut self.unmatched)) as u64;
	}

	/// Take the count for [`Backend::undecoded`](super::Backend::undecoded).
	pub(super) fn undecoded(&mut self) -> u64 {
		std::mem::take(&mut self.undecoded)
	}
}

#[cfg(test)]
mod test;
