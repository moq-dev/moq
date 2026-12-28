use std::borrow::Cow;

use crate::{
	Path,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder, Form, varint},
};

use super::{Message, Version};
use crate::track::Order;

/// Sent by the subscriber to request the groups of a track within its ranges.
///
/// Objects will use the provided ID instead of the full track name, to save bytes.
#[derive(Clone, Debug)]
pub struct Subscribe<'a> {
	pub id: u64,
	pub broadcast: Path,
	/// The identity the subscriber expects; see [`crate::origin::RouteInfo::identity`].
	/// Lite07+ only.
	pub identity: Option<crate::Identity>,
	/// The forwarding node whose claim the request follows, or `None` for whichever the
	/// publisher selects. Lite07+ only.
	pub node: Option<crate::route::NodeName>,
	pub track: Cow<'a, str>,
	pub priority: i8,
	/// The subscriber's `Subscriber Max Age` before lite-07, or `None` for no limit beyond the
	/// publisher's. Lite01/02 carry none and decode as `None`; lite03-06 can't say `None` (see
	/// [`encode_max_delay`]). Lite-07 carries a max age on each [`Anchor::Live`] start instead,
	/// so this is ignored there and decodes as `None`.
	pub max_delay: Option<std::time::Duration>,
	/// The spans to deliver, never empty. Lite07+ carries any number; earlier wires carry
	/// exactly one (see [`Range`]).
	pub ranges: Vec<Range>,
	/// Which pending group to send first. Lite07+ only; earlier wires decode as
	/// [`Order::Descending`] and cannot ask for anything else.
	pub order: Order,
	/// Whether each frame is delivered as its header alone, without its payload, for the
	/// subscription's whole life. Lite07+ only: an earlier wire cannot carry it, so
	/// encoding one there fails rather than asking for the payload.
	pub meta: bool,
	/// The subscription this one takes over from. Lite07+ only, and only to a peer whose SETUP
	/// offered it.
	pub continues: Option<Continues>,
}

/// The live subscription a SUBSCRIBE takes over from, for the same broadcast, identity, track
/// and `meta`: a route moved while both ends kept this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Continues {
	/// Its Subscribe ID.
	pub id: u64,
	/// The first group the subscriber counts from its Group Streams too. An older one arrived
	/// already, or is not to be counted on.
	pub from: u64,
}

impl Subscribe<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> Subscribe<'static> {
		Subscribe {
			id: self.id,
			broadcast: self.broadcast,
			identity: self.identity,
			node: self.node,
			track: Cow::Owned(self.track.into_owned()),
			priority: self.priority,
			max_delay: self.max_delay,
			ranges: self.ranges,
			order: self.order,
			meta: self.meta,
			continues: self.continues,
		}
	}
}

pub(crate) use crate::track::Policy;

/// A lite-07 SUBSCRIBE_UPDATE's change to a live range in place, which keeps where it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retune {
	/// Its new priority and order.
	pub policy: Policy,
	/// A live join's new max age, `None` for no limit; always `None` for any other range.
	pub max: Option<std::time::Duration>,
}

#[cfg(test)]
impl Retune {
	/// A retune of a live join's max age alone, at the default priority and order.
	pub(crate) fn max(max: Option<std::time::Duration>) -> Self {
		Self {
			policy: Policy::default(),
			max,
		}
	}
}

/// One end of a [`Range`], as the wire carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Anchor {
	/// A position: a start delivers from it, and an end stops just before it. Matches the
	/// named group exactly (never falling back to an earlier group whose span contains it).
	/// Frame may be 0 (whole group from frame 0, or exclusive end before that group's frame 0).
	Absolute(crate::track::Position),
	/// The group containing this time in the track's timescale (the highest start at or
	/// below it), included as an end. Lite07+ only.
	Time(u64),
	/// A live join reaching back past every group, whose groups expire once they fall `max`
	/// behind the live edge (`None` for no limit beyond the publisher's), carried in whole
	/// milliseconds, rounded up. A start only, lite07+ only: an older wire carries it as no
	/// start.
	Live {
		/// Whether it joined at the latest group instead, which a retune widening `max` never
		/// moves: the wire's `Min Age` of 0 ms, sent beside a `max` of 0 alone (see
		/// [`Self::live`]). Any other `Min Age` is ignored.
		latest: bool,
		max: Option<std::time::Duration>,
	},
	/// A live join already placed at this position, whose groups expire once they fall `max`
	/// behind the live edge, as a [`Self::Live`] start's do. Its frame may be 0, the whole
	/// group. A start only, lite07+ only: a route switch asking a new upstream for a join an
	/// earlier one placed, which an older wire carries as the position.
	Joined {
		at: crate::track::Position,
		max: Option<std::time::Duration>,
	},
}

impl Anchor {
	/// A live join whose groups expire once they fall `max` behind the live edge, at the latest
	/// group when no other is within it, so a deployed 0.22 peer serves that group alone.
	pub(crate) fn live(max: Option<std::time::Duration>) -> Self {
		Self::Live {
			latest: max == Some(std::time::Duration::ZERO),
			max,
		}
	}
}

/// A span of a track, as the wire carries it.
///
/// Before lite-07 a subscription carries exactly one, in `Group Start` and `Group End` and
/// their frame bounds. An absent `Group Start` decodes as no start, and so does a lite-06
/// `Group Start` of 0 with a `Frame Start` of 0, the same absence of a floor there. No start
/// encodes as an absent `Group Start`, which a pre-06 publisher reads as the latest group and
/// a lite-06 one as no floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Range {
	/// Where delivery starts, or `None` for the oldest group the max age allows.
	pub start: Option<Anchor>,
	/// Where delivery stops, or `None` to follow the live edge.
	pub end: Option<Anchor>,
	/// How urgently this range's groups go out, higher first. Lite07+ carries one per range;
	/// earlier wires carry [`Subscribe::priority`] for the whole subscription instead.
	pub priority: i8,
	/// Which of this range's pending groups goes out first. Lite07+ carries one per range;
	/// earlier wires carry [`Subscribe::order`] for the whole subscription instead.
	pub order: Order,
}

impl Range {
	/// Everything from the oldest group the max age allows onward, at the default priority and
	/// order.
	pub const OPEN: Self = Self {
		start: None,
		end: None,
		priority: 0,
		order: Order::Descending,
	};

	/// This range's span at `policy`'s priority and order.
	pub(crate) fn with_policy(self, policy: Policy) -> Self {
		Self {
			priority: policy.priority,
			order: policy.order,
			..self
		}
	}

	/// This range's priority and order.
	pub(crate) fn policy(&self) -> Policy {
		Policy {
			priority: self.priority,
			order: self.order,
		}
	}

	/// This live range as a SUBSCRIBE_UPDATE retunes it in place to read as `other`, whatever
	/// its policy and live join's max age, or `None` when it has to be placed afresh. A live
	/// join at the latest group alone stays there whatever its max age, so one that widens is
	/// replaced: its publisher never moves a start back for the groups it now reaches.
	fn retuned(&self, other: &Self) -> Option<Self> {
		let start = match (self.start, other.start) {
			(Some(Anchor::Live { latest: true, .. }), Some(Anchor::Live { latest: false, .. })) => return None,
			(Some(Anchor::Live { latest, .. }), Some(Anchor::Live { max, .. })) => Some(Anchor::Live { latest, max }),
			(Some(Anchor::Joined { at, .. }), next @ Some(Anchor::Joined { at: other, .. })) if at == other => next,
			(start, other) if start == other => start,
			_ => return None,
		};
		(self.end == other.end).then_some(Self { start, ..*other })
	}

	/// This range's live join max age, `None` for one that is not a live join.
	pub(crate) fn max(&self) -> Option<Option<std::time::Duration>> {
		match self.start {
			Some(Anchor::Live { max, .. } | Anchor::Joined { max, .. }) => Some(max),
			_ => None,
		}
	}

	/// Whether the range follows the live edge, starting at it or never ending, so its
	/// SUBSCRIBE_START always carries a Largest.
	pub(crate) fn follows_live(&self) -> bool {
		matches!(self.start, Some(Anchor::Live { .. })) || self.end.is_none()
	}

	/// The span an older wire's four fields name: `end_group` and `end_frame` inclusive, as
	/// they go out.
	#[cfg(test)]
	pub(crate) fn span(
		start_group: Option<u64>,
		start_frame: u64,
		end_group: Option<u64>,
		end_frame: Option<u64>,
	) -> Self {
		use crate::track::Position;
		Self {
			start: start_group.map(|group| {
				Anchor::Absolute(Position {
					group,
					frame: start_frame,
				})
			}),
			end: end_group.map(|group| {
				Anchor::Absolute(match end_frame {
					Some(frame) => Position {
						group,
						frame: frame + 1,
					},
					None => Position::group(group + 1),
				})
			}),
			..Self::OPEN
		}
	}
}

impl<'a> Message<'a> for Subscribe<'a> {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let id = r.varint()?;
		let broadcast = Path::decode(r, version)?;
		let identity = super::identity::decode_pin(r, version)?;
		let node = super::identity::decode_node(r, version)?;
		let track = Cow::Borrowed(r.str()?);

		// An older wire's one priority and order apply to its one range.
		let (priority, order, max_delay, ranges) = match version {
			Version::Lite01 | Version::Lite02 => {
				let priority = super::priority::from_wire(r.u8()?);
				let range = Range::OPEN.with_policy(Policy {
					priority,
					order: Order::Descending,
				});
				(priority, Order::Descending, None, vec![range])
			}
			// Each range carries its own priority and order.
			_ if version.has_ranges() => {
				let ranges = decode_ranges(r, version)?;
				let policy = Policy::top(ranges.iter().map(Range::policy));
				(policy.priority, policy.order, None, ranges)
			}
			_ => {
				let priority = super::priority::from_wire(r.u8()?);
				let order = decode_order(r, version)?;
				let max_delay = decode_max_delay(r, version)?;
				let ranges = decode_ranges(r, version)?;
				let ranges = stamped(ranges, Policy { priority, order });
				(priority, order, max_delay, ranges)
			}
		};
		let meta = decode_meta(r, version)?;
		let continues = decode_continues(r, version)?;
		Ok(Self {
			id,
			broadcast,
			identity,
			node,
			track,
			priority,
			max_delay,
			ranges,
			order,
			meta,
			continues,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		w.varint(self.id)?;
		self.broadcast.encode(w, version)?;
		super::identity::encode_pin(w, version, self.identity.as_ref())?;
		super::identity::encode_node(w, version, self.node)?;
		w.string(&self.track)?;

		match version {
			// No field carries a range: the publisher serves the live edge.
			Version::Lite01 | Version::Lite02 => w.u8(super::priority::to_wire(self.priority)),
			// Each range carries its own priority and order.
			_ if version.has_ranges() => encode_ranges(w, version, &self.ranges)?,
			_ => {
				w.u8(super::priority::to_wire(self.priority));
				encode_order(w, version, self.order)?;
				encode_max_delay(w, version, self.max_delay)?;
				encode_ranges(w, version, &self.ranges)?;
			}
		}
		encode_meta(w, version, self.meta)?;
		match self.continues {
			Some(continues) if version.has_tracks() => {
				w.varint(continues.id)?;
				w.varint(continues.from)
			}
			Some(_) => Err(EncodeError::Version),
			None => Ok(()),
		}
	}
}

/// Decode SUBSCRIBE's trailing continuation, present only when the message has more to read.
fn decode_continues(r: &mut Decoder<'_>, version: Version) -> Result<Option<Continues>, DecodeError> {
	if !version.has_tracks() || r.is_empty() {
		return Ok(None);
	}
	Ok(Some(Continues {
		id: r.varint()?,
		from: r.varint()?,
	}))
}

/// `ranges` at `policy`, the one an older wire carries for the whole subscription.
fn stamped(ranges: Vec<Range>, policy: Policy) -> Vec<Range> {
	ranges.into_iter().map(|range| range.with_policy(policy)).collect()
}

/// Decode SUBSCRIBE's trailing `Meta` byte, lite-07's only: 1 for headers alone, 0 for the
/// payload, anything else malformed. An earlier wire always asks for the payload.
fn decode_meta(r: &mut Decoder<'_>, version: Version) -> Result<bool, DecodeError> {
	if !version.has_meta() {
		return Ok(false);
	}
	match r.u8()? {
		0 => Ok(false),
		1 => Ok(true),
		_ => Err(DecodeError::InvalidValue),
	}
}

/// Encode the inverse of [`decode_meta`], failing for a metadata subscription on a wire
/// that cannot carry one.
fn encode_meta(w: &mut Encoder<'_>, version: Version, meta: bool) -> Result<(), EncodeError> {
	if version.has_meta() {
		w.u8(meta.into());
	} else if meta {
		return Err(EncodeError::Version);
	}
	Ok(())
}

/// What lite03-06 send for no `Subscriber Max Age` limit, which their bare milliseconds can't
/// say: the largest every implementation carries losslessly.
const MAX_SAFE_DELAY_MS: u64 = (1 << 53) - 1;

/// Decode the `Subscriber Max Age`, bare milliseconds before lite-07, where
/// [`MAX_SAFE_DELAY_MS`] or more says no limit. Lite-07 carries none: each live start has
/// its own.
fn decode_max_delay(r: &mut Decoder<'_>, version: Version) -> Result<Option<std::time::Duration>, DecodeError> {
	if version.has_ranges() {
		return Ok(None);
	}
	let millis = r.varint()?;
	Ok((millis < MAX_SAFE_DELAY_MS).then(|| std::time::Duration::from_millis(millis)))
}

/// Encode the inverse of [`decode_max_delay`]: no limit goes out as [`MAX_SAFE_DELAY_MS`].
fn encode_max_delay(
	w: &mut Encoder<'_>,
	version: Version,
	max_delay: Option<std::time::Duration>,
) -> Result<(), EncodeError> {
	if version.has_ranges() {
		return Ok(());
	}
	let millis = max_delay
		.map(|max| u64::try_from(max.as_millis()).map_err(|_| EncodeError::BoundsExceeded))
		.transpose()?;
	w.varint(millis.unwrap_or(MAX_SAFE_DELAY_MS))
}

/// Decode the ranges SUBSCRIBE and SUBSCRIBE_UPDATE carry after the max age.
///
/// Lite-07 carries a non-empty list. Older wires carry one span in `Group Start`,
/// `Group End`, and their frame bounds; see [`Range`].
fn decode_ranges(r: &mut Decoder<'_>, version: Version) -> Result<Vec<Range>, DecodeError> {
	if version.has_ranges() {
		let ranges = decode_range_list(r)?;
		// A subscription that asks for nothing has no use: refuse it rather than park it.
		if ranges.is_empty() {
			return Err(DecodeError::InvalidSubscribeLocation);
		}
		return Ok(ranges);
	}

	let start_group = decode_start_group(r, version)?;
	let end_group = r.varint_opt()?;
	let (start_frame, end_frame) = decode_frame_bounds(r, version, start_group, end_group)?;
	let start = canonical_start_group(version, start_group, start_frame).map(|group| {
		Anchor::Absolute(crate::track::Position {
			group,
			frame: start_frame,
		})
	});
	// The wire's end is inclusive, so the exclusive position is just past it. A varint is
	// below 2^62, so neither step overflows.
	let end = end_group.map(|group| {
		Anchor::Absolute(match end_frame {
			Some(frame) => crate::track::Position {
				group,
				frame: frame + 1,
			},
			None => crate::track::Position::group(group + 1),
		})
	});
	Ok(vec![Range {
		start,
		end,
		..Range::OPEN
	}])
}

/// Encode the inverse of [`decode_ranges`].
///
/// An older wire carries exactly one range, from an absolute position or none, up to an
/// absolute position or the live edge, so anything else is refused for the caller to
/// narrow first.
fn encode_ranges(w: &mut Encoder<'_>, version: Version, ranges: &[Range]) -> Result<(), EncodeError> {
	if version.has_ranges() {
		if ranges.is_empty() {
			return Err(EncodeError::InvalidState);
		}
		return encode_range_list(w, ranges);
	}

	let [range] = ranges else {
		return Err(EncodeError::Version);
	};
	let (start_group, start_frame) = match range.start {
		// A live join can't be carried, so it goes out as no start.
		None | Some(Anchor::Live { .. }) => (None, 0),
		Some(Anchor::Absolute(start)) => (Some(start.group), start.frame),
		Some(Anchor::Time(_) | Anchor::Joined { .. }) => return Err(EncodeError::Version),
	};
	let (end_group, end_frame) = match range.end {
		None => (None, None),
		// The wire's end is inclusive: the group before a head-of-group end, or the frame
		// before a mid-group one. Nothing comes before the very first position.
		Some(Anchor::Absolute(end)) => match end.frame.checked_sub(1) {
			Some(frame) => (Some(end.group), Some(frame)),
			None => (Some(end.group.checked_sub(1).ok_or(EncodeError::InvalidState)?), None),
		},
		Some(Anchor::Time(_)) => return Err(EncodeError::Version),
		Some(Anchor::Live { .. } | Anchor::Joined { .. }) => return Err(EncodeError::InvalidState),
	};
	encode_start_group(w, version, start_group)?;
	w.varint_opt(end_group)?;
	encode_frame_bounds(w, version, start_group, start_frame, end_group, end_frame)
}

/// Decode a lite-07 `Range Count` and its ranges, which may be none.
fn decode_range_list(r: &mut Decoder<'_>) -> Result<Vec<Range>, DecodeError> {
	let count = r.varint()?;
	// Not preallocated: each range costs at least two bytes of the bounded message, so a
	// count the bytes can't back runs out before it costs anything.
	let mut ranges = Vec::new();
	for _ in 0..count {
		let policy = decode_policy(r)?;
		let start = decode_anchor(r, false)?;
		let end = decode_anchor(r, true)?;
		ranges.push(
			Range {
				start,
				end,
				..Range::OPEN
			}
			.with_policy(policy),
		);
	}
	Ok(ranges)
}

/// Decode a lite-07 range's or retune's `Priority` then `Group Order`.
fn decode_policy(r: &mut Decoder<'_>) -> Result<Policy, DecodeError> {
	let priority = super::priority::from_wire(r.u8()?);
	let order = decode_order(r, Version::Lite07)?;
	Ok(Policy { priority, order })
}

/// Encode the inverse of [`decode_policy`].
fn encode_policy(w: &mut Encoder<'_>, policy: Policy) -> Result<(), EncodeError> {
	w.u8(super::priority::to_wire(policy.priority));
	encode_order(w, Version::Lite07, policy.order)
}

/// Encode the inverse of [`decode_range_list`].
fn encode_range_list(w: &mut Encoder<'_>, ranges: &[Range]) -> Result<(), EncodeError> {
	w.varint(ranges.len() as u64)?;
	for range in ranges {
		encode_policy(w, range.policy())?;
		for (anchor, end) in [(range.start, false), (range.end, true)] {
			let (kind, values) = wire_anchor(anchor, end)?;
			w.varint(kind)?;
			for value in values.iter().flatten() {
				w.varint(*value)?;
			}
		}
	}
	Ok(())
}

/// The bytes a lite-07 range takes on the wire, or `None` when it can't go out.
pub(super) fn range_size(range: &Range, form: Form) -> Option<usize> {
	let size = |value| varint::size(value, form).ok();
	let anchor = |anchor, end| -> Option<usize> {
		let (kind, values) = wire_anchor(anchor, end).ok()?;
		values
			.iter()
			.flatten()
			.try_fold(size(kind)?, |total, value| Some(total + size(*value)?))
	};
	// Its priority and order, a byte each.
	Some(2 + anchor(range.start, false)? + anchor(range.end, true)?)
}

/// Decode one lite-07 range end: its type, then the fields that type carries. Type 0 is no
/// anchor, a start the max age places and the live edge as an end. Type 1 is a presentation
/// time (containment lookup, inclusive as an end). Type 2 is a position (exact group match,
/// exclusive as an end), whose frame may be 0. Type 3, a live join's deprecated min age, read
/// only as whether it is zero, then its max age, each in milliseconds plus one with zero for no
/// limit, is a start only, so `end` refuses it.
/// So is type 4, a live join already placed: its group's start, a frame that may be 0, then
/// its max age as type 3 carries it.
fn decode_anchor(r: &mut Decoder<'_>, end: bool) -> Result<Option<Anchor>, DecodeError> {
	Ok(match r.varint()? {
		0 => None,
		1 => Some(Anchor::Time(r.varint()?)),
		2 => {
			let group = r.varint()?;
			let frame = r.varint()?;
			Some(Anchor::Absolute(crate::track::Position { group, frame }))
		}
		3 if !end => Some(Anchor::Live {
			latest: r.varint_opt()? == Some(0),
			max: r.varint_opt()?.map(std::time::Duration::from_millis),
		}),
		4 if !end => Some(Anchor::Joined {
			at: crate::track::Position {
				group: r.varint()?,
				frame: r.varint()?,
			},
			max: r.varint_opt()?.map(std::time::Duration::from_millis),
		}),
		_ => return Err(DecodeError::InvalidValue),
	})
}

/// The lite-07 type and values of a range's start or `end`, the inverse of [`decode_anchor`].
///
/// An absolute position always goes out as type 2 (its group's start then its frame, which
/// may be 0): a start from that exact group/frame, an exclusive end just before it. A time
/// anchor goes out as type 1 (containment lookup, inclusive as an end). A live join goes out
/// as its min age, zero at the latest group and none otherwise, then its max age, each in
/// milliseconds rounded up, plus one so zero says no limit, and one already placed as its
/// position then its max age, each only as a start.
fn wire_anchor(anchor: Option<Anchor>, end: bool) -> Result<(u64, [Option<u64>; 3]), EncodeError> {
	let millis = wire_millis;
	Ok(match anchor {
		None => (0, [None, None, None]),
		Some(Anchor::Time(time)) => (1, [Some(time), None, None]),
		Some(Anchor::Absolute(position)) => (2, [Some(position.group), Some(position.frame), None]),
		Some(Anchor::Live { .. } | Anchor::Joined { .. }) if end => return Err(EncodeError::InvalidState),
		Some(Anchor::Live { latest, max }) => (3, [Some(u64::from(latest)), Some(millis(max)), None]),
		Some(Anchor::Joined { at, max }) => (4, [Some(at.group), Some(at.frame), Some(millis(max))]),
	})
}

/// A lite-07 age limit in whole milliseconds, rounded up, plus one so zero says no limit.
fn wire_millis(limit: Option<std::time::Duration>) -> u64 {
	limit.map_or(0, |limit| crate::track::live_millis(limit).saturating_add(1))
}

/// Step over the retired `Ordered` byte on a version whose layout still has it.
///
/// The value is ignored: group order is fixed, so a peer that still sets it gets the
/// same newest-first delivery as one that doesn't.
pub(super) fn skip_group_order(r: &mut Decoder<'_>, version: Version) -> Result<(), DecodeError> {
	if version.has_group_order() {
		r.u8()?;
	}
	Ok(())
}

/// Write the retired `Ordered` byte as 0, keeping a deployed version's field offsets.
pub(super) fn pad_group_order(w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
	if version.has_group_order() {
		w.u8(0);
	}
	Ok(())
}

/// Decode the byte after the subscriber priority shared by SUBSCRIBE and SUBSCRIBE_UPDATE:
/// lite-07's `Group Order`, or the retired `Ordered` byte an older layout still carries.
pub(super) fn decode_order(r: &mut Decoder<'_>, version: Version) -> Result<Order, DecodeError> {
	if !version.has_order() {
		skip_group_order(r, version)?;
		return Ok(Order::Descending);
	}
	match r.u8()? {
		0 => Ok(Order::Descending),
		1 => Ok(Order::Ascending),
		_ => Err(DecodeError::InvalidValue),
	}
}

/// Encode the inverse of [`decode_order`]. A wire without `Group Order` serves newest
/// first, so an ascending subscription over it falls back to descending.
pub(super) fn encode_order(w: &mut Encoder<'_>, version: Version, order: Order) -> Result<(), EncodeError> {
	if !version.has_order() {
		return pad_group_order(w, version);
	}
	w.u8(match order {
		Order::Descending => 0,
		Order::Ascending => 1,
	});
	Ok(())
}

/// Decode the `Group Start` field shared by SUBSCRIBE and SUBSCRIBE_UPDATE.
///
/// Lite-06 carries the raw floor, so every value names a concrete group and 0 decodes as
/// `Some(0)`. Pre-06 wires encode the key + 1, with 0 meaning the latest group
/// (`None`). Callers canonicalize with [`canonical_start_group`] once the frame bounds
/// are known.
fn decode_start_group(r: &mut Decoder<'_>, version: Version) -> Result<Option<u64>, DecodeError> {
	if version.resolves_start() {
		return Ok(Some(r.varint()?));
	}
	r.varint_opt()
}

/// Canonicalize a decoded floor: a lite-06 `Group Start` of 0 with no frame offset is the
/// same absence of a constraint as no floor at all, so it decodes as `None`. Group 0 stays
/// named only when a `Frame Start` actually qualifies it (a subscription can resume
/// partway through group 0, e.g. a catalog that never leaves it).
fn canonical_start_group(version: Version, start_group: Option<u64>, start_frame: u64) -> Option<u64> {
	match (start_group, start_frame) {
		(Some(0), 0) if version.resolves_start() => None,
		(start_group, _) => start_group,
	}
}

/// Encode the `Group Start` field shared by SUBSCRIBE and SUBSCRIBE_UPDATE.
///
/// The inverse of [`decode_start_group`]. Lite-06 writes the raw floor, so `None` and
/// `Some(0)` are the same group 0. A pre-06 wire encodes the key + 1: `None` is 0
/// (the latest group, where the publisher starts) and `Some(0)` is 1, replay from the
/// beginning.
fn encode_start_group(w: &mut Encoder<'_>, version: Version, start_group: Option<u64>) -> Result<(), EncodeError> {
	if version.resolves_start() {
		return w.varint(start_group.unwrap_or(0));
	}
	w.varint_opt(start_group)
}

/// Decode the trailing `Frame Start` / `Frame End` pair shared by SUBSCRIBE,
/// SUBSCRIBE_UPDATE, and FETCH.
///
/// Older versions carry no such fields, so they decode as the whole group. A frame bound
/// without the group bound it qualifies is a protocol violation: frames are numbered per
/// group, so there is nothing to count from.
fn decode_frame_bounds(
	r: &mut Decoder<'_>,
	version: Version,
	start_group: Option<u64>,
	end_group: Option<u64>,
) -> Result<(u64, Option<u64>), DecodeError> {
	if !version.has_frame_bounds() {
		return Ok((0, None));
	}

	let start_frame = r.varint()?;
	let end_frame = r.varint_opt()?;

	if (start_frame != 0 && start_group.is_none()) || (end_frame.is_some() && end_group.is_none()) {
		return Err(DecodeError::InvalidSubscribeLocation);
	}

	Ok((start_frame, end_frame))
}

/// Encode the trailing `Frame Start` / `Frame End` pair, a no-op before lite-06.
fn encode_frame_bounds(
	w: &mut Encoder<'_>,
	version: Version,
	start_group: Option<u64>,
	start_frame: u64,
	end_group: Option<u64>,
	end_frame: Option<u64>,
) -> Result<(), EncodeError> {
	if (start_frame != 0 && start_group.is_none()) || (end_frame.is_some() && end_group.is_none()) {
		return Err(EncodeError::InvalidState);
	}

	if !version.has_frame_bounds() {
		// Nothing carries the bounds, so silently widening to the whole group would
		// deliver frames the caller excluded. Refuse instead.
		if start_frame != 0 || end_frame.is_some() {
			return Err(EncodeError::Version);
		}
		return Ok(());
	}

	w.varint(start_frame)?;
	w.varint_opt(end_frame)
}

/// Publisher's acknowledgement on the Subscribe Stream for drafts 01-04.
///
/// Lite05+ replaced this with implicit acceptance plus
/// [`SubscribeStart`]/[`SubscribeEnd`]; the immutable timescale/cache moved
/// to [`super::TrackInfo`].
#[derive(Clone, Debug)]
pub struct SubscribeOk {
	pub priority: i8,
	pub max_delay: std::time::Duration,
	pub start_group: Option<u64>,
	pub end_group: Option<u64>,
}

impl<'a> Message<'a> for SubscribeOk {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match version {
			Version::Lite01 => {
				w.u8(super::priority::to_wire(self.priority));
			}
			Version::Lite02 => {}
			// Lite05+ never sends SUBSCRIBE_OK, but keep the field layout matching
			// Lite03/04 so a stray future use stays well-formed.
			_ => {
				w.u8(super::priority::to_wire(self.priority));
				pad_group_order(w, version)?;
				w.varint(u64::try_from(self.max_delay.as_millis()).map_err(|_| EncodeError::BoundsExceeded)?)?;
				w.varint_opt(self.start_group)?;
				w.varint_opt(self.end_group)?;
			}
		}

		Ok(())
	}

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		match version {
			Version::Lite01 => Ok(Self {
				priority: super::priority::from_wire(r.u8()?),
				max_delay: std::time::Duration::ZERO,
				start_group: None,
				end_group: None,
			}),
			Version::Lite02 => Ok(Self {
				priority: 0,
				max_delay: std::time::Duration::ZERO,
				start_group: None,
				end_group: None,
			}),
			_ => {
				let priority = super::priority::from_wire(r.u8()?);
				skip_group_order(r, version)?;
				let max_delay = std::time::Duration::from_millis(r.varint()?);
				let start_group = r.varint_opt()?;
				let end_group = r.varint_opt()?;

				Ok(Self {
					priority,
					max_delay,
					start_group,
					end_group,
				})
			}
		}
	}
}

/// SUBSCRIBE_START: where a range's delivery starts, once the publisher resolves it, and on
/// lite-07 what it knows of the track's largest position. Lite-07 answers each range on its
/// own, the SUBSCRIBE's and every one an update adds; before it the one start answers the
/// SUBSCRIBE's span, as the first message. A start above the requested one implicitly
/// drops the groups below it.
///
/// There is no start *frame*: a partial group is only served to a subscriber that asked
/// for one, so a range begins at its requested frame when it starts at its requested
/// group, and at frame 0 of a later one otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscribeStart {
	/// The range's Range ID. Before lite-07 always 0, the one range.
	pub id: u64,
	/// The group its delivery starts at, `None` for a range with no group there. Before
	/// lite-07 always `Some`, the wire's `Group`.
	pub start: Option<u64>,
	/// What the publisher knows of the track's largest position. Lite-07 only; not on the
	/// wire before, where it decodes as [`Edge::Unknown`].
	pub largest: Edge,
}

/// What a SUBSCRIBE_START says of the publisher's largest position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
	/// Not known, as when a relay answers a bounded range from its cache.
	Unknown,
	/// The track has no group yet.
	Empty,
	/// The publisher's largest position.
	Largest(Largest),
}

/// The publisher's largest position, as SUBSCRIBE_START reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Largest {
	/// The newest group and its last frame so far.
	pub position: crate::track::Position,
	/// The group ended at that frame, so no frame follows it: a reader knows at once that it
	/// isn't the live one.
	pub ended: bool,
}

impl<'a> Message<'a> for SubscribeStart {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_track_stream() {
			return Err(DecodeError::Version);
		}
		if !version.has_ranges() {
			return Ok(Self {
				id: 0,
				start: Some(r.varint()?),
				largest: Edge::Unknown,
			});
		}
		let id = r.varint()?;
		let start = r.varint_opt()?;
		let largest = match r.u8()? {
			0 => Edge::Unknown,
			1 => Edge::Empty,
			2 => Edge::Largest(Largest {
				position: crate::track::Position {
					group: r.varint()?,
					frame: r.varint()?,
				},
				ended: match r.u8()? {
					0 => false,
					1 => true,
					_ => return Err(DecodeError::InvalidValue),
				},
			}),
			_ => return Err(DecodeError::InvalidValue),
		};
		Ok(Self { id, start, largest })
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_track_stream() {
			return Err(EncodeError::Version);
		}
		if !version.has_ranges() {
			let (0, Some(group), Edge::Unknown) = (self.id, self.start, self.largest) else {
				return Err(EncodeError::InvalidState);
			};
			return w.varint(group);
		}
		w.varint(self.id)?;
		w.varint_opt(self.start)?;
		match self.largest {
			Edge::Unknown => w.u8(0),
			Edge::Empty => w.u8(1),
			Edge::Largest(largest) => {
				w.u8(2);
				w.varint(largest.position.group)?;
				w.varint(largest.position.frame)?;
				w.u8(largest.ended.into());
			}
		}
		Ok(())
	}
}

/// SUBSCRIBE_END: the exclusive end of a Lite05+ subscription's track.
///
/// No group at or after `group` will be produced. Before lite-07 the publisher FINs the
/// Subscribe Stream after it; lite-07 leaves the stream open for updates, so the
/// subscriber FINs once it wants nothing more. `0` means the track ended
/// before producing any groups.
#[derive(Clone, Debug)]
pub struct SubscribeEnd {
	pub group: u64,
}

impl<'a> Message<'a> for SubscribeEnd {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_track_stream() {
			return Err(DecodeError::Version);
		}
		let group = r.varint()?;
		Ok(Self { group })
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_track_stream() {
			return Err(EncodeError::Version);
		}
		w.varint(self.group)?;
		Ok(())
	}
}

/// Sent by the subscriber to update subscription parameters.
///
/// `R` is how the ranges travel: a [`RangeEdit`] on the wire, and every live range with its
/// Range ID once [`LiveRanges`] resolves the edit, which is what a publisher applies.
///
/// Lite03+ only.
#[derive(Clone, Debug)]
pub struct SubscribeUpdate<R = RangeEdit> {
	/// A join requesting this group or later, judged against the local refresh ratio.
	pub wanted_group: Option<u64>,
	pub priority: i8,
	/// See [`Subscribe::max_delay`].
	pub max_delay: Option<std::time::Duration>,
	/// The change to the ranges; see [`Subscribe::ranges`].
	pub ranges: R,
	/// See [`Subscribe::order`].
	pub order: Order,
}

impl<R> SubscribeUpdate<R> {
	/// The same update with its ranges as `ranges`.
	pub(crate) fn with_ranges<T>(self, ranges: T) -> SubscribeUpdate<T> {
		SubscribeUpdate {
			wanted_group: self.wanted_group,
			priority: self.priority,
			max_delay: self.max_delay,
			ranges,
			order: self.order,
		}
	}
}

impl<'a> Message<'a> for SubscribeUpdate {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		match version {
			Version::Lite01 | Version::Lite02 => {
				return Err(DecodeError::Version);
			}
			_ => {}
		}

		// Lite-07 carries a priority and order per range, which the publisher reads off the
		// live ranges once it applies the edit.
		let (priority, order) = match version.has_ranges() {
			true => (0, Order::Descending),
			false => (super::priority::from_wire(r.u8()?), decode_order(r, version)?),
		};
		let max_delay = decode_max_delay(r, version)?;
		let ranges = match version.has_ranges() {
			true => {
				// Not preallocated, like the ranges: each id costs a byte of the bounded message.
				let mut remove = Vec::new();
				for _ in 0..r.varint()? {
					remove.push(r.varint()?);
				}
				let add = decode_range_list(r)?;
				let mut retune = Vec::new();
				for _ in 0..r.varint()? {
					let id = r.varint()?;
					let policy = decode_policy(r)?;
					let max = r.varint_opt()?.map(std::time::Duration::from_millis);
					retune.push((id, Retune { policy, max }));
				}
				RangeEdit::Edit { remove, add, retune }
			}
			false => RangeEdit::Replace(stamped(decode_ranges(r, version)?, Policy { priority, order })),
		};

		let wanted_group = match version.has_refresh() {
			true => r.varint()?.checked_sub(1),
			false => None,
		};

		Ok(Self {
			wanted_group,
			priority,
			max_delay,
			ranges,
			order,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match version {
			Version::Lite01 | Version::Lite02 => {
				return Err(EncodeError::Version);
			}
			_ => {}
		}

		if !version.has_ranges() {
			w.u8(super::priority::to_wire(self.priority));
			encode_order(w, version, self.order)?;
		}
		encode_max_delay(w, version, self.max_delay)?;
		match (&self.ranges, version.has_ranges()) {
			(RangeEdit::Edit { remove, add, retune }, true) => {
				w.varint(remove.len() as u64)?;
				for id in remove {
					w.varint(*id)?;
				}
				encode_range_list(w, add)?;
				w.varint(retune.len() as u64)?;
				for (id, retune) in retune {
					w.varint(*id)?;
					encode_policy(w, retune.policy)?;
					w.varint_opt(retune.max.map(crate::track::live_millis))?;
				}
			}
			(RangeEdit::Replace(ranges), false) => encode_ranges(w, version, ranges)?,
			_ => return Err(EncodeError::Version),
		}

		if version.has_refresh() {
			w.varint_opt(self.wanted_group)?;
		}
		Ok(())
	}
}

/// The ranges a SUBSCRIBE_UPDATE carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeEdit {
	/// Before lite-07: the whole list, replacing the live one.
	Replace(Vec<Range>),
	/// Lite-07: retire the ranges with these Range IDs, then add these, each taking the next
	/// Range ID, then give each live range named in `retune` that priority and order, and a
	/// live join that max age, in place, keeping where it was placed.
	Edit {
		remove: Vec<u64>,
		add: Vec<Range>,
		retune: Vec<(u64, Retune)>,
	},
}

/// A subscription's live ranges by Range ID, which both ends of a Subscribe Stream keep: the
/// subscriber to write each update as an edit, the publisher to resolve one.
///
/// The SUBSCRIBE's ranges take Range IDs from 0 in order, and each range an update adds
/// takes the next. Before lite-07 an update replaces the list, numbered afresh.
#[derive(Clone, Debug)]
pub(crate) struct LiveRanges {
	version: Version,
	next: u64,
	live: crate::util::ById<Range>,
	/// The live ranges counted by policy, highest first, so [`Self::top`] costs no walk.
	policies: std::collections::BTreeMap<(std::cmp::Reverse<i8>, std::cmp::Reverse<Order>), usize>,
	/// The bytes the live ranges take on the wire, held to what one SUBSCRIBE carries.
	size: usize,
}

/// A received update's ranges, resolved against the live ones by Range ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Applied {
	/// Lite-07: the Range IDs retired, then each range added with its Range ID, then each
	/// live join retuned as it now reads, so applying it costs the ranges it names.
	Edit {
		retired: Vec<u64>,
		added: Vec<(u64, Range)>,
		retuned: Vec<(u64, Range)>,
	},
	/// Before lite-07: every live range, numbered afresh.
	Replace(Vec<(u64, Range)>),
}

impl Applied {
	/// This followed by `later`, as one: a range `later` retires that this added never was.
	/// Holds no more than the ranges live before this and after `later`.
	pub fn then(self, later: Self) -> Self {
		match (self, later) {
			(
				Self::Edit {
					mut retired,
					mut added,
					mut retuned,
				},
				Self::Edit {
					retired: gone,
					added: came,
					retuned: tuned,
				},
			) => {
				// `added` is in Range ID order, as each edit adds past every earlier ID, so a
				// Range ID is found in it by search, and a list `later` names nothing of is left
				// alone, so a small fold never walks all this edit added.
				let find = |added: &[(u64, Range)], id: u64| added.binary_search_by_key(&id, |(id, _)| *id);
				if !gone.is_empty() {
					let gone: std::collections::BTreeSet<u64> = gone.into_iter().collect();
					// Each Range ID is added once, so one this added and `later` retired was never live.
					let fresh: std::collections::BTreeSet<u64> =
						gone.iter().copied().filter(|id| find(&added, *id).is_ok()).collect();
					if !fresh.is_empty() {
						added.retain(|(id, _)| !fresh.contains(id));
					}
					retuned.retain(|(id, _)| !gone.contains(id));
					retired.extend(gone.difference(&fresh));
				}
				// A later retune of a range this added is that range added as it now reads, and
				// one of a range this retuned replaces that retune. Neither edit names a Range ID
				// twice (`LiveRanges::apply` refuses it, and a fold keeps it so).
				let mut moved = Vec::new();
				for (id, range) in tuned {
					match find(&added, id) {
						Ok(index) => added[index].1 = range,
						Err(_) => moved.push((id, range)),
					}
				}
				if !moved.is_empty() {
					let ids: std::collections::HashSet<u64> = moved.iter().map(|(id, _)| *id).collect();
					retuned.retain(|(id, _)| !ids.contains(id));
					retuned.extend(moved);
				}
				added.extend(came);
				Self::Edit {
					retired,
					added,
					retuned,
				}
			}
			(_, later) => later,
		}
	}
}

impl LiveRanges {
	/// The ranges a SUBSCRIBE carried.
	pub fn new(version: Version, ranges: &[Range]) -> Self {
		let mut live = Self {
			version,
			next: 0,
			live: Default::default(),
			policies: Default::default(),
			size: 0,
		};
		live.add(ranges.iter().copied());
		live
	}

	/// The version the ranges are asked on.
	pub fn version(&self) -> Version {
		self.version
	}

	fn add(&mut self, ranges: impl IntoIterator<Item = Range>) {
		let form: Form = self.version.into();
		for range in ranges {
			// One past the varint's reach can't come off the wire, and is refused below.
			self.size = self.size.saturating_add(range_size(&range, form).unwrap_or(usize::MAX));
			self.count(&range);
			self.live.insert(self.next, range);
			self.next += 1;
		}
	}

	/// Put `range` back live under the Range ID `id` it already had.
	fn insert(&mut self, id: u64, range: Range) {
		self.size = self
			.size
			.saturating_add(range_size(&range, self.version.into()).unwrap_or(usize::MAX));
		self.count(&range);
		if let Some(replaced) = self.live.insert(id, range) {
			self.uncount(&replaced);
		}
	}

	fn remove(&mut self, id: u64) -> Option<Range> {
		let range = self.live.remove(&id)?;
		self.size = self
			.size
			.saturating_sub(range_size(&range, self.version.into()).unwrap_or(usize::MAX));
		self.uncount(&range);
		Some(range)
	}

	fn count(&mut self, range: &Range) {
		*self.policies.entry(range.policy().rank()).or_default() += 1;
	}

	fn uncount(&mut self, range: &Range) {
		let rank = range.policy().rank();
		if let std::collections::btree_map::Entry::Occupied(mut held) = self.policies.entry(rank) {
			*held.get_mut() -= 1;
			if *held.get() == 0 {
				held.remove();
			}
		}
	}

	/// What the live ranges ask as a whole; see [`Policy::top`].
	pub fn top(&self) -> Policy {
		self.policies
			.first_key_value()
			.map_or_else(Policy::default, |((priority, order), _)| Policy {
				priority: priority.0,
				order: order.0,
			})
	}

	/// How many ranges are live beyond the first, which `session::Limits::ranges` bounds.
	pub fn extra(&self) -> usize {
		self.live.len().saturating_sub(1)
	}

	/// The Range ID the next range added takes.
	pub fn next(&self) -> u64 {
		self.next
	}

	/// The bytes the live ranges take on the wire.
	#[cfg(test)]
	pub fn size(&self) -> usize {
		self.size
	}

	/// Every live range with its Range ID, in Range ID order.
	#[cfg(test)]
	pub fn numbered(&self) -> Vec<(u64, Range)> {
		self.iter().map(|(id, range)| (id, *range)).collect()
	}

	/// Every live range with its Range ID, in Range ID order.
	pub fn iter(&self) -> impl Iterator<Item = (u64, &Range)> {
		self.live.iter().map(|(id, range)| (*id, range))
	}

	/// Whether the publisher reports where each range starts, which lite-07 does by Range
	/// ID. Before it, a start describes the SUBSCRIBE's one range alone.
	pub fn reports_starts(&self) -> bool {
		self.version.has_ranges()
	}

	/// The live range with Range ID `id`.
	pub fn get(&self, id: u64) -> Option<&Range> {
		self.live.get(&id)
	}

	/// Whether `id` was ever assigned.
	pub fn assigned(&self, id: u64) -> bool {
		id < self.next
	}

	/// Resolve a received edit by Range ID, costing the ranges it names.
	pub fn apply(&mut self, edit: RangeEdit) -> Result<Applied, DecodeError> {
		let applied = match edit {
			RangeEdit::Replace(ranges) if !self.version.has_ranges() => {
				*self = Self::new(self.version, &ranges);
				Applied::Replace(self.iter().map(|(id, range)| (id, *range)).collect())
			}
			RangeEdit::Edit { remove, add, retune } if self.version.has_ranges() => {
				for id in &remove {
					// An id never assigned, or already retired (including earlier in this list).
					self.remove(*id).ok_or(DecodeError::InvalidValue)?;
				}
				// Retuned before the adds, so a retune names a range live before this edit.
				let capacity = retune.len().min(self.live.len());
				let mut retuned: Vec<(u64, Range)> = Vec::with_capacity(capacity);
				// Hashed, so a full message of retunes costs each one once, not one per earlier one.
				let mut seen = std::collections::HashSet::with_capacity(capacity);
				for (id, retune) in retune {
					// Each range once: one retuned twice in an edit says nothing a single one doesn't.
					if !seen.insert(id) {
						return Err(DecodeError::InvalidValue);
					}
					let mut range = self.remove(id).ok_or(DecodeError::InvalidValue)?;
					match &mut range.start {
						Some(Anchor::Live { max: live, .. } | Anchor::Joined { max: live, .. }) => *live = retune.max,
						// Only a live join has a max age to change.
						_ if retune.max.is_some() => return Err(DecodeError::InvalidValue),
						_ => {}
					}
					range = range.with_policy(retune.policy);
					self.insert(id, range);
					retuned.push((id, range));
				}
				let added = (self.next..).zip(add.iter().copied()).collect();
				self.add(add);
				Applied::Edit {
					retired: remove,
					added,
					retuned,
				}
			}
			_ => return Err(DecodeError::Version),
		};
		// Asking for nothing is refused like a SUBSCRIBE that does, and a set no SUBSCRIBE
		// could carry like one too large to send.
		if self.live.len() == 0 {
			return Err(DecodeError::InvalidSubscribeLocation);
		}
		if self.size > super::message::MAX_MESSAGE_SIZE {
			return Err(DecodeError::TooMany);
		}
		Ok(applied)
	}

	/// The edit that keeps the live ranges as they are.
	pub fn unchanged(&self) -> RangeEdit {
		match self.version.has_ranges() {
			true => RangeEdit::Edit {
				remove: Vec::new(),
				add: Vec::new(),
				retune: Vec::new(),
			},
			false => RangeEdit::Replace(self.live.values().copied().collect()),
		}
	}

	/// The edit that turns the live ranges into `ranges`, which become the live ones.
	///
	/// A range already live keeps its Range ID, so an update that changes one range sends
	/// only that one, and the publisher keeps where the rest resolved.
	#[cfg(test)]
	pub fn edit(&mut self, ranges: &[Range]) -> Result<RangeEdit, EncodeError> {
		let keyed: Vec<_> = ranges.iter().map(|range| ((), *range)).collect();
		self.edit_keyed(&keyed, |_| ()).map(|(edit, _)| edit)
	}

	/// [`Self::edit`] for ranges asked for by different owners: a live range keeps its Range
	/// ID only for a wanted range of the same key, `key_of` giving each live one's. A live join
	/// wanted under another max age alone, with the same key, is retuned in place rather than
	/// placed afresh. Returns the edit and the Range ID each range it adds takes, with that
	/// range's key.
	pub fn edit_keyed<K: Copy + Eq + std::hash::Hash>(
		&mut self,
		ranges: &[(K, Range)],
		key_of: impl Fn(u64) -> K,
	) -> Result<(RangeEdit, Vec<(u64, K)>), EncodeError> {
		if ranges.is_empty() {
			return Err(EncodeError::InvalidState);
		}
		if !self.version.has_ranges() {
			// Replaced ranges take fresh Range IDs, so nothing said of the old ones applies.
			let ranges: Vec<Range> = ranges.iter().map(|(_, range)| *range).collect();
			if !self.live.values().eq(&ranges) {
				self.live = Default::default();
				self.policies.clear();
				self.size = 0;
				self.add(ranges.iter().copied());
			}
			return Ok((RangeEdit::Replace(ranges), Vec::new()));
		}
		// Each live range keeps at most one wanted copy, so duplicates edit like any other. One
		// that narrowed to the latest group alone already serves what a join there asks.
		let mut wanted = std::collections::HashMap::<(K, Range), usize>::new();
		for wanted_range in ranges {
			*wanted.entry(*wanted_range).or_default() += 1;
		}
		let asks = |range: &Range| match range.start {
			Some(Anchor::Live { max, .. }) => Range {
				start: Some(Anchor::live(max)),
				..*range
			},
			_ => *range,
		};
		let mut remove = Vec::new();
		for (&id, range) in self.live.iter() {
			match wanted.get_mut(&(key_of(id), asks(range))) {
				Some(count) if *count > 0 => *count -= 1,
				_ => remove.push(id),
			}
		}
		// In the order asked for, so the publisher numbers them the way this side does.
		let mut added: Vec<(K, Range)> = ranges
			.iter()
			.filter(|wanted_range| {
				let count = wanted.get_mut(*wanted_range).expect("counted above");
				let keep = *count > 0;
				*count = count.saturating_sub(1);
				keep
			})
			.copied()
			.collect();
		// A range wanted again under another priority or order, or a live join under another
		// max age, its placement kept.
		let mut retune = Vec::new();
		remove.retain(|&id| {
			let key = key_of(id);
			let live = self.live[&id];
			let found = (added.iter().enumerate()).find_map(|(index, (wanted_key, range))| {
				let range = live.retuned(range).filter(|_| *wanted_key == key)?;
				Some((index, range))
			});
			let Some((index, range)) = found else {
				return true;
			};
			added.remove(index);
			let max = range.max().flatten();
			retune.push((
				id,
				range,
				Retune {
					policy: range.policy(),
					max,
				},
			));
			false
		});
		let add: Vec<Range> = added.iter().map(|(_, range)| *range).collect();
		// Checked before anything changes, so a refused edit leaves the ranges as last sent.
		let form = self.version.into();
		let size = |range: &Range| range_size(range, form).unwrap_or(usize::MAX);
		let removed = (remove.iter().chain(retune.iter().map(|(id, _, _)| id)))
			.map(|id| size(&self.live[id]))
			.fold(0, usize::saturating_add);
		let size = (add.iter().chain(retune.iter().map(|(_, range, _)| range)))
			.map(size)
			.fold(self.size.saturating_sub(removed), usize::saturating_add);
		if size > super::message::MAX_MESSAGE_SIZE {
			return Err(EncodeError::TooLarge);
		}
		for &id in &remove {
			self.remove(id);
		}
		for &(id, range, _) in &retune {
			self.remove(id);
			self.insert(id, range);
		}
		let ids = (self.next..).zip(added.into_iter().map(|(key, _)| key)).collect();
		self.add(add.iter().copied());
		let retune = retune.into_iter().map(|(id, _, max)| (id, max)).collect();
		Ok((RangeEdit::Edit { remove, add, retune }, ids))
	}
}

/// Names groups this subscription will not deliver.
///
/// On lite-07 it is the subscription's alone: aborted or reset, evicted or expired with no copy
/// left, or stale under no finite `Max Age`. It says nothing of whether the groups exist, so a
/// subscriber still wanting one asks for it on a request of its own. Before lite-07 it carries
/// an application error code, which says nothing of why, so every such drop reads as stale.
/// [`SubscribeSkip`] and [`SubscribeOld`] name the other verdicts on lite-07.
///
/// Lite03+; publishers send it on Lite05 and later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscribeDrop {
	/// The dropped group keys.
	pub groups: std::ops::Range<u64>,
}

/// Lite-07: names starts the original publisher declared will never hold a group: final, and
/// it ends no reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscribeSkip {
	/// The skipped group keys.
	pub groups: std::ops::Range<u64>,
}

/// Lite-07: names groups judged stale under a finite `Max Age`: a reader no wider settles on
/// them, and a wider one asks for them on a request of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscribeOld {
	/// The stale group keys.
	pub groups: std::ops::Range<u64>,
	/// The budget the groups were judged stale under, in whole milliseconds on the wire.
	pub max_age: std::time::Duration,
}

#[cfg(feature = "async")]
impl SubscribeResponse {
	/// The message naming `groups` given up as `hole`. Lite-07 skips what was never produced,
	/// names a stale verdict under the finite budget it was judged under, and an `OLD` with no
	/// verdict of its own, such as one whose upstream stream was reset as old, under `asked`, the
	/// narrowest finite `Max Age` of the subscription's live joins (or the hop's cache ceiling). Any other, including one stale
	/// under no finite budget or every one when no live join asked a finite `Max Age`, is the
	/// subscription's own drop. Earlier versions name every one in a drop.
	pub(crate) fn given_up(
		groups: std::ops::Range<u64>,
		hole: &crate::track::Hole,
		asked: Option<std::time::Duration>,
		version: Version,
	) -> Self {
		use crate::track::Hole;
		if !version.has_skip() {
			return Self::Drop(SubscribeDrop { groups });
		}
		let max_age = match hole {
			Hole::Skip => return Self::Skip(SubscribeSkip { groups }),
			Hole::Drop => None,
			// Only the publisher's own max age can expire a group no live join bounds.
			Hole::Old { .. } => asked.and_then(|asked| match hole.stale_budget() {
				Some(budget) => crate::track::max_of(budget),
				None => Some(asked),
			}),
		};
		match max_age {
			Some(max_age) => Self::Old(SubscribeOld { groups, max_age }),
			None => Self::Drop(SubscribeDrop { groups }),
		}
	}
}

/// A SUBSCRIBE_DROP range: `Group Start` and an exclusive `Group End` past
/// it on lite-07, an inclusive `Group End` before. Either way it ends by the reserved key
/// `u64::MAX`, so it never names that group.
fn decode_groups(r: &mut Decoder<'_>, version: Version) -> Result<std::ops::Range<u64>, DecodeError> {
	let start = r.varint()?;
	let end = match version.has_group_span() {
		true => Some(r.varint()?).filter(|end| *end > start),
		false => r.varint()?.checked_add(1).filter(|end| *end >= start),
	};
	Ok(start..end.ok_or(DecodeError::InvalidValue)?)
}

fn encode_groups(w: &mut Encoder<'_>, groups: &std::ops::Range<u64>, version: Version) -> Result<(), EncodeError> {
	if groups.start > groups.end {
		return Err(EncodeError::InvalidState);
	}
	w.varint(groups.start)?;
	match version.has_group_span() {
		// A span names at least one key.
		true if groups.is_empty() => Err(EncodeError::InvalidState),
		true => w.varint(groups.end),
		// An empty range at 0 has no inclusive end to spell.
		false => w.varint(groups.end.checked_sub(1).ok_or(EncodeError::InvalidState)?),
	}
}

impl<'a> Message<'a> for SubscribeDrop {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		match version {
			Version::Lite01 | Version::Lite02 => {
				return Err(DecodeError::Version);
			}
			_ => {}
		}

		let groups = decode_groups(r, version)?;
		// Before lite-07 an application error code follows, which says nothing of why.
		if !version.has_skip() {
			r.varint()?;
		}
		Ok(Self { groups })
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match version {
			Version::Lite01 | Version::Lite02 => {
				return Err(EncodeError::Version);
			}
			_ => {}
		}

		encode_groups(w, &self.groups, version)?;
		if !version.has_skip() {
			w.varint(0)?;
		}
		Ok(())
	}
}

impl<'a> Message<'a> for SubscribeSkip {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_skip() {
			return Err(DecodeError::Version);
		}
		Ok(Self {
			groups: decode_groups(r, version)?,
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_skip() {
			return Err(EncodeError::Version);
		}
		encode_groups(w, &self.groups, version)
	}
}

impl<'a> Message<'a> for SubscribeOld {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Subscribe);
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_skip() {
			return Err(DecodeError::Version);
		}
		let groups = decode_groups(r, version)?;
		let max_age = std::time::Duration::from_millis(r.varint()?);
		Ok(Self { groups, max_age })
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_skip() {
			return Err(EncodeError::Version);
		}
		encode_groups(w, &self.groups, version)?;
		// Rounded down, so a reader settles on it only when no wider than the verdict's budget.
		w.varint(u64::try_from(self.max_age.as_millis()).map_err(|_| EncodeError::BoundsExceeded)?)
	}
}

/// A response message on the subscribe stream, prefixed with a type discriminator
/// on Lite03+.
///
/// The discriminator is version-dependent:
/// - Lite03/04: `0x0` SUBSCRIBE_OK, `0x1` SUBSCRIBE_DROP.
/// - Lite05/06: `0x0` SUBSCRIBE_START, `0x1` SUBSCRIBE_END, `0x2` SUBSCRIBE_DROP
///   (SUBSCRIBE_OK was removed; acceptance is implicit).
/// - Lite07+: `0x1` SUBSCRIBE_END, `0x2` SUBSCRIBE_DROP, `0x3` SUBSCRIBE_SKIP, `0x4`
///   SUBSCRIBE_START (one per range), and `0x5` SUBSCRIBE_OLD.
/// - Over a Kixel link: also `0x6` SUBSCRIBE_PATH.
#[derive(Clone, Debug)]
pub enum SubscribeResponse {
	Ok(SubscribeOk),
	Start(SubscribeStart),
	End(SubscribeEnd),
	Drop(SubscribeDrop),
	Skip(SubscribeSkip),
	Old(SubscribeOld),
	Path(super::RelayPath),
}

/// Write a `type` varint followed by the size-prefixed message body.
fn encode_typed<'m, M: Message<'m>>(
	w: &mut Encoder<'_>,
	typ: u64,
	msg: &M,
	version: Version,
) -> Result<(), EncodeError> {
	w.varint(typ)?;
	msg.encode(w, version)
}

impl Encode<Version> for SubscribeResponse {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match version {
			Version::Lite01 | Version::Lite02 => match self {
				Self::Ok(ok) => ok.encode(w, version)?,
				_ => return Err(EncodeError::Version),
			},
			Version::Lite03 | Version::Lite04 => match self {
				Self::Ok(ok) => encode_typed(w, 0, ok, version)?,
				Self::Drop(drop) => encode_typed(w, 1, drop, version)?,
				_ => return Err(EncodeError::Version),
			},
			// Lite05+: SUBSCRIBE_OK is gone; START/END/DROP carry the resolved range. Lite-07
			// answers each range with its own START, under a type of its own.
			_ => match self {
				Self::Start(start) if version.has_ranges() => encode_typed(w, 4, start, version)?,
				Self::Start(start) => encode_typed(w, 0, start, version)?,
				Self::End(end) => encode_typed(w, 1, end, version)?,
				Self::Drop(drop) => encode_typed(w, 2, drop, version)?,
				Self::Skip(skip) if version.has_skip() => encode_typed(w, 3, skip, version)?,
				Self::Old(old) if version.has_skip() => encode_typed(w, 5, old, version)?,
				Self::Path(path) if version.is_link() => encode_typed(w, 6, path, version)?,
				Self::Ok(_) | Self::Skip(_) | Self::Old(_) | Self::Path(_) => return Err(EncodeError::Version),
			},
		}

		Ok(())
	}
}

impl<'a> Decode<'a, Version> for SubscribeResponse {
	fn decode(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		match version {
			Version::Lite01 | Version::Lite02 => Ok(Self::Ok(SubscribeOk::decode(buf, version)?)),
			Version::Lite03 | Version::Lite04 => {
				let typ = buf.varint()?;
				match typ {
					0 => Ok(Self::Ok(SubscribeOk::decode(buf, version)?)),
					1 => Ok(Self::Drop(SubscribeDrop::decode(buf, version)?)),
					_ => Err(DecodeError::InvalidMessage(typ)),
				}
			}
			_ => {
				let typ = buf.varint()?;
				match typ {
					0 if !version.has_ranges() => Ok(Self::Start(SubscribeStart::decode(buf, version)?)),
					1 => Ok(Self::End(SubscribeEnd::decode(buf, version)?)),
					2 => Ok(Self::Drop(SubscribeDrop::decode(buf, version)?)),
					3 if version.has_skip() => Ok(Self::Skip(SubscribeSkip::decode(buf, version)?)),
					4 if version.has_ranges() => Ok(Self::Start(SubscribeStart::decode(buf, version)?)),
					5 if version.has_skip() => Ok(Self::Old(SubscribeOld::decode(buf, version)?)),
					6 if version.is_link() => Ok(Self::Path(super::RelayPath::decode(buf, version)?)),
					_ => Err(DecodeError::InvalidMessage(typ)),
				}
			}
		}
	}
}

#[cfg(test)]
mod test;
