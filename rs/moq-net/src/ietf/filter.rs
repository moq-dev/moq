//! The Location Filter carried by SUBSCRIBE, PUBLISH and REQUEST_UPDATE.

use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

use super::{Location, Param, Version};

/// Which Objects a subscription delivers.
///
/// A subscriber has not learned Largest Object when it sends SUBSCRIBE, so the live-edge
/// relative forms are the only ones it can name up front. [`Self::Absolute`] is for the
/// cases where the caller already knows the group it wants.
///
/// The variants are the shapes the wire can actually express, so a range that no draft can
/// encode (a relative start with an end) cannot be built. Ordering matches the wire: a
/// relative start is always open ended.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
	/// Every Object in the track, encoded by omitting the parameter.
	Unfiltered,

	/// The next Object after the live edge: `{Largest.Group, Largest.Object + 1}`.
	///
	/// Delivery can begin mid-group, so a subscriber that needs a decodable start pairs
	/// this with a fill (see [`super::Fill`]) or uses [`Self::Relative`] instead.
	#[default]
	NextObject,

	/// Start the given number of groups back from the next group, always open ended.
	///
	/// `{Largest.Group + 1 - groups, 0}`, so 0 is the next group and 1 is the current one.
	/// Only draft-22 can encode a value above 1; older drafts have a tag per case.
	Relative(u64),

	/// An absolute range, ending at `end` (inclusive) when one is set.
	Absolute {
		/// The first Location to deliver.
		start: Location,
		/// Where the range ends, inclusive. `None` leaves it open ended.
		end: Option<EndLocation>,
	},
}

/// The inclusive end of an absolute [`Filter`] range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndLocation {
	/// The last group to deliver, inclusive.
	pub group: u64,
	/// The last object in that group, inclusive. `None` includes the whole group.
	pub object: Option<u64>,
}

/// The tagged Filter Type of draft-18 and earlier.
mod tag {
	pub const NEXT_GROUP: u64 = 0x1;
	pub const LARGEST_OBJECT: u64 = 0x2;
	pub const ABSOLUTE_START: u64 = 0x3;
	pub const ABSOLUTE_RANGE: u64 = 0x4;
}

/// The Location Filter Type of draft-22, which names the fields that follow it.
mod filter_type {
	pub const NONE: u64 = 0x0;
	pub const RELATIVE_START: u64 = 0x1;
	pub const ABSOLUTE_START: u64 = 0x2;
	pub const ABSOLUTE_GROUP_END: u64 = 0x3;
	pub const ABSOLUTE_RANGE: u64 = 0x4;
	pub const NEXT_OBJECT: u64 = 0x5;
}

impl Filter {
	/// Whether this is draft-20 or newer.
	///
	/// Draft-20 replaced the Filter Type tag with up to four optional varints, where the
	/// number present selects the meaning, and added the parameters that ride alongside it.
	/// Draft-22 names the meaning with a Location Filter Type instead, but keeps those
	/// parameters, so this still gates them.
	pub(crate) fn is_draft20(version: Version) -> bool {
		!matches!(version, Version::Draft18)
	}

	/// The absolute end group, given the start, or an error when the range runs backwards.
	fn end_delta(start: u64, end: u64) -> Result<u64, EncodeError> {
		end.checked_sub(start).ok_or(EncodeError::InvalidState)
	}

	/// Encode the draft-20 field list, without the enclosing length prefix.
	fn encode_fields(&self, w: &mut Encoder<'_>) -> Result<(), EncodeError> {
		match *self {
			// Zero fields. The draft defines an open ended absolute {0, 0} as equivalent, so
			// that spelling normalizes to this one rather than colliding with NextObject.
			Self::Unfiltered => {}
			Self::NextObject => {
				w.varint(0)?;
				w.varint(0)?;
			}
			Self::Relative(groups) => w.varint(groups)?,
			Self::Absolute {
				start: Location { group: 0, object: 0 },
				end: None,
			} => {}
			Self::Absolute { start, end } => Self::encode_absolute(w, start, end)?,
		}
		Ok(())
	}

	/// Encode the start, then as much of the end as is set.
	fn encode_absolute(w: &mut Encoder<'_>, start: Location, end: Option<EndLocation>) -> Result<(), EncodeError> {
		w.varint(start.group)?;
		w.varint(start.object)?;
		if let Some(end) = end {
			w.varint(Self::end_delta(start.group, end.group)?)?;
			if let Some(object) = end.object {
				w.varint(object)?;
			}
		}
		Ok(())
	}

	/// Encode the draft-22 form: the Location Filter Type, then only the fields it names.
	fn encode_typed(&self, w: &mut Encoder<'_>) -> Result<(), EncodeError> {
		match *self {
			Self::Unfiltered => w.varint(filter_type::NONE)?,
			Self::NextObject => w.varint(filter_type::NEXT_OBJECT)?,
			Self::Relative(groups) => {
				w.varint(filter_type::RELATIVE_START)?;
				w.varint(groups)?;
			}
			Self::Absolute { start, end } => {
				w.varint(match end {
					None => filter_type::ABSOLUTE_START,
					Some(EndLocation { object: None, .. }) => filter_type::ABSOLUTE_GROUP_END,
					Some(EndLocation { object: Some(_), .. }) => filter_type::ABSOLUTE_RANGE,
				})?;
				Self::encode_absolute(w, start, end)?;
			}
		}
		Ok(())
	}

	/// Decode the draft-22 form, reading only the fields its Location Filter Type names.
	fn decode_typed(r: &mut Decoder<'_>) -> Result<Self, DecodeError> {
		Ok(match r.varint()? {
			filter_type::NONE => Self::Unfiltered,
			filter_type::RELATIVE_START => Self::Relative(r.varint()?),
			kind @ (filter_type::ABSOLUTE_START | filter_type::ABSOLUTE_GROUP_END | filter_type::ABSOLUTE_RANGE) => {
				let start = Location {
					group: r.varint()?,
					object: r.varint()?,
				};
				let end = match kind {
					filter_type::ABSOLUTE_START => None,
					_ => Some(EndLocation {
						group: start
							.group
							.checked_add(r.varint()?)
							.ok_or(DecodeError::BoundsExceeded)?,
						object: match kind {
							filter_type::ABSOLUTE_RANGE => Some(r.varint()?),
							_ => None,
						},
					}),
				};
				Self::Absolute { start, end }
			}
			filter_type::NEXT_OBJECT => Self::NextObject,
			_ => return Err(DecodeError::InvalidValue),
		})
	}

	/// Decode the draft-20 field list, which the caller has already delimited.
	fn decode_fields(r: &mut Decoder<'_>) -> Result<Self, DecodeError> {
		let mut fields = Vec::with_capacity(4);
		while !r.is_empty() {
			if fields.len() == 4 {
				return Err(DecodeError::TrailingBytes);
			}
			fields.push(r.varint()?);
		}

		Ok(match fields[..] {
			[] => Self::Unfiltered,
			[groups] => Self::Relative(groups),
			// Two zeroes is the Next Object spelling; anything else is an absolute start.
			[0, 0] => Self::NextObject,
			[group, object] => Self::Absolute {
				start: Location { group, object },
				end: None,
			},
			[group, object, delta] => Self::Absolute {
				start: Location { group, object },
				end: Some(EndLocation {
					group: group.checked_add(delta).ok_or(DecodeError::BoundsExceeded)?,
					object: None,
				}),
			},
			[group, object, delta, end_object] => Self::Absolute {
				start: Location { group, object },
				end: Some(EndLocation {
					group: group.checked_add(delta).ok_or(DecodeError::BoundsExceeded)?,
					object: Some(end_object),
				}),
			},
			_ => unreachable!("capped at 4 fields above"),
		})
	}

	/// Encode the draft-18 and earlier tag form, without the enclosing length prefix.
	fn encode_tag(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match *self {
			// No tag means "everything", which only the absolute spelling can say.
			Self::Unfiltered => {
				w.varint(tag::ABSOLUTE_START)?;
				Location::default().encode(w, version)?;
			}
			Self::NextObject => w.varint(tag::LARGEST_OBJECT)?,
			Self::Relative(0) => w.varint(tag::NEXT_GROUP)?,
			// Only draft-22 can name a start further back than the next group without
			// knowing Largest Object, so there is no honest tag to fall back to.
			Self::Relative(_) => return Err(EncodeError::Unsupported),
			Self::Absolute { start, end: None } => {
				w.varint(tag::ABSOLUTE_START)?;
				start.encode(w, version)?;
			}
			// Draft-18's AbsoluteRange ends on a group, so an object-bounded range has no
			// spelling. Refuse rather than widen the range the caller asked for.
			Self::Absolute {
				end: Some(EndLocation { object: Some(_), .. }),
				..
			} => return Err(EncodeError::Unsupported),
			Self::Absolute { start, end: Some(end) } => {
				w.varint(tag::ABSOLUTE_RANGE)?;
				start.encode(w, version)?;
				w.varint(Self::end_delta(start.group, end.group)?)?;
			}
		}
		Ok(())
	}

	/// Decode the draft-18 and earlier tag form.
	fn decode_tag(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		Ok(match r.varint()? {
			tag::NEXT_GROUP => Self::Relative(0),
			tag::LARGEST_OBJECT => Self::NextObject,
			tag::ABSOLUTE_START => Self::Absolute {
				start: Location::decode(r, version)?,
				end: None,
			},
			tag::ABSOLUTE_RANGE => {
				let start = Location::decode(r, version)?;
				let delta = r.varint()?;
				Self::Absolute {
					start,
					end: Some(EndLocation {
						group: start.group.checked_add(delta).ok_or(DecodeError::BoundsExceeded)?,
						object: None,
					}),
				}
			}
			_ => return Err(DecodeError::InvalidValue),
		})
	}
}

impl Param for Filter {
	/// An unfiltered subscription is the default, so it goes on the wire as an absent
	/// parameter rather than an empty one.
	fn param_present(&self) -> bool {
		!matches!(self, Self::Unfiltered)
	}

	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		let mut buf = Vec::new();
		let mut inner = Encoder::new(&mut buf, version.into());
		match version {
			Version::Draft18 => self.encode_tag(&mut inner, version)?,
			Version::Draft20 => self.encode_fields(&mut inner)?,
			// Draft-22 drops the Length, since the Location Filter Type says which fields follow.
			_ => return self.encode_typed(w),
		}

		w.bytes(&buf)
	}

	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		match version {
			Version::Draft18 => {}
			// The field count is what carries the meaning, so the value is consumed whole.
			Version::Draft20 => return Self::decode_fields(&mut Decoder::new(r.bytes()?, version.into())),
			_ => return Self::decode_typed(r),
		}

		let mut buf = Decoder::new(r.bytes()?, version.into());
		let filter = Self::decode_tag(&mut buf, version)?;
		if !buf.is_empty() {
			return Err(DecodeError::TrailingBytes);
		}
		Ok(filter)
	}
}

#[cfg(test)]
mod tests;

/// How a parameter inside a FILL_PARAMETERS scope frames its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
	/// A single raw byte, which is what the draft's `uint8` parameters are.
	Byte,
	/// A variable-length integer.
	Varint,
	/// A length prefix followed by that many bytes.
	Bytes,
}

/// The FILL_PARAMETERS parameter (0x23), draft-22's request for a backfill.
///
/// Its presence is what asks for one. The value is a nested parameter scope describing the
/// fill's Location Filter and group order.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fill {
	/// The order of the filled groups, or the subscription's order when omitted.
	pub group_order: Option<super::GroupOrder>,
	/// The range to fill. `None` means the Location Filter was omitted, which inherits the
	/// subscription's own filter; [`Filter::Unfiltered`] (a zero-length filter, or type 0x00
	/// from draft-22) means the whole track up to Largest Object.
	pub filter: Option<Filter>,

	/// Whether the scope carried a Range Filter (0x25-0x28). Those narrow which objects
	/// pass, which we do not implement, and serving the unfiltered range instead would
	/// deliver objects the peer excluded, so such a fill is refused rather than widened.
	/// Never encoded; we send no range filters.
	pub range_filters: bool,
}

impl Fill {
	/// LOCATION_FILTER, the only nested parameter that changes what we deliver.
	const LOCATION_FILTER: u64 = 0x21;

	/// The parameters the draft allows inside FILL_PARAMETERS besides LOCATION_FILTER, and
	/// how each frames its value. Anything else is a protocol violation rather than
	/// something to skip.
	///
	/// The framing is tabulated rather than derived, because neither shortcut is right. The
	/// Key-Value-Pair rule keys it off the id's parity, but the Range Filters (0x25-0x28)
	/// carry an explicit `Length` despite two of them having even ids. And a `uint8`
	/// parameter is one raw byte rather than a varint, so reading it as one misparses any
	/// value with a leading 1-bit. Either mistake desyncs every parameter after it.
	const ALLOWED: &'static [(u64, Framing)] = &[
		(0x0A, Framing::Varint), // FILL_TIMEOUT
		(0x20, Framing::Byte),   // SUBSCRIBER_PRIORITY, a uint8
		(0x22, Framing::Byte),   // GROUP_ORDER, a uint8
		(0x25, Framing::Bytes),  // SUBGROUP_FILTER
		(0x26, Framing::Bytes),  // OBJECTID_FILTER, length prefixed despite an even id
		(0x27, Framing::Bytes),  // PRIORITY_FILTER
		(0x28, Framing::Bytes),  // OBJECT_PROPERTY_FILTER, likewise
	];
}

impl Param for Fill {
	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if self.group_order == Some(super::GroupOrder::Any) {
			return Err(EncodeError::Unsupported);
		}
		let mut buf = Vec::new();
		let mut inner = Encoder::new(&mut buf, w.form());

		// Parameters sort by id; the later type is encoded as a delta.
		inner.varint(u64::from(self.filter.is_some()) + u64::from(self.group_order.is_some()))?;
		if let Some(filter) = self.filter {
			inner.varint(Self::LOCATION_FILTER)?;
			filter.param_encode(&mut inner, version)?;
		}
		if let Some(order) = self.group_order {
			inner.varint(if self.filter.is_some() { 1 } else { 0x22 })?;
			order.param_encode(&mut inner, version)?;
		}

		// Draft-23 (section 9.19.15) drops the length: the value is the count and the
		// Parameters themselves, read to the last one counted.
		match Self::counted(version) {
			true => {
				w.slice(&buf);
				Ok(())
			}
			false => w.bytes(&buf),
		}
	}

	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		if Self::counted(version) {
			return Self::decode_counted(r, version);
		}
		let mut buf = Decoder::new(r.bytes()?, r.form());
		let fill = Self::decode_counted(&mut buf, version)?;
		if !buf.is_empty() {
			return Err(DecodeError::TrailingBytes);
		}
		Ok(fill)
	}
}

impl Fill {
	/// Whether FILL_PARAMETERS is a bare Number of Parameters and the Parameters (draft-23
	/// section 9.19.15) rather than a length-prefixed block.
	fn counted(version: Version) -> bool {
		!matches!(version, Version::Draft18 | Version::Draft20 | Version::Draft22)
	}

	/// Decode a Number of Parameters and that many fill Parameters off `buf`, leaving
	/// whatever follows them.
	fn decode_counted(buf: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		let count = buf.varint()?;
		if count > 64 {
			return Err(DecodeError::TooMany);
		}

		let mut filter = None;
		let mut group_order = None;
		let mut range_filters = false;
		let mut prev = 0u64;
		for i in 0..count {
			let delta = buf.varint()?;
			let key = if i == 0 {
				delta
			} else {
				prev.checked_add(delta).ok_or(DecodeError::BoundsExceeded)?
			};
			prev = key;

			// Ids only ascend, so a repeat is a zero delta. Only a Range Filter may repeat.
			let range = (0x25..=0x28).contains(&key);
			if i > 0 && delta == 0 && !range {
				return Err(DecodeError::Duplicate);
			}

			// Its framing depends on the draft, so the filter reads itself.
			if key == Self::LOCATION_FILTER {
				filter = Some(Filter::param_decode(buf, version)?);
				continue;
			}

			let Some((_, framing)) = Self::ALLOWED.iter().find(|(id, _)| *id == key) else {
				return Err(DecodeError::InvalidValue);
			};

			// A Range Filter changes which objects the fill may contain, so its presence
			// is recorded even though its value is not interpreted.
			range_filters |= range;

			// Parameters whose values are not retained still have to be consumed.
			match framing {
				Framing::Bytes => {
					buf.bytes()?;
				}
				Framing::Varint => {
					buf.varint()?;
				}
				Framing::Byte => {
					if key == 0x22 {
						group_order = Some(super::GroupOrder::param_decode(buf, version)?);
					} else {
						buf.u8()?;
					}
				}
			}
		}

		Ok(Self {
			filter,
			group_order,
			range_filters,
		})
	}
}

#[cfg(test)]
mod fill_tests;
