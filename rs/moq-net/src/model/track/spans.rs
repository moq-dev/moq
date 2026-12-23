//! The spans a track's groups hold, which keep each group's start and frames off its
//! neighbors': a lower group's frames and end stay at or below a higher group's start.
//!
//! Kept on the track's cache account rather than its state, so a group writing a frame past
//! its first checks and raises its own span without the track lock. Values are raw counts in
//! the track's timescale (a group key on a scale-less track), so the exclusive end past a
//! frame at the top of the range saturates instead of overflowing.

use std::collections::BTreeMap;
use std::ops::Bound;

use crate::{Error, Result, StreamError, group};

/// Where a checked group starts, and the lowest start the group after it may take: past its
/// latest frame and at or past the end it finished at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
	start: u64,
	next: u64,
}

impl Span {
	/// A group that just wrote frame 0 at `start`.
	fn new(start: u64) -> Self {
		Self {
			start,
			next: start.saturating_add(1),
		}
	}
}

/// The checked spans of a track's cached groups, by key, and the highest one that left the
/// cache. Held under one lock across a check and the write it admits, so no other group's
/// check lands in between: locks are ordered track, then spans, then group.
#[derive(Default)]
pub(in crate::model) struct Spans {
	/// The spans of the cached groups whose frame 0 fit between their neighbors (see
	/// [`group::Origin::Bound`]), so a group finds its neighbors without walking groups not
	/// yet started.
	bounds: BTreeMap<u64, Span>,
	/// The key and span of the highest-key group that left the cache holding one. Eviction is
	/// not a key prefix, so a group above it is checked against it as well as its cached
	/// neighbors; one at or below it may have lost its lower bound. One entry, so nothing
	/// grows with the cache.
	evicted: Option<(u64, Span)>,
}

impl Spans {
	/// Where group `key` must start and the starts above it its frames and end stay below:
	/// the nearest checked spans cached on either side, since groups land out of key order,
	/// and the eviction watermark. A group at or below the watermark is late: its floor may be
	/// gone, so the watermark caps it instead.
	pub(in crate::model) fn neighbors(&self, key: u64) -> Neighbors {
		let (below, above) = match self.bounds.last_key_value() {
			// Past every span, as an append is: one walk down the spine.
			Some((&last, span)) if last < key => (Some(span.next), None),
			None => (None, None),
			Some(_) => (
				self.bounds.range(..key).next_back().map(|(_, span)| span.next),
				self.bounds
					.range((Bound::Excluded(key), Bound::Unbounded))
					.next()
					.map(|(_, span)| span.start),
			),
		};
		match self.evicted {
			// The evicted group itself, fetched again, starts where it did.
			Some((evicted, _)) if key == evicted => Neighbors {
				floor: below,
				ceiling: above,
				late: true,
			},
			Some((evicted, span)) if key < evicted => Neighbors {
				floor: below,
				ceiling: Some(above.map_or(span.start, |above| above.min(span.start))),
				late: true,
			},
			Some((_, span)) => Neighbors {
				floor: Some(below.map_or(span.next, |below| below.max(span.next))),
				ceiling: above,
				late: false,
			},
			None => Neighbors {
				floor: below,
				ceiling: above,
				late: false,
			},
		}
	}

	/// Group `key` started at `start` between its neighbors: its span bounds theirs.
	pub(in crate::model) fn bind(&mut self, key: u64, start: u64) {
		// A second copy replaying frame zero must not shorten the first copy's span.
		self.bounds.entry(key).or_insert_with(|| Span::new(start));
	}

	/// Refuse a frame of group `key` at `timestamp` at or past the start above with
	/// [`StreamError::TimestampMismatch`], else raise the group's span past it, as
	/// [`Self::extend`] does: one walk of the spans, since every frame after the first pays
	/// for it. Raised before the write commits, so a write that fails after its check still
	/// holds the span past it, which only refuses a neighbor's start inside it.
	pub(in crate::model) fn frame(&mut self, key: u64, timestamp: u64) -> Result<()> {
		let (own, above) = match self.bounds.last_key_value() {
			// The live edge, the usual writer, has no span above it: one walk down the spine.
			Some((&last, _)) if last == key => (self.bounds.last_entry().map(|edge| edge.into_mut()), None),
			_ => {
				let mut from = self.bounds.range_mut(key..);
				match from.next() {
					Some((&at, span)) if at == key => (Some(span), from.next().map(|(_, span)| span.start)),
					above => (None, above.map(|(_, span)| span.start)),
				}
			}
		};
		let (own, ceiling) = match &mut self.evicted {
			Some((evicted, span)) if *evicted == key => (Some(span), above),
			Some((evicted, span)) if key < *evicted => {
				(own, Some(above.map_or(span.start, |above| above.min(span.start))))
			}
			_ => (own, above),
		};
		if ceiling.is_some_and(|ceiling| timestamp >= ceiling) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		if let Some(span) = own {
			span.next = span.next.max(timestamp.saturating_add(1));
		}
		Ok(())
	}

	/// Group `key` reached `next`, past a frame or at its end: no later group starts below
	/// it. Only a group still bound, or the watermark's, has a span to raise: a writer the
	/// cache let go of may still write past where it was evicted.
	pub(in crate::model) fn extend(&mut self, key: u64, next: u64) {
		let span = match &mut self.evicted {
			Some((evicted, span)) if *evicted == key => Some(span),
			_ => self.bounds.get_mut(&key),
		};
		if let Some(span) = span {
			span.next = span.next.max(next);
		}
	}

	/// Group `key` left the cache without bounding anything more.
	pub(in crate::model) fn remove(&mut self, key: u64) {
		self.bounds.remove(&key);
	}

	/// Group `key` was evicted: its span leaves the cache, raising the watermark to it.
	pub(in crate::model) fn evict(&mut self, key: u64) {
		if let Some(span) = self.bounds.remove(&key)
			&& self.evicted.is_none_or(|(evicted, _)| key > evicted)
		{
			self.evicted = Some((key, span));
		}
	}

	/// Keep only the spans of the groups `cached` still holds.
	pub(in crate::model) fn retain(&mut self, mut cached: impl FnMut(u64) -> bool) {
		self.bounds.retain(|&key, _| cached(key));
	}
}

/// The starts a group's frames must fall between: a timed track never holds a group whose
/// start is inside the span before it, nor a frame or end past the start after it.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::model) struct Neighbors {
	/// The lowest start the group may take.
	floor: Option<u64>,
	/// The start of the group above, which its frames stay below and its end at or below.
	ceiling: Option<u64>,
	/// At or below the eviction watermark, where the floor may have been evicted.
	late: bool,
}

impl Neighbors {
	/// The lowest start the group may take, past the span below it.
	pub(in crate::model) fn floor(&self) -> u64 {
		self.floor.unwrap_or(0)
	}

	/// Refuse a `start` inside the span below or at or past the start above with
	/// [`StreamError::TimestampMismatch`], or say how the group holds it: starts strictly
	/// increase, and none lands inside a lower group's span.
	pub(in crate::model) fn admit(&self, start: u64) -> Result<group::Origin> {
		if self.floor.is_some_and(|floor| start < floor) {
			return Err(Error::Stream(StreamError::TimestampMismatch));
		}
		self.frame(start)?;
		Ok(match self.late {
			true => group::Origin::Unverified,
			false => group::Origin::Bound,
		})
	}

	/// Refuse a frame at `timestamp` at or past the start above with
	/// [`StreamError::TimestampMismatch`]: a lower group's frames come before a higher one's.
	pub(in crate::model) fn frame(&self, timestamp: u64) -> Result<()> {
		match self.ceiling.is_some_and(|ceiling| timestamp >= ceiling) {
			true => Err(Error::Stream(StreamError::TimestampMismatch)),
			false => Ok(()),
		}
	}

	/// Refuse an `end` past the start above with [`StreamError::TimestampMismatch`]: a span
	/// holds no other group's start.
	pub(in crate::model) fn end(&self, end: u64) -> Result<()> {
		match self.ceiling.is_some_and(|ceiling| end > ceiling) {
			true => Err(Error::Stream(StreamError::TimestampMismatch)),
			false => Ok(()),
		}
	}
}

#[test]
fn replaying_a_head_keeps_the_furthest_frame_of_another_copy() {
	let mut spans = Spans::default();
	spans.bind(10, 10);
	spans.frame(10, 40).unwrap();
	spans.bind(10, 10);
	assert!(spans.neighbors(20).admit(20).is_err());
	assert!(spans.neighbors(41).admit(41).is_ok());
}
