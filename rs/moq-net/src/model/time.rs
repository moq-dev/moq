//! Timestamps and timescales.
//!
//! The scale arithmetic is proved with Verus (`just rs verify`, through
//! `rs/moq-net/verify-verus/`): [`bounded`] and [`rescale`] are total, and [`rescale`] is
//! monotone across scales, so converting a track's timestamps never overflows and never
//! reorders two of them, though it may merge them. Contracts sit in
//! `#[cfg_attr(verus_keep_ghost, ..)]` and lemmas in a `verus!` block, so every other build
//! compiles no Verus crate.

use std::num::NonZero;
use std::time::Duration;

use crate::clock::Instant;
use crate::coding::varint::MAX_QUIC;
use kio::clock::Wall;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// A proof step: nothing outside Verus.
#[cfg(not(verus_keep_ghost))]
macro_rules! proof {
	($($proof:tt)*) => {};
}

/// The largest [`Timestamp`] value, `2^61 - 1`.
///
/// lite-05/06 zigzag a group's first timestamp from zero into a QUIC varint, which halves
/// its positive range. Bounding every timestamp here keeps each one encodable on every
/// version, including after a relay forwards it from lite-07 or moq-transport.
// A literal, since Verus does not evaluate the shift in a constant.
#[cfg_attr(verus_keep_ghost, verus_verify)]
const MAX_TIMESTAMP: u64 = 0x1fff_ffff_ffff_ffff;
#[cfg(not(verus_keep_ghost))]
const _: () = assert!(MAX_TIMESTAMP == (1 << 61) - 1);

/// `value`, or `None` past `max`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures
		r == (if value <= max { Some(value as u64) } else { None::<u64> }),
))]
const fn bounded(value: u128, max: u64) -> Option<u64> {
	if value <= max as u128 { Some(value as u64) } else { None }
}

/// `value` at `from` units per second re-expressed at `to`, rounded down, or `None` past
/// [`MAX_TIMESTAMP`]. Never overflows: the product of two `u64`s fits a `u128`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	requires
		from > 0,
	ensures
		r == spec_rescale(value, from, to),
))]
const fn rescale(value: u64, from: u64, to: u64) -> Option<u64> {
	proof! {
		assert(value as u128 * to as u128 <= u64::MAX as u128 * u64::MAX as u128) by (nonlinear_arith);
	}
	bounded(value as u128 * to as u128 / from as u128, MAX_TIMESTAMP)
}

#[cfg(verus_keep_ghost)]
verus! {

/// What [`rescale`] returns: `value * to / from` rounded down, when it is a timestamp.
spec fn spec_rescale(value: u64, from: u64, to: u64) -> Option<u64> {
	let scaled = (value * to) / (from as int);
	if scaled <= MAX_TIMESTAMP { Some(scaled as u64) } else { None }
}

/// Converting to one scale never reorders: a value no later than another, at any scales
/// (`a / sa <= b / sb`, cross-multiplied as `Timestamp`'s ordering compares them), is no
/// later once both are re-expressed at `to`.
proof fn lemma_rescale_monotone(a: u64, sa: u64, b: u64, sb: u64, to: u64)
	requires
		sa > 0,
		sb > 0,
		a * sb <= b * sa,
	ensures
		(a * to) / (sa as int) <= (b * to) / (sb as int),
{
	let q = (a * to) / (sa as int);
	let p = a * to;
	vstd::arithmetic::div_mod::lemma_fundamental_div_mod(p, sa as int);
	vstd::arithmetic::div_mod::lemma_mod_bound(p, sa as int);
	assert(q >= 0) by {
		vstd::arithmetic::div_mod::lemma_div_pos_is_pos(p, sa as int);
	}
	// q * sa <= a * to, so q * sa * sb <= a * sb * to <= b * sa * to, so q * sb <= b * to.
	assert(q * sa <= a * to);
	assert(q * sb * sa <= (b * to) * sa) by (nonlinear_arith)
		requires
			q * sa <= a * to,
			a * sb <= b * sa,
			sb > 0,
			to >= 0,
	;
	assert(q * sb <= b * to) by (nonlinear_arith)
		requires
			q * sb * sa <= (b * to) * sa,
			sa > 0,
	;
	vstd::arithmetic::div_mod::lemma_div_is_ordered(q * sb, b * to, sb as int);
	vstd::arithmetic::div_mod::lemma_div_by_multiple(q, sb as int);
}

/// So a timestamp past [`MAX_TIMESTAMP`] once converted bounds every later one out too,
/// and one in range bounds every earlier one in: conversion fails only at the top.
proof fn lemma_rescale_downward_closed(a: u64, b: u64, from: u64, to: u64)
	requires
		from > 0,
		a <= b,
		spec_rescale(b, from, to).is_some(),
	ensures
		spec_rescale(a, from, to).is_some(),
		spec_rescale(a, from, to).unwrap() <= spec_rescale(b, from, to).unwrap(),
{
	assert(a * from <= b * from) by (nonlinear_arith)
		requires
			a <= b,
	;
	lemma_rescale_monotone(a, from, b, from, to);
}

/// Converting to the scale a timestamp already has returns it unchanged.
proof fn lemma_rescale_identity(value: u64, scale: u64)
	requires
		scale > 0,
		value <= MAX_TIMESTAMP,
	ensures
		spec_rescale(value, scale, scale) == Some(value),
{
	vstd::arithmetic::div_mod::lemma_div_by_multiple(value as int, scale as int);
}

} // verus!

/// Returned when a [`Timestamp`] operation would exceed its range (`2^61 - 1`), a
/// [`Timescale`] would exceed the QUIC varint range (`2^62 - 1`), scale conversion or
/// arithmetic would overflow, arithmetic mixes timestamps with mismatched scales, or a
/// conversion needs the scale an unscaled [`Timestamp`] lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("time overflow")]
pub struct TimeOverflow;

/// Units per second used by a track for frame timestamps.
///
/// Newtype around [`NonZero<u64>`]. Zero is structurally impossible, so the
/// arithmetic on [`Timestamp`] can divide by `self.scale` without ever risking
/// a divide by zero. Use the named constants ([`Self::SECOND`], [`Self::MILLI`],
/// [`Self::MICRO`], [`Self::NANO`]) instead of writing raw integers at call sites;
/// for runtime values, use [`Self::new`] or [`TryFrom`], which return [`TimeOverflow`]
/// for `0` or for values past the QUIC varint range.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Timescale(NonZero<u64>);

impl Timescale {
	/// One unit per second (`1`).
	pub const SECOND: Self = match Self::new(1) {
		Ok(scale) => scale,
		Err(_) => unreachable!(),
	};
	/// 1,000 units per second (`1_000`).
	pub const MILLI: Self = match Self::new(1_000) {
		Ok(scale) => scale,
		Err(_) => unreachable!(),
	};
	/// 1,000,000 units per second (`1_000_000`). Widely used by container formats.
	pub const MICRO: Self = match Self::new(1_000_000) {
		Ok(scale) => scale,
		Err(_) => unreachable!(),
	};
	/// 1,000,000,000 units per second (`1_000_000_000`).
	pub const NANO: Self = match Self::new(1_000_000_000) {
		Ok(scale) => scale,
		Err(_) => unreachable!(),
	};

	/// Construct a timescale from a raw value (units per second).
	///
	/// Returns [`TimeOverflow`] if `units_per_second` is `0` (would divide by zero)
	/// or exceeds `2^62 - 1` (the QUIC varint range, matching [`Timestamp`] values).
	/// Every runtime constructor, including [`TryFrom`], goes through this check.
	pub const fn new(units_per_second: u64) -> Result<Self, TimeOverflow> {
		// Reject values that wouldn't fit in a QUIC varint, keeping the constraint
		// symmetric with Timestamp's raw value.
		if bounded(units_per_second as u128, MAX_QUIC).is_none() {
			return Err(TimeOverflow);
		}
		match NonZero::new(units_per_second) {
			Some(n) => Ok(Self(n)),
			None => Err(TimeOverflow),
		}
	}

	/// The raw units-per-second value (always non-zero).
	pub const fn as_u64(self) -> u64 {
		self.0.get()
	}
}

impl TryFrom<u64> for Timescale {
	type Error = TimeOverflow;

	fn try_from(units_per_second: u64) -> Result<Self, Self::Error> {
		Self::new(units_per_second)
	}
}

impl TryFrom<NonZero<u64>> for Timescale {
	type Error = TimeOverflow;

	/// Same bound as [`Self::new`]: non-zero is not enough, the value must also fit
	/// in a QUIC varint.
	fn try_from(units_per_second: NonZero<u64>) -> Result<Self, Self::Error> {
		Self::new(units_per_second.get())
	}
}

impl From<Timescale> for u64 {
	fn from(scale: Timescale) -> Self {
		scale.0.get()
	}
}

impl From<Timescale> for NonZero<u64> {
	fn from(scale: Timescale) -> Self {
		scale.0
	}
}

impl std::fmt::Debug for Timescale {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match *self {
			Self::SECOND => write!(f, "Timescale::SECOND"),
			Self::MILLI => write!(f, "Timescale::MILLI"),
			Self::MICRO => write!(f, "Timescale::MICRO"),
			Self::NANO => write!(f, "Timescale::NANO"),
			Self(n) => write!(f, "Timescale({n})"),
		}
	}
}

impl std::fmt::Display for Timescale {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

/// A timestamp in a track's timescale (units per second), or a scale-less track's group key.
///
/// All timestamps within a track are relative, so zero for one track is not zero for another.
/// A scaled value is at most `2^61 - 1`, the most every moq-lite version can encode as a
/// group's first frame, while an unscaled key spans every group key; the scale is carried alongside so frames from different
/// sources can be compared and converted without lossy detours through a single fixed scale.
///
/// A scale-less track has no time: each frame's timestamp is [`Self::unscaled`], whose value
/// is its group's key (`@moq/net`'s `Timestamp.unscaled` mirrors it, holding a key only through
/// `2^53 - 1`). Anything that needs a scale ([`Self::convert`], `as_secs`, `as_millis`,
/// and so on) is [`TimeOverflow`] on one, and it orders against no scaled timestamp.
///
/// # An instant, not a number
///
/// A `Timestamp` is a point in time (like [`std::time::Instant`]), not a scalar, so it has no
/// arithmetic operators: adding two instants is meaningless, and a scale mismatch can't be a
/// silent panic. Use [`Self::checked_add`] / [`Self::checked_sub`], which **require both
/// operands to share a scale** and return [`TimeOverflow`] otherwise. To combine timestamps
/// from different scales, [`Self::convert`] one to the other's scale first.
///
/// # Equality vs ordering
///
/// These two intentionally disagree, so pick the one you mean:
///
/// - [`Eq`] / [`Hash`] are **structural** (field-wise): `from_secs(1) != from_millis(1000)`,
///   because they encode as different `(value, scale)` pairs on the wire. Two timestamps are
///   equal only when both their value and scale match.
/// - [`PartialOrd`] is **temporal**: it cross-multiplies scales, so `from_millis(1000)` orders
///   after `from_millis(999)` and `from_secs(1)` slots in between. When a cross-scale comparison
///   is otherwise a tie, it breaks by `(scale, value)` to stay consistent with `Eq`. A scaled
///   and an unscaled timestamp don't compare: `partial_cmp` is `None`, so `<` and `>` are both
///   false. There is no [`Ord`].
///
/// So `from_secs(1).partial_cmp(&from_millis(1000))` is *not* `Equal`, and neither is `==` true.
/// If you want "same instant regardless of encoding", compare after a [`Self::convert`] to a
/// common scale.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timestamp {
	value: u64,
	scale: Option<Timescale>,
}

impl Timestamp {
	/// The zero timestamp: value `0` at [`Timescale::SECOND`].
	///
	/// The scale is not incidental. Equality and ordering are scale-aware (see the type
	/// docs), so this is *not* interchangeable with `0` at another scale; use
	/// [`Self::is_zero`] to test a zero value regardless of scale. In particular, don't
	/// seed a `.max()` accumulator with this: a later value at a finer scale would lose
	/// the tie-break. Reach for `Option<Timestamp>` instead.
	pub const ZERO: Self = Self::new_const(0, Timescale::SECOND);

	/// Construct a timestamp directly from a raw value at the given scale.
	/// Returns [`TimeOverflow`] if `value` exceeds `2^61 - 1`.
	pub const fn new(value: u64, scale: Timescale) -> Result<Self, TimeOverflow> {
		Self::bounded(value, Some(scale))
	}

	/// A scale-less track's timestamp: `key` is its group's key, with no time.
	pub const fn unscaled(key: u64) -> Self {
		Self {
			value: key,
			scale: None,
		}
	}

	/// `value` ticks of a track whose timescale is `scale`, for an error to name: a value past the
	/// range, such as an end a caller made up, reads as the highest tick.
	pub(crate) fn tick(value: u64, scale: Option<Timescale>) -> Self {
		Self {
			value: match scale {
				Some(_) => value.min(MAX_TIMESTAMP),
				None => value,
			},
			scale,
		}
	}

	/// `value` at `scale`, bounded to `2^61 - 1` when it carries a time.
	const fn bounded(value: u64, scale: Option<Timescale>) -> Result<Self, TimeOverflow> {
		match (scale, bounded(value as u128, MAX_TIMESTAMP)) {
			(None, _) => Ok(Self { value, scale }),
			(Some(_), Some(value)) => Ok(Self { value, scale }),
			(Some(_), None) => Err(TimeOverflow),
		}
	}

	/// Const-context twin of [`Self::new`] that panics on overflow.
	const fn new_const(value: u64, scale: Timescale) -> Self {
		match Self::new(value, scale) {
			Ok(time) => time,
			#[expect(clippy::panic, reason = "new_const checks timestamp literals at compile time")]
			Err(_) => panic!("timestamp value exceeds 2^61 - 1"),
		}
	}

	/// Construct a timestamp from a raw value and a `units_per_second` scale.
	/// Returns [`TimeOverflow`] if the scale is zero or the value is out of range.
	pub fn from_scale(value: u64, units_per_second: u64) -> Result<Self, TimeOverflow> {
		Self::new(value, Timescale::new(units_per_second)?)
	}

	/// Whole monotonic milliseconds since [`Instant::ZERO`] on the instant's clock.
	/// Unlike [`From<Instant>`], this uses no jittered anchor.
	pub fn from_instant(instant: Instant) -> Result<Self, TimeOverflow> {
		Self::from_millis(instant.duration_since(Instant::ZERO).as_millis() as u64)
	}

	/// Nanoseconds elapsed since an origin chosen by the caller, as in [`TryFrom<Duration>`].
	/// Returns [`TimeOverflow`] past `2^61 - 1` nanoseconds.
	pub fn from_duration(duration: Duration) -> Result<Self, TimeOverflow> {
		Self::try_from(duration)
	}

	/// Whole wall-clock milliseconds since [`Wall::UNIX_EPOCH`].
	pub fn from_wall(wall: Wall) -> Result<Self, TimeOverflow> {
		Self::from_millis(wall.saturating_duration_since(Wall::UNIX_EPOCH).as_millis() as u64)
	}

	/// Convert a number of seconds to a timestamp at [`Timescale::SECOND`].
	pub const fn from_secs(seconds: u64) -> Result<Self, TimeOverflow> {
		Self::new(seconds, Timescale::SECOND)
	}

	/// Convert a number of milliseconds to a timestamp at [`Timescale::MILLI`].
	pub const fn from_millis(millis: u64) -> Result<Self, TimeOverflow> {
		Self::new(millis, Timescale::MILLI)
	}

	/// Convert a number of microseconds to a timestamp at [`Timescale::MICRO`].
	pub const fn from_micros(micros: u64) -> Result<Self, TimeOverflow> {
		Self::new(micros, Timescale::MICRO)
	}

	/// Convert a number of nanoseconds to a timestamp at [`Timescale::NANO`].
	pub const fn from_nanos(nanos: u64) -> Result<Self, TimeOverflow> {
		Self::new(nanos, Timescale::NANO)
	}

	/// The raw value in the timestamp's own scale, or the group key when unscaled.
	pub const fn value(self) -> u64 {
		self.value
	}

	/// The scale (units per second) attached to this timestamp, or `None` when unscaled.
	pub const fn scale(self) -> Option<Timescale> {
		self.scale
	}

	/// Whether the raw value is zero. Does not consider scale.
	pub const fn is_zero(self) -> bool {
		self.value == 0
	}

	/// The scale, or [`TimeOverflow`] when unscaled: a group key has no time to convert.
	const fn scaled(self) -> Result<NonZero<u64>, TimeOverflow> {
		match self.scale {
			Some(scale) => Ok(scale.0),
			None => Err(TimeOverflow),
		}
	}

	/// Re-express this timestamp at a new scale. Returns [`TimeOverflow`] if it is unscaled,
	/// or if the new value would exceed `2^61 - 1`.
	pub const fn convert(self, new_scale: Timescale) -> Result<Self, TimeOverflow> {
		let scale = match self.scaled() {
			Ok(scale) => scale.get(),
			Err(err) => return Err(err),
		};
		if scale == new_scale.0.get() {
			return Ok(self);
		}
		match rescale(self.value, scale, new_scale.0.get()) {
			Some(value) => Ok(Self {
				value,
				scale: Some(new_scale),
			}),
			None => Err(TimeOverflow),
		}
	}

	/// The value re-expressed at `target` as a `u128`, or [`TimeOverflow`] when unscaled.
	pub const fn as_scale(self, target: Timescale) -> Result<u128, TimeOverflow> {
		match self.scaled() {
			Ok(scale) => Ok(self.value as u128 * target.0.get() as u128 / scale.get() as u128),
			Err(err) => Err(err),
		}
	}

	/// The value re-expressed in seconds, or [`TimeOverflow`] when unscaled.
	pub const fn as_secs(self) -> Result<u64, TimeOverflow> {
		match self.scaled() {
			Ok(scale) => Ok(self.value / scale.get()),
			Err(err) => Err(err),
		}
	}

	/// The value re-expressed in milliseconds, or [`TimeOverflow`] when unscaled.
	pub const fn as_millis(self) -> Result<u128, TimeOverflow> {
		self.as_scale(Timescale::MILLI)
	}

	/// The value re-expressed in microseconds, or [`TimeOverflow`] when unscaled.
	pub const fn as_micros(self) -> Result<u128, TimeOverflow> {
		self.as_scale(Timescale::MICRO)
	}

	/// The value re-expressed in nanoseconds, or [`TimeOverflow`] when unscaled.
	pub const fn as_nanos(self) -> Result<u128, TimeOverflow> {
		self.as_scale(Timescale::NANO)
	}

	/// Whether both carry the same scale, or both none.
	const fn same_scale(self, rhs: Self) -> bool {
		match (self.scale, rhs.scale) {
			(Some(a), Some(b)) => a.0.get() == b.0.get(),
			(None, None) => true,
			_ => false,
		}
	}

	/// Add two timestamps. Returns [`TimeOverflow`] if the sum exceeds `2^61 - 1` or
	/// if the scales differ.
	pub const fn checked_add(self, rhs: Self) -> Result<Self, TimeOverflow> {
		if !self.same_scale(rhs) {
			return Err(TimeOverflow);
		}
		match self.value.checked_add(rhs.value) {
			Some(result) => Self::bounded(result, self.scale),
			None => Err(TimeOverflow),
		}
	}

	/// Subtract `rhs` from `self`. Returns [`TimeOverflow`] if `rhs > self` or if the
	/// scales differ.
	pub const fn checked_sub(self, rhs: Self) -> Result<Self, TimeOverflow> {
		if !self.same_scale(rhs) {
			return Err(TimeOverflow);
		}
		match self.value.checked_sub(rhs.value) {
			Some(result) => Self::bounded(result, self.scale),
			None => Err(TimeOverflow),
		}
	}
}

impl Timestamp {
	/// This timestamp when it carries a time, or `None` for a scale-less track's key.
	pub(crate) const fn timed(self) -> Option<Self> {
		match self.scale {
			Some(_) => Some(self),
			None => None,
		}
	}

	/// A received frame's time: the `timestamp` its wire carried, or on a scale-less track,
	/// which carries none, its group's `key`.
	pub(crate) fn received(timestamp: Option<Self>, key: u64) -> Self {
		match timestamp {
			Some(timestamp) => timestamp,
			None => Self::unscaled(key),
		}
	}

	/// The later of two timestamps of one track, which share a scale; `self` when they
	/// don't compare.
	pub(crate) fn later(self, other: Self) -> Self {
		if other > self { other } else { self }
	}
}

impl TryFrom<std::time::Duration> for Timestamp {
	type Error = TimeOverflow;

	/// Convert a [`std::time::Duration`] into a nanosecond-scale timestamp.
	fn try_from(duration: std::time::Duration) -> Result<Self, Self::Error> {
		match bounded(duration.as_nanos(), MAX_TIMESTAMP) {
			Some(value) => Ok(Self {
				value,
				scale: Some(Timescale::NANO),
			}),
			None => Err(TimeOverflow),
		}
	}
}

impl TryFrom<Timestamp> for std::time::Duration {
	type Error = TimeOverflow;

	/// The time since the track's zero, or [`TimeOverflow`] when unscaled.
	fn try_from(time: Timestamp) -> Result<Self, Self::Error> {
		let nanos = time.as_nanos()?;
		Ok(std::time::Duration::new(
			time.as_secs()?,
			(nanos % 1_000_000_000) as u32,
		))
	}
}

impl std::fmt::Debug for Timestamp {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self.as_nanos() {
			Ok(nanos) => fmt_nanos(nanos, f),
			Err(_) => write!(f, "#{}", self.value),
		}
	}
}

/// Print `nanos` in the largest unit that needs no decimal places.
fn fmt_nanos(nanos: u128, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
	if nanos.is_multiple_of(1_000_000_000) {
		write!(f, "{}s", nanos / 1_000_000_000)
	} else if nanos.is_multiple_of(1_000_000) {
		write!(f, "{}ms", nanos / 1_000_000)
	} else if nanos.is_multiple_of(1_000) {
		write!(f, "{}µs", nanos / 1_000)
	} else {
		write!(f, "{}ns", nanos)
	}
}

/// Prints a timestamp for a caller to use, rounded up to a whole nanosecond where [`Timestamp`]'s
/// own `Debug` rounds down.
///
/// A write rounds down to its track's tick, so a 90 kHz tick printed as `22222ns` would come back
/// as the tick before it.
pub(crate) struct Usable(pub(crate) Timestamp);

impl std::fmt::Display for Usable {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let Self(timestamp) = self;
		match timestamp.scale {
			Some(scale) => fmt_nanos(
				(timestamp.value as u128 * 1_000_000_000).div_ceil(scale.as_u64() as u128),
				f,
			),
			None => write!(f, "{timestamp:?}"),
		}
	}
}

impl PartialOrd for Timestamp {
	/// Temporal comparison, normalizing across scales (see the type-level docs for how
	/// this relates to structural `Eq`).
	///
	/// - Equal scales, or two unscaled keys, compare raw values directly.
	/// - Otherwise cross-multiplies in 128-bit so e.g. `1s > 2ms` orders correctly.
	/// - A would-be cross-scale tie (e.g. `from_secs(1)` vs `from_millis(1000)`) breaks by
	///   `(scale, value)`, keeping the order consistent with the field-wise `Eq`/`Hash`.
	/// - A scaled and an unscaled timestamp are `None`.
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		let (lhs_scale, rhs_scale) = match (self.scale, other.scale) {
			(None, None) => return Some(self.value.cmp(&other.value)),
			(Some(lhs), Some(rhs)) => (lhs.0.get(), rhs.0.get()),
			_ => return None,
		};
		if lhs_scale == rhs_scale {
			return Some(self.value.cmp(&other.value));
		}
		let lhs = self.value as u128 * rhs_scale as u128;
		let rhs = other.value as u128 * lhs_scale as u128;
		Some(
			lhs.cmp(&rhs)
				.then_with(|| lhs_scale.cmp(&rhs_scale))
				.then_with(|| self.value.cmp(&other.value)),
		)
	}
}

impl From<crate::clock::Instant> for Timestamp {
	/// Convert an [`Instant`](crate::clock::Instant) into a millisecond-scale timestamp,
	/// measured from the model clock's anchor.
	///
	/// One-way only: there is no inverse, since the anchor is jittered to keep a
	/// [`Timestamp`] from being read back as a clock.
	fn from(instant: crate::clock::Instant) -> Self {
		let (anchor, offset) = crate::model::clock::anchor();
		let duration = match instant.checked_duration_since(anchor) {
			Some(forward) => offset + forward,
			None => offset.saturating_sub(anchor.duration_since(instant)),
		};
		Timestamp::from_millis(duration.as_millis() as u64).expect("clock is somehow past the year 2300")
	}
}

#[cfg(test)]
mod tests;
