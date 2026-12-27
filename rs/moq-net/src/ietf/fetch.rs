use std::borrow::Cow;

use crate::{
	Path,
	coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder},
	ietf::{
		Filter, GroupOrder, Location, Opaque, RequestId,
		namespace::{decode_track, encode_track},
	},
};

use super::Message;

use super::Version;

/// What a FETCH asks for.
///
/// Through draft-18 a Fetch Type tag picks one of the first three. Draft-22 dropped the
/// tag and the joining forms, leaving [`Self::Filtered`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchType<'a> {
	/// An inclusive range of a track, through draft-18.
	Standalone {
		namespace: Path,
		track: Cow<'a, str>,
		start: Location,
		end: Location,
	},
	RelativeJoining {
		subscriber_request_id: RequestId,
		group_offset: u64,
	},
	AbsoluteJoining {
		subscriber_request_id: RequestId,
		group_id: u64,
	},
	/// A track, with the range as a LOCATION_FILTER, from draft-22 on. Unfiltered is
	/// everything from `{0, 0}` up to Largest Object.
	Filtered {
		namespace: Path,
		track: Cow<'a, str>,
		filter: Filter,
	},
}

impl Encode<Version> for FetchType<'_> {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match self {
			FetchType::Standalone {
				namespace,
				track,
				start,
				end,
			} => {
				w.u8(1);
				encode_track(w, namespace, track)?;
				start.encode(w, version)?;
				end.encode(w, version)?;
			}
			FetchType::RelativeJoining {
				subscriber_request_id,
				group_offset,
			} => {
				w.u8(2);
				subscriber_request_id.encode(w, version)?;
				w.varint(*group_offset)?;
			}
			FetchType::AbsoluteJoining {
				subscriber_request_id,
				group_id,
			} => {
				w.u8(3);
				subscriber_request_id.encode(w, version)?;
				w.varint(*group_id)?;
			}
			// Draft-22 has no Fetch Type tag to write.
			FetchType::Filtered { .. } => return Err(EncodeError::Version),
		}
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for FetchType<'a> {
	fn decode(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let fetch_type = buf.varint()?;
		Ok(match fetch_type {
			0x1 => {
				let (namespace, track) = decode_track(buf)?;
				let track = Cow::Borrowed(track);
				let start = Location::decode(buf, version)?;
				let end = Location::decode(buf, version)?;
				FetchType::Standalone {
					namespace,
					track,
					start,
					end,
				}
			}
			0x2 => {
				let subscriber_request_id = RequestId::decode(buf, version)?;
				let group_offset = buf.varint()?;
				FetchType::RelativeJoining {
					subscriber_request_id,
					group_offset,
				}
			}
			0x3 => {
				let subscriber_request_id = RequestId::decode(buf, version)?;
				let group_id = buf.varint()?;
				FetchType::AbsoluteJoining {
					subscriber_request_id,
					group_id,
				}
			}
			_ => return Err(DecodeError::InvalidValue),
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetch<'a> {
	/// The credential authorizing this request alone.
	pub authorization_token: Option<super::token::RequestToken>,
	pub request_id: RequestId,
	pub subscriber_priority: u8,
	pub group_order: GroupOrder,
	pub fetch_type: FetchType<'a>,
	/// Whether the request carried a Range Filter (0x25-0x28). We advertise no
	/// MAX_FILTER_RANGES, so the request is refused rather than served unfiltered.
	/// Never encoded; we send no range filters.
	pub range_filters: bool,
	/// Whether the request carried FILL_TIMEOUT (0x0A), a budget for waiting on upstream.
	/// It is accepted and ignored: a one-group read ends with the group. Never encoded;
	/// we send no fill timeout.
	pub fill_timeout: bool,
	/// Whether the requester wants Track Properties in FETCH_OK (INCLUDE_PROPERTIES,
	/// draft-22). Always `true` before draft-22, which has no way to opt out.
	pub properties_wanted: bool,
}

impl Fetch<'_> {
	/// Copy the borrowed track name, so the request outlives the bytes it came from.
	pub fn into_owned(self) -> Fetch<'static> {
		let fetch_type = match self.fetch_type {
			FetchType::Standalone {
				namespace,
				track,
				start,
				end,
			} => FetchType::Standalone {
				namespace,
				track: Cow::Owned(track.into_owned()),
				start,
				end,
			},
			FetchType::RelativeJoining {
				subscriber_request_id,
				group_offset,
			} => FetchType::RelativeJoining {
				subscriber_request_id,
				group_offset,
			},
			FetchType::AbsoluteJoining {
				subscriber_request_id,
				group_id,
			} => FetchType::AbsoluteJoining {
				subscriber_request_id,
				group_id,
			},
			FetchType::Filtered {
				namespace,
				track,
				filter,
			} => FetchType::Filtered {
				namespace,
				track: Cow::Owned(track.into_owned()),
				filter,
			},
		};
		Fetch {
			request_id: self.request_id,
			authorization_token: self.authorization_token,
			subscriber_priority: self.subscriber_priority,
			group_order: self.group_order,
			fetch_type,
			range_filters: self.range_filters,
			fill_timeout: self.fill_timeout,
			properties_wanted: self.properties_wanted,
		}
	}
}

impl<'a> Message<'a> for Fetch<'a> {
	const ID: u64 = 0x16;

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		// GROUP_ORDER allows only Ascending or Descending, so no preference is an absent
		// parameter rather than a 0 the peer must treat as a protocol violation.
		let group_order = (self.group_order != GroupOrder::Any).then_some(self.group_order);

		self.request_id.encode(w, version)?;

		match version {
			Version::Draft18 => {
				self.fetch_type.encode(w, version)?;
				encode_params!(w, version,
					0x03 => self.authorization_token.clone(),
					0x20 => self.subscriber_priority,
					0x22 => group_order,
				);
			}
			_ => {
				// The joining forms and the Fetch Type tag are gone in draft-22.
				let FetchType::Filtered {
					namespace,
					track,
					filter,
				} = &self.fetch_type
				else {
					return Err(EncodeError::Version);
				};
				encode_track(w, namespace, track)?;
				// INCLUDE_PROPERTIES defaults to 1, so only the opt-out is worth bytes.
				let include_properties = (!self.properties_wanted).then_some(false);
				encode_params!(w, version,
					0x03 => self.authorization_token.clone(),
					0x20 => self.subscriber_priority,
					0x21 => *filter,
					0x22 => group_order,
					0x35 => include_properties,
				);
			}
		}
		Ok(())
	}

	fn decode_msg(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let request_id = RequestId::decode(buf, version)?;

		let (
			fetch_type,
			subscriber_priority,
			group_order,
			range_filters,
			fill_timeout,
			properties_wanted,
			authorization_token,
		) = match version {
			Version::Draft18 => {
				let fetch_type = FetchType::decode(buf, version)?;
				decode_params!(buf, version,
					0x03 => authorization_token: Vec<super::token::RequestToken>,
					0x0A => fill_timeout: Option<u64>,
					0x20 => subscriber_priority: Option<u8>,
					0x22 => group_order: Option<GroupOrder>,
				);
				let authorization_token = super::token::single(authorization_token)?;

				(
					fetch_type,
					subscriber_priority,
					group_order,
					false,
					fill_timeout.is_some(),
					true,
					authorization_token,
				)
			}
			// Draft-22 names the track up front and moves the range into LOCATION_FILTER.
			_ => {
				let (namespace, track) = decode_track(buf)?;
				let track = Cow::Borrowed(track);
				decode_params!(buf, version,
					0x03 => authorization_token: Vec<super::token::RequestToken>,
					0x0A => fill_timeout: Option<u64>,
					0x20 => subscriber_priority: Option<u8>,
					0x21 => filter: Option<Filter>,
					0x22 => group_order: Option<GroupOrder>,
					0x25 => subgroup_filter: Vec<Opaque>,
					0x26 => object_id_filter: Vec<Opaque>,
					0x27 => priority_filter: Vec<Opaque>,
					0x28 => object_property_filter: Vec<Opaque>,
					0x35 => include_properties: Option<bool>,
				);
				let authorization_token = super::token::single(authorization_token)?;
				let range_filters = [
					subgroup_filter,
					object_id_filter,
					priority_filter,
					object_property_filter,
				]
				.iter()
				.any(|filter| !filter.is_empty());

				let fetch_type = FetchType::Filtered {
					namespace,
					track,
					// An absent LOCATION_FILTER fetches the whole track.
					filter: filter.unwrap_or(Filter::Unfiltered),
				};
				(
					fetch_type,
					subscriber_priority,
					group_order,
					range_filters,
					fill_timeout.is_some(),
					// Defaults to 1, so an absent parameter means the requester wants them.
					include_properties.unwrap_or(true),
					authorization_token,
				)
			}
		};

		Ok(Self {
			authorization_token,
			request_id,
			subscriber_priority: subscriber_priority.unwrap_or(super::priority::DEFAULT_WIRE),
			// No preference: the publisher picks the order.
			group_order: group_order.unwrap_or(GroupOrder::Any),
			fetch_type,
			range_filters,
			fill_timeout,
			properties_wanted,
		})
	}
}

/// The answer to a FETCH: the FETCH_OK message (0x18) through draft-22, and a REQUEST_OK
/// (0x07) from draft-23 on, which the draft still calls FETCH_OK (section 9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOk {
	/// Through draft-22 only: draft-23 has no such field.
	pub end_of_track: bool,
	/// Draft 18 uses the last object plus one, or Object 0 for the whole End Group;
	/// draft 22 uses an inclusive End Location. Draft-23 has no such field: the answer ends
	/// at [`Self::largest`] when that is set, and at the requested End Location otherwise
	/// (section 3.2), so a decoded one holds [`Self::largest`] or a zero placeholder here.
	pub end_location: Location,
	/// Draft-23's LARGEST_OBJECT parameter: the track's Largest Object, a MUST when it is
	/// within the requested range, where the answer then ends (section 3.2). Not on the
	/// wire before draft-23.
	pub largest: Option<Location>,
	/// The track's properties, as SUBSCRIBE_OK carries them.
	pub properties: super::Properties,
}

impl FetchOk {
	/// The message type answering a FETCH: its own FETCH_OK through draft-22, and
	/// REQUEST_OK from draft-23 on, where 0x18 is reserved (section 9).
	pub fn id(version: Version) -> u64 {
		match Self::is_request_ok(version) {
			true => super::RequestOk::ID,
			false => Self::ID,
		}
	}

	fn is_request_ok(version: Version) -> bool {
		!matches!(version, Version::Draft18 | Version::Draft20 | Version::Draft22)
	}
}

impl<'a> Message<'a> for FetchOk {
	const ID: u64 = 0x18;

	fn wire_id(version: Version) -> u64 {
		Self::id(version)
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if Self::is_request_ok(version) {
			// REQUEST_OK: the parameters, then the Track Properties to the end of the message.
			encode_params!(w, version, 0x09 => self.largest);
			self.properties.encode(w, version)?;
			return Ok(());
		}
		// GROUP_ORDER is not a legal FETCH_OK parameter; the order of the response is
		// whatever the FETCH asked for.
		w.bool(self.end_of_track);
		self.end_location.encode(w, version)?;
		encode_params!(w, version,);
		// Track Properties are the final field, so nothing may follow.
		self.properties.encode(w, version)?;
		Ok(())
	}

	fn decode_msg(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if Self::is_request_ok(version) {
			// EXPIRES is read and ignored, like SUBSCRIBE_OK's.
			decode_params!(buf, version,
				0x08 => _expires: Option<u64>,
				0x09 => largest: Option<Location>,
			);
			let properties = super::Properties::decode(buf, version)?;
			return Ok(Self {
				end_of_track: false,
				end_location: largest.unwrap_or(Location { group: 0, object: 0 }),
				largest,
				properties,
			});
		}
		let end_of_track = buf.bool()?;
		let end_location = Location::decode(buf, version)?;
		// FETCH_OK lists no parameters, so any closes the session.
		decode_params!(buf, version,);
		// The timescale is read but not surfaced yet: a fetched object without its
		// own units arrives untimed.
		let properties = super::Properties::decode(buf, version)?;

		Ok(Self {
			end_of_track,
			end_location,
			largest: None,
			properties,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchHeader {
	pub request_id: RequestId,
}

impl FetchHeader {
	pub const TYPE: u64 = 0x5;
}

impl Encode<Version> for FetchHeader {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		self.request_id.encode(w, version)?;
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for FetchHeader {
	fn decode(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let request_id = RequestId::decode(buf, version)?;
		Ok(Self { request_id })
	}
}

/// The bits of an Object's Serialization Flags (draft-22 section 11.4).
mod flag {
	/// The two low bits, which spell the Subgroup ID rather than a presence bit.
	pub const SUBGROUP: u64 = 0x03;
	pub const OBJECT_ID: u64 = 0x04;
	pub const GROUP_ID: u64 = 0x08;
	pub const PRIORITY: u64 = 0x10;
	pub const PROPERTIES: u64 = 0x20;
	/// The object was published as a datagram, so it has no Subgroup ID at all and the
	/// two low bits mean nothing.
	pub const DATAGRAM: u64 = 0x40;
}

/// How an Object on a fetch stream names its Subgroup ID: the two low bits of the
/// Serialization Flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FetchSubgroup {
	/// Subgroup zero.
	#[default]
	Zero,
	/// The prior Object's Subgroup ID.
	Prior,
	/// One past the prior Object's Subgroup ID.
	PriorPlusOne,
	/// Spelled out on the wire.
	Explicit(u64),
	/// A datagram Object, which has no Subgroup ID.
	Datagram,
}

/// One Object on a fetch stream, from its Serialization Flags through its Properties
/// (draft-22 section 11.4).
///
/// The Object Payload Length and payload follow on the wire; they are streamed by the
/// caller rather than buffered here, which is what keeps a large frame off the heap twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchObject {
	/// An Object. A field is on the wire only when its flag says so, and an absent one
	/// inherits from the prior Object on the stream.
	Object {
		/// How the Subgroup ID is spelled.
		subgroup: FetchSubgroup,

		/// The Group ID Delta. On the first Object this is the absolute Group ID; on any
		/// later one it names a *different* group (the prior one plus or minus the delta
		/// plus one, by group order).
		group: Option<u64>,

		/// The Object ID Delta. Absolute when `group` is present, otherwise added to the
		/// prior Object ID. Absent means the prior ID plus one.
		object: Option<u64>,

		/// The Publisher Priority, absent when it repeats the prior Object's.
		priority: Option<u8>,

		/// The Object Properties block, which carries the Timestamp.
		properties: Option<Vec<u8>>,
	},

	/// An End of Range marker: every Location between the prior Object and this one,
	/// inclusive, does not exist (`0x8C`), is unknown (`0x10C`), or timed out (`0x20C`,
	/// from draft-20). Draft-23 adds Gone (`0x40C`).
	///
	/// Through draft-22 the two fields are the Location itself. Draft-23 (section 11.4.2.1)
	/// encodes them against the prior Object or indicator, as deltas.
	EndOfRange {
		/// The raw Serialization Flags, which is which of them it is.
		reason: u64,
		/// The Group ID, or from draft-23 the Group ID Delta.
		group: u64,
		/// The Object ID, or from draft-23 the Object ID Delta.
		object: u64,
	},

	/// Draft-23 only (section 11.4.2.2): the prior Object is the last in its Group, or with
	/// `track` the last in the Track, which ends its Group too. No field follows.
	EndOfGroup {
		/// End of Track (`0x81`) rather than End of Group (`0x80`).
		track: bool,
	},
}

impl FetchObject {
	/// The largest Object ID, covering the whole group in an inclusive End Location.
	pub(super) const WHOLE_GROUP: u64 = (1 << 62) - 1;

	/// End of Non-Existent Range: the Locations it closes were never produced.
	pub(super) const END_OF_NON_EXISTENT_RANGE: u64 = 0x8C;

	/// End of Unknown Range: whether the Locations it closes were produced is not known here.
	pub(super) const END_OF_UNKNOWN_RANGE: u64 = 0x10C;

	/// End of Timed-Out Range, from draft-20 on: the FILL_TIMEOUT ran out before they arrived.
	const END_OF_TIMED_OUT_RANGE: u64 = 0x20C;

	/// End of Gone Range, from draft-23 on.
	const END_OF_GONE_RANGE: u64 = 0x40C;

	/// The Serialization Flags value for End of Group, from draft-23 on.
	const END_OF_GROUP: u64 = 0x80;

	/// The Serialization Flags value for End of Track, from draft-23 on.
	const END_OF_TRACK: u64 = 0x81;

	/// Whether `flags` is an End of Range marker the draft defines, instead of an Object.
	fn is_end_of_range(flags: u64, version: Version) -> bool {
		match flags {
			Self::END_OF_NON_EXISTENT_RANGE | Self::END_OF_UNKNOWN_RANGE => true,
			Self::END_OF_TIMED_OUT_RANGE => !matches!(version, Version::Draft18),
			Self::END_OF_GONE_RANGE => Self::has_group_end(version),
			_ => false,
		}
	}

	/// Whether the draft has the End of Group, End of Track and End of Gone Range indicators
	/// (draft-23 section 11.4.1). Earlier drafts refuse them like any other unnamed value.
	pub(super) fn has_group_end(version: Version) -> bool {
		!matches!(version, Version::Draft18 | Version::Draft20 | Version::Draft22)
	}

	/// How far past its own value an Object ID Delta reaches within a group. Through
	/// draft-22 the Object ID is the prior one plus the delta. Draft-23 (section 11.4.1)
	/// adds two, so a delta is only sent for a gap and zero skips one Object.
	pub(super) fn object_delta_bias(version: Version) -> u64 {
		match version {
			Version::Draft18 | Version::Draft20 | Version::Draft22 => 0,
			_ => 2,
		}
	}
}

impl Encode<Version> for FetchObject {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match self {
			Self::EndOfRange { reason, group, object } => {
				if !Self::is_end_of_range(*reason, version) {
					return Err(EncodeError::InvalidState);
				}
				w.varint(*reason)?;
				w.varint(*group)?;
				w.varint(*object)?;
			}
			Self::EndOfGroup { track } => {
				if !Self::has_group_end(version) {
					return Err(EncodeError::InvalidState);
				}
				w.varint(match track {
					true => Self::END_OF_TRACK,
					false => Self::END_OF_GROUP,
				})?;
			}
			Self::Object {
				subgroup,
				group,
				object,
				priority,
				properties,
			} => {
				let mut flags = match subgroup {
					FetchSubgroup::Zero => 0,
					FetchSubgroup::Prior => 1,
					FetchSubgroup::PriorPlusOne => 2,
					FetchSubgroup::Explicit(_) => 3,
					FetchSubgroup::Datagram => flag::DATAGRAM,
				};
				if group.is_some() {
					flags |= flag::GROUP_ID;
				}
				if object.is_some() {
					flags |= flag::OBJECT_ID;
				}
				if priority.is_some() {
					flags |= flag::PRIORITY;
				}
				if properties.is_some() {
					flags |= flag::PROPERTIES;
				}
				w.varint(flags)?;

				if let Some(group) = group {
					w.varint(*group)?;
				}
				if let FetchSubgroup::Explicit(subgroup) = subgroup {
					w.varint(*subgroup)?;
				}
				if let Some(object) = object {
					w.varint(*object)?;
				}
				if let Some(priority) = priority {
					w.u8(*priority);
				}
				if let Some(properties) = properties {
					w.bytes(properties)?;
				}
			}
		}
		Ok(())
	}
}

impl<'a> Decode<'a, Version> for FetchObject {
	fn decode(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let flags = buf.varint()?;

		// Anything at or above 128 is a named value rather than a set of flags. Each
		// draft defines its own End of Range markers, and draft-23 adds the two that end a
		// Group or the Track.
		if flags >= 0x80 {
			if Self::has_group_end(version) && (flags == Self::END_OF_GROUP || flags == Self::END_OF_TRACK) {
				return Ok(Self::EndOfGroup {
					track: flags == Self::END_OF_TRACK,
				});
			}
			if !Self::is_end_of_range(flags, version) {
				return Err(DecodeError::InvalidValue);
			}
			return Ok(Self::EndOfRange {
				reason: flags,
				group: buf.varint()?,
				object: buf.varint()?,
			});
		}

		// Wire order: Group ID Delta, Subgroup ID, Object ID Delta, Priority, Properties.
		let group = match flags & flag::GROUP_ID != 0 {
			true => Some(buf.varint()?),
			false => None,
		};

		let subgroup = match flags & flag::DATAGRAM != 0 {
			true => FetchSubgroup::Datagram,
			false => match flags & flag::SUBGROUP {
				0 => FetchSubgroup::Zero,
				1 => FetchSubgroup::Prior,
				2 => FetchSubgroup::PriorPlusOne,
				_ => FetchSubgroup::Explicit(buf.varint()?),
			},
		};

		let object = match flags & flag::OBJECT_ID != 0 {
			true => Some(buf.varint()?),
			false => None,
		};

		let priority = match flags & flag::PRIORITY != 0 {
			true => Some(buf.u8()?),
			false => None,
		};

		let properties = match flags & flag::PROPERTIES != 0 {
			true => {
				let super::group::ObjectExtensionsLength(size) =
					super::group::ObjectExtensionsLength::decode(buf, version)?;
				Some(buf.slice(size)?.to_vec())
			}
			false => None,
		};

		Ok(Self::Object {
			subgroup,
			group,
			object,
			priority,
			properties,
		})
	}
}

#[cfg(test)]
mod tests;

/// The Object serialization on a fetch stream (draft-22 section 11.4), which a fill's
/// head arrives on.
#[cfg(test)]
mod object_tests;

#[cfg(test)]
mod cache_duration_tests;
