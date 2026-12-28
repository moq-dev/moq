//! The spans a track's groups hold, which keep each group's start and frames off its
//! neighbors': a lower group's frames and end stay at or below a higher group's start.
//!
//! Kept on the track's cache account rather than its state, so a group writing a frame past
//! its first checks and raises its own span without the track lock. Values are raw counts in
//! the track's timescale (a group key on a scale-less track), so the exclusive end past a
//! frame at the top of the range saturates instead of overflowing.

use std::collections::BTreeMap;
use std::ops::Bound;

use crate::{Error, Result, Timestamp, TimestampError, group};

/// How strictly a group's frames are kept off its neighbors'.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::model) enum Rule {
	/// A local producer: a lower group's frames all come before a higher one's start.
	#[default]
	Strict,
	/// TEMPORARY MIGRATION, delete in 0.23 with [`crate::recv::Group::new`]'s mark: a session
	/// receiving the group. `moq-cli` 0.22.0-0.22.4 closed each video group with an empty frame
	/// at the next group's start, so a received group's later frames may reach the start above,
	/// and a received group may start at the latest frame below, whichever arrives first.
	Received,
}

impl Rule {
	/// Whether a frame after frame 0 at `timestamp` runs into the group starting at `ceiling`.
	fn overlaps(self, timestamp: u64, ceiling: u64) -> bool {
		match self {
			Self::Strict => timestamp >= ceiling,
			Self::Received => timestamp > ceiling,
		}
	}
}

/// Where a checked group starts, its latest frame, and the end it finished at (its start until
/// then).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
	start: u64,
	latest: u64,
	end: u64,
}

impl Span {
	/// A group that just wrote frame 0 at `start`.
	fn new(start: u64) -> Self {
		Self {
			start,
			latest: start,
			end: start,
		}
	}

	/// The lowest start the group after it may take under its `rule`: past its latest frame and at
	/// or past its end. Starts strictly increase whoever writes them.
	fn next(&self, rule: Rule) -> u64 {
		let past = match rule {
			Rule::Received if self.latest > self.start => self.latest,
			_ => self.latest.saturating_add(1),
		};
		past.max(self.end)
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
	/// Whether keys are sequence numbers, which say nothing of where a group starts (see
	/// [`super::upstream::Upstream::starts_at_keys`]).
	sequenced: bool,
}

impl Spans {
	/// Take each key as a sequence number rather than its group's start.
	pub(in crate::model) fn sequenced(&mut self) {
		self.sequenced = true;
	}

	/// Where group `key`, checked by `rule`, must start and the starts above it its frames and
	/// end stay below: the nearest checked spans cached on either side, since groups land out of
	/// key order, and the eviction watermark. A group at or below the watermark is late: its floor may be
	/// gone, so the watermark caps it instead.
	pub(in crate::model) fn neighbors(&self, key: u64, rule: Rule) -> Neighbors {
		let (below, above) = match self.bounds.last_key_value() {
			// Past every span, as an append is: one walk down the spine.
			Some((&last, span)) if last < key => (Some((span.start, span.next(rule))), None),
			None => (None, None),
			Some(_) => (
				self.bounds
					.range(..key)
					.next_back()
					.map(|(_, span)| (span.start, span.next(rule))),
				self.bounds
					.range((Bound::Excluded(key), Bound::Unbounded))
					.next()
					.map(|(_, span)| span.start),
			),
		};
		let proven = (!self.sequenced).then_some(key);
		match self.evicted {
			// The evicted group itself, fetched again, starts where it did.
			Some((evicted, _)) if key == evicted => Neighbors {
				floor: below,
				ceiling: above,
				late: true,
				proven,
				rule,
			},
			Some((evicted, span)) if key < evicted => Neighbors {
				floor: below,
				ceiling: Some(above.map_or(span.start, |above| above.min(span.start))),
				late: true,
				proven,
				rule,
			},
			Some((_, span)) => {
				let evicted = (span.start, span.next(rule));
				Neighbors {
					floor: Some(match below {
						Some(below) if below.1 >= evicted.1 => below,
						_ => evicted,
					}),
					ceiling: above,
					late: false,
					proven,
					rule,
				}
			}
			None => Neighbors {
				floor: below,
				ceiling: above,
				late: false,
				proven,
				rule,
			},
		}
	}

	/// Group `key` started at `start` between its neighbors: its span bounds theirs.
	pub(in crate::model) fn bind(&mut self, key: u64, start: u64) {
		// A second copy replaying frame zero must not shorten the first copy's span.
		self.bounds.entry(key).or_insert_with(|| Span::new(start));
	}

	/// Refuse a frame of group `key` at `timestamp` at or past the start above with
	/// [`Error::Timestamp`], else raise the group's span to it, as
	/// [`Self::reach`] does: one walk of the spans, since every frame after the first pays
	/// for it. Raised before the write commits, so a write that fails after its check still
	/// holds the span past it, which only refuses a neighbor's start inside it.
	pub(in crate::model) fn frame(&mut self, key: u64, timestamp: Timestamp, rule: Rule) -> Result<()> {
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
		if let Some(ceiling) = ceiling
			&& rule.overlaps(timestamp.value(), ceiling)
		{
			return Err(next(timestamp, ceiling));
		}
		if let Some(span) = own {
			span.latest = span.latest.max(timestamp.value());
		}
		Ok(())
	}

	/// Group `key` wrote a frame at `latest`: no later group starts below it.
	pub(in crate::model) fn reach(&mut self, key: u64, latest: u64) {
		if let Some(span) = self.held(key) {
			span.latest = span.latest.max(latest);
		}
	}

	/// Group `key` finished at `end`: no later group starts below it.
	pub(in crate::model) fn finish(&mut self, key: u64, end: u64) {
		if let Some(span) = self.held(key) {
			span.end = span.end.max(end);
		}
	}

	/// The span of group `key` to raise. Only a group still bound, or the watermark's, has one:
	/// a writer the cache let go of may still write past where it was evicted.
	fn held(&mut self, key: u64) -> Option<&mut Span> {
		match &mut self.evicted {
			Some((evicted, span)) if *evicted == key => Some(span),
			_ => self.bounds.get_mut(&key),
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
	/// The start of the group below, and the lowest start its span leaves the group.
	floor: Option<(u64, u64)>,
	/// The start of the group above, which its frames stay below and its end at or below.
	ceiling: Option<u64>,
	/// At or below the eviction watermark, where the floor may have been evicted.
	late: bool,
	/// The start the group's key proves on its own, `None` where keys are sequence numbers.
	proven: Option<u64>,
	/// How the group is checked.
	rule: Rule,
}

impl Neighbors {
	/// Refuse a `start` inside the span below or at or past the start above with
	/// [`Error::Timestamp`], or say how the group holds it: starts strictly
	/// increase, and none lands inside a lower group's span.
	pub(in crate::model) fn admit(&self, start: Timestamp) -> Result<group::Origin> {
		if let Some((below, lowest)) = self.floor
			&& start.value() < lowest
		{
			return Err(TimestampError::Start {
				start,
				newest: Some(Timestamp::tick(below, start.scale())),
				lowest: Timestamp::tick(lowest, start.scale()),
			}
			.into());
		}
		if let Some(ceiling) = self.ceiling
			&& start.value() >= ceiling
		{
			return Err(next(start, ceiling));
		}
		Ok(match self.late {
			true if self.proven == Some(start.value()) => group::Origin::Verified,
			true => group::Origin::Unverified,
			false => group::Origin::Bound,
		})
	}

	/// Refuse a frame after frame 0 at `timestamp` at or past the start above with
	/// [`Error::Timestamp`]: a lower group's frames come before a higher one's.
	pub(in crate::model) fn frame(&self, timestamp: Timestamp) -> Result<()> {
		match self.ceiling {
			Some(ceiling) if self.rule.overlaps(timestamp.value(), ceiling) => Err(next(timestamp, ceiling)),
			_ => Ok(()),
		}
	}

	/// Refuse an `end` past the start above with [`Error::Timestamp`]: a span
	/// holds no other group's start.
	pub(in crate::model) fn end(&self, end: Timestamp) -> Result<()> {
		match self.ceiling {
			Some(ceiling) if end.value() > ceiling => Err(next(end, ceiling)),
			_ => Ok(()),
		}
	}

	/// The lowest start the group below leaves this one, or 0 with none below.
	pub(in crate::model) fn lowest(&self) -> u64 {
		self.floor.map_or(0, |(_, lowest)| lowest)
	}
}

/// `timestamp` ran into the group starting at `ceiling`.
fn next(timestamp: Timestamp, ceiling: u64) -> Error {
	TimestampError::Next {
		timestamp,
		next: Timestamp::tick(ceiling, timestamp.scale()),
	}
	.into()
}

#[test]
fn replaying_a_head_keeps_the_furthest_frame_of_another_copy() {
	let mut spans = Spans::default();
	spans.bind(10, 10);
	spans.frame(10, Timestamp::unscaled(40), Rule::Strict).unwrap();
	spans.bind(10, 10);
	let admit = |start| spans.neighbors(start, Rule::Strict).admit(Timestamp::unscaled(start));
	assert!(admit(20).is_err());
	assert!(admit(41).is_ok());
}
