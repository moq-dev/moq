use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

use super::Version;
use crate::ietf::Param;

/// Encode the Timestamp object property (0x10) a third-party publisher may send, which
/// moq-net reads as an opaque property, at `timestamp` converted into `timescale`.
#[cfg(test)]
pub(crate) fn encode_object_time(
	w: &mut Encoder<'_>,
	timestamp: crate::Timestamp,
	timescale: crate::Timescale,
) -> Result<(), EncodeError> {
	let timestamp = timestamp.convert(timescale).map_err(|_| EncodeError::BoundsExceeded)?;
	w.varint(0x10)?;
	w.varint(timestamp.value())?;
	Ok(())
}

/// Implementation limit for an object's extension (property) block, independent of the
/// IETF draft. Checked at the length prefix, before the block is buffered.
pub(crate) const MAX_OBJECT_EXTENSIONS: usize = 64 * 1024;

/// The length prefix of an object's extension block, refused past [`MAX_OBJECT_EXTENSIONS`].
#[derive(Debug)]
pub(super) struct ObjectExtensionsLength(pub usize);

impl<'a> Decode<'a, Version> for ObjectExtensionsLength {
	fn decode(buf: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let size = usize::try_from(buf.varint()?).map_err(|_| DecodeError::BoundsExceeded)?;
		if size > MAX_OBJECT_EXTENSIONS {
			return Err(DecodeError::MessageTooLarge {
				size,
				max: MAX_OBJECT_EXTENSIONS,
			});
		}
		Ok(Self(size))
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum GroupOrder {
	Any = 0x0,
	Ascending = 0x1,
	Descending = 0x2,
}

impl TryFrom<u8> for GroupOrder {
	type Error = DecodeError;

	fn try_from(value: u8) -> Result<Self, Self::Error> {
		Ok(match value {
			0x0 => Self::Any,
			0x1 => Self::Ascending,
			0x2 => Self::Descending,
			_ => return Err(DecodeError::InvalidValue),
		})
	}
}

impl From<GroupOrder> for u8 {
	fn from(order: GroupOrder) -> Self {
		order as u8
	}
}

impl GroupOrder {
	/// The model's order: `Any` leaves the choice to the publisher, which serves newest
	/// first.
	pub fn to_order(self) -> crate::track::Order {
		match self {
			Self::Ascending => crate::track::Order::Ascending,
			Self::Any | Self::Descending => crate::track::Order::Descending,
		}
	}
}

impl From<crate::track::Order> for GroupOrder {
	fn from(order: crate::track::Order) -> Self {
		match order {
			crate::track::Order::Ascending => Self::Ascending,
			crate::track::Order::Descending => Self::Descending,
		}
	}
}

impl Encode<Version> for GroupOrder {
	fn encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.u8(u8::from(*self));
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for GroupOrder {
	fn decode(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		r.u8()?.try_into()
	}
}

impl Param for GroupOrder {
	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		u8::from(*self).param_encode(w, version)
	}

	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		match u8::param_decode(r, version)? {
			1 => Ok(GroupOrder::Ascending),
			2 => Ok(GroupOrder::Descending),
			_ => Err(DecodeError::InvalidValue),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupFlags {
	// The group has extensions.
	pub has_extensions: bool,

	// There's an explicit subgroup on the wire.
	pub has_subgroup: bool,

	// Use the first object ID as the subgroup ID, so only a first object ID of 0 is
	// subgroup 0. Not compatible with has_subgroup.
	pub has_subgroup_object: bool,

	// There's an implicit end marker when the stream is closed.
	pub has_end: bool,

	// v15: whether priority is present in the header.
	// When false (0x30 base), priority inherits from the control message.
	pub has_priority: bool,

	/// Whether this stream carries the subgroup from its first published object.
	///
	/// Independent of its first Object ID: a publisher can start a subgroup above 0.
	/// Always true before draft-18, where there is no such signal to read.
	pub first_object: bool,
}

impl GroupFlags {
	// v14 range: 0x10-0x1d (priority always present)
	pub const START: u64 = 0x10;
	pub const END: u64 = 0x1d;

	// v15 adds: 0x30-0x3d (priority absent, inherits from control message)
	pub const START_NO_PRIORITY: u64 = 0x30;
	pub const END_NO_PRIORITY: u64 = 0x3d;

	// draft-18 adds bit 0x40 (FIRST_OBJECT) per spec §11.4.2.
	// moq-lite always sets this bit on emit because every subgroup starts at object 0.
	pub const FIRST_OBJECT_BIT: u64 = 0x40;

	pub fn encode(&self) -> Result<u64, EncodeError> {
		if self.has_subgroup && self.has_subgroup_object {
			return Err(EncodeError::InvalidState);
		}

		let base = if self.has_priority {
			Self::START
		} else {
			Self::START_NO_PRIORITY
		};
		let mut id: u64 = base;
		if self.has_extensions {
			id |= 0x01;
		}
		if self.has_subgroup_object {
			id |= 0x02;
		}
		if self.has_subgroup {
			id |= 0x04;
		}
		if self.has_end {
			id |= 0x08;
		}
		// Draft-18+: moq-lite always starts subgroups at object 0 and never has gaps, so
		// the publisher side sets this on everything it produces.
		if self.first_object {
			id |= Self::FIRST_OBJECT_BIT;
		}
		Ok(id)
	}

	pub fn decode(id: u64) -> Result<Self, DecodeError> {
		// Bit 0x40 (FIRST_OBJECT) says the stream carries the subgroup from its first
		// published object. Strip it before the range check, but keep the value: it is the
		// only signal that a subgroup starts partway through.
		let first_object = (id & Self::FIRST_OBJECT_BIT) != 0;
		let id = id & !Self::FIRST_OBJECT_BIT;

		let (has_priority, base_id) = if (Self::START..=Self::END).contains(&id) {
			(true, id)
		} else if (Self::START_NO_PRIORITY..=Self::END_NO_PRIORITY).contains(&id) {
			(false, id - (Self::START_NO_PRIORITY - Self::START))
		} else {
			return Err(DecodeError::InvalidValue);
		};

		let has_extensions = (base_id & 0x01) != 0;
		let has_subgroup_object = (base_id & 0x02) != 0;
		let has_subgroup = (base_id & 0x04) != 0;
		let has_end = (base_id & 0x08) != 0;

		if has_subgroup && has_subgroup_object {
			return Err(DecodeError::InvalidValue);
		}

		Ok(Self {
			first_object,
			has_extensions,
			has_subgroup,
			has_subgroup_object,
			has_end,
			has_priority,
		})
	}
}

impl Default for GroupFlags {
	fn default() -> Self {
		Self {
			has_extensions: false,
			has_subgroup: false,
			has_subgroup_object: false,
			has_end: true,
			has_priority: true,
			first_object: true,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupHeader {
	pub track_alias: u64,
	pub group_id: u64,
	pub sub_group_id: u64,
	pub publisher_priority: u8,
	pub flags: GroupFlags,
}

impl Encode<Version> for GroupHeader {
	fn encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		tracing::trace!(?self, "encoding group header");
		w.varint(self.flags.encode()?)?;
		w.varint(self.track_alias)?;
		w.varint(self.group_id)?;

		if !self.flags.has_subgroup && self.sub_group_id != 0 {
			return Err(EncodeError::InvalidState);
		}

		if self.flags.has_subgroup {
			w.varint(self.sub_group_id)?;
		}

		// Publisher priority (only if has_priority flag is set)
		if self.flags.has_priority {
			w.u8(self.publisher_priority);
		}
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for GroupHeader {
	fn decode(r: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		let flags = GroupFlags::decode(r.varint()?)?;
		let track_alias = r.varint()?;
		let group_id = r.varint()?;

		let sub_group_id = match flags.has_subgroup {
			true => r.varint()?,
			false => 0,
		};

		// Priority present only if has_priority flag is set
		let publisher_priority = if flags.has_priority {
			r.u8()?
		} else {
			super::priority::DEFAULT_WIRE
		};

		let result = Self {
			track_alias,
			group_id,
			sub_group_id,
			publisher_priority,
			flags,
		};
		tracing::trace!(?result, "decoded group header");
		Ok(result)
	}
}

#[cfg(test)]
mod tests;
