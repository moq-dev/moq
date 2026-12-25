/// Track Properties: relay-visible metadata attached to tracks.
///
/// SUBSCRIBE_OK, PUBLISH, and FETCH_OK carry Track Properties.
/// They appear after the message parameters as a key of Key-Value-Pairs
/// (same delta-encoded format) until the end of the message.
///
/// Unlike Message Parameters which have a count prefix, Track Properties
/// have no count and are read until the end of the message payload.
///
/// MAX_CACHE_DURATION, TIMESCALE, DEFAULT_PUBLISHER_PRIORITY, DEFAULT_PUBLISHER_GROUP_ORDER,
/// DYNAMIC_GROUPS, and COMPRESSION are understood; the rest are kept so a relay can forward them.
use std::time::Duration;

use bytes::Bytes;

use crate::Timescale;
use crate::coding::{DecodeError, Decoder, EncodeError, Encoder};
use crate::model::object::{Property, TrackProperties, Value};

use super::{GroupOrder, Version};

/// The most Track Properties a message may carry, which also bounds what a relay forwards.
pub(crate) const MAX_PROPERTIES: u64 = 64;
/// Maximum byte value length per spec Section 1.4.3.
const MAX_KVP_VALUE_LEN: usize = (1 << 16) - 1;

/// MAX_CACHE_DURATION (0x04): how long a relay may serve an object from its cache.
const MAX_CACHE_DURATION: u64 = 0x04;

/// ID_TIMESCALE (0x40B70), from draft-lcurley-moq-timestamp.
///
/// Track scope: it declares the units of the track's Group IDs and Object IDs (`dts =
/// Group ID + Object ID - TIMESTAMP_TIE`), and its presence is what opts the track into
/// transport timestamps. Distinct from LOC's TIMESCALE (0x08), which passes through opaquely.
pub(super) const TIMESCALE: u64 = 0x40B70;

/// DEFAULT_PUBLISHER_GROUP_ORDER (0x22), the publisher's delivery preference for the track.
///
/// It shares its number with the GROUP_ORDER *message parameter*, which is a different
/// registry: that one is only legal in SUBSCRIBE, PUBLISH_OK, and FETCH, where the
/// subscriber states its own preference.
const DEFAULT_PUBLISHER_PRIORITY: u64 = 0x0e;
const DEFAULT_PUBLISHER_GROUP_ORDER: u64 = 0x22;

/// DYNAMIC_GROUPS (0x30): a subscriber may ask the original publisher for a new group with
/// NEW_GROUP_REQUEST.
const DYNAMIC_GROUPS: u64 = 0x30;

/// Immutable Properties (0x0b): Key-Value-Pairs the original publisher sealed, which a
/// processor searches like the mutable list.
const IMMUTABLE: u64 = 0x0b;

/// The Track Properties block carried at the end of SUBSCRIBE_OK, PUBLISH, and FETCH_OK.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Properties {
	/// The publisher's max age; omission sets no publisher limit.
	pub max_cache_duration: Option<Duration>,

	/// The track's Timescale, which declares the units of every object Timestamp on it.
	///
	/// `None` declares no timeline, so the subscriber times objects by arrival.
	pub timescale: Option<Timescale>,

	/// Publisher priority for groups whose header omits it. Draft-22 section 10.4
	/// assigns property 0x0e and defaults to wire priority 128 when absent.
	pub priority: Option<u8>,

	/// The publisher's preference for prioritizing groups within a subscription.
	///
	/// `None` means the draft default, Ascending.
	pub group_order: Option<GroupOrder>,

	/// Whether the track takes NEW_GROUP_REQUEST (DYNAMIC_GROUPS = 1), mutable or sealed.
	pub dynamic_groups: bool,

	/// Whether each subgroup carries the negotiated group-scoped DEFLATE codec.
	pub compress: bool,

	/// Everything else, Immutable Properties included, forwarded as the publisher sent it,
	/// serialized as the message's draft serializes them.
	pub(crate) unknown: Vec<Property>,
}

impl Properties {
	/// The properties a relay states for a track it serves, from the `info` it acts on.
	///
	/// We serve the newest group first by default, matching moq-lite.
	///
	/// The max age is never stated: ours expires only superseded groups, while
	/// MAX_CACHE_DURATION expires every object, the newest included, so any value would
	/// make a conformant relay drop a long-lived group such as a catalog.
	pub(crate) fn restated(info: &crate::track::Info) -> Self {
		Self {
			max_cache_duration: None,
			timescale: info.timescale,
			priority: Some(super::priority::to_wire(info.priority)),
			group_order: Some(GroupOrder::Descending),
			// A track opted in to refresh answers a NEW_GROUP_REQUEST as a join.
			dynamic_groups: info.refresh.enabled(),
			compress: info.compressed(),
			unknown: Vec::new(),
		}
	}

	/// Write the block, which is the final field of the message: no count and no length,
	/// so the caller must not append anything after it.
	///
	/// Properties are serialized in ascending order by type, delta-encoded.
	///
	/// A property the publisher sealed inside Immutable Properties travels there, so it is
	/// not restated in the mutable list.
	pub fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		let int = |id, value| Property {
			id,
			value: Value::Int(value),
		};
		let mut known = Vec::new();

		if let Some(age) = self.max_cache_duration {
			let millis = u64::try_from(age.as_millis()).map_err(|_| EncodeError::BoundsExceeded)?;
			known.push(int(MAX_CACHE_DURATION, millis));
		}
		if let Some(timescale) = self.timescale {
			known.push(int(TIMESCALE, u64::from(timescale)));
		}
		if let Some(priority) = self.priority {
			known.push(int(DEFAULT_PUBLISHER_PRIORITY, u64::from(priority)));
		}
		if let Some(group_order) = self.group_order {
			known.push(int(DEFAULT_PUBLISHER_GROUP_ORDER, u64::from(u8::from(group_order))));
		}

		// Omitted means 0, so only support is worth bytes.
		if self.dynamic_groups {
			known.push(int(DYNAMIC_GROUPS, 1));
		}

		if self.compress {
			known.push(int(super::flate::COMPRESSION, 1));
		}

		let mut properties: Vec<_> = known
			.iter()
			.filter(|property| !sealed_keys(&self.unknown, version).any(|id| id == property.id))
			.chain(&self.unknown)
			.collect();
		// Delta types require ascending order. Equal types keep the publisher's order.
		properties.sort_by_key(|property| property.id);

		let mut prev_type = 0;
		for property in properties {
			w.varint(property.id - prev_type)?;
			prev_type = property.id;
			match &property.value {
				Value::Int(value) => w.varint(*value)?,
				Value::Bytes(value) => w.bytes(value)?,
			}
		}

		Ok(())
	}

	/// Parse Track Properties from the remaining bytes of a message.
	///
	/// Track Properties use the same Key-Value-Pair encoding as parameters:
	/// delta-encoded types, even = varint value, odd = length-prefixed bytes.
	/// They have no count prefix. Read until the buffer is empty.
	///
	/// Unlike an unknown message parameter, an unknown property is kept rather than
	/// fatal, which is what lets a relay forward properties it does not implement.
	pub fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		let mut properties = Self::default();

		let mut prev_type: u64 = 0;
		let mut i: u64 = 0;
		let mut seen = Vec::new();

		while !r.is_empty() {
			if i >= MAX_PROPERTIES {
				return Err(DecodeError::TooMany);
			}

			let delta = r.varint()?;
			let abs = if i == 0 {
				delta
			} else {
				prev_type.checked_add(delta).ok_or(DecodeError::BoundsExceeded)?
			};
			prev_type = abs;
			i += 1;

			if abs % 2 == 0 {
				// Even type: single varint value
				let value = r.varint()?;
				if !properties.known(abs, value, &mut seen)? {
					properties.unknown.push(Property {
						id: abs,
						value: Value::Int(value),
					});
				}
			} else {
				// Odd type: length-prefixed bytes
				let len = usize::try_from(r.varint()?).map_err(|_| DecodeError::BoundsExceeded)?;
				if len > MAX_KVP_VALUE_LEN {
					return Err(DecodeError::BoundsExceeded);
				}
				let value = r.slice(len)?;
				if abs == IMMUTABLE {
					// A second block would leave the sealed list ambiguous.
					if immutable(&properties.unknown).is_some() {
						return Err(DecodeError::InvalidValue);
					}
					sealed(&mut Decoder::new(value, version.into()), &mut properties, &mut seen)?;
				}
				// A small kept property must not pin the message's larger buffer.
				properties.unknown.push(Property {
					id: abs,
					value: Value::Bytes(Bytes::copy_from_slice(value)),
				});
			}
		}

		Ok(properties)
	}

	/// Apply a property we understand, returning `false` for any other. Each holds one
	/// value and is searched in both lists, so a second occurrence, mutable or sealed, is
	/// malformed: forwarding the sealed one would contradict the one we act on.
	fn known(&mut self, id: u64, value: u64, seen: &mut Vec<u64>) -> Result<bool, DecodeError> {
		let seen_id = match id {
			MAX_CACHE_DURATION => {
				self.max_cache_duration = Some(Duration::from_millis(value));
				id
			}
			TIMESCALE => {
				// A zero timescale is invalid; treat it as no declaration rather than
				// failing the whole message over one property we could have ignored.
				self.timescale = Timescale::new(value).ok();
				TIMESCALE
			}
			DEFAULT_PUBLISHER_PRIORITY => {
				self.priority = Some(u8::try_from(value).map_err(|_| DecodeError::InvalidValue)?);
				id
			}
			DEFAULT_PUBLISHER_GROUP_ORDER => {
				// Only Ascending and Descending are defined: 0x0 has no "publisher
				// decides" meaning to fall back on.
				self.group_order = match value {
					1 => Some(GroupOrder::Ascending),
					2 => Some(GroupOrder::Descending),
					_ => return Err(DecodeError::InvalidValue),
				};
				id
			}
			DYNAMIC_GROUPS => {
				self.dynamic_groups = dynamic_groups(value)?;
				id
			}
			super::flate::COMPRESSION => {
				if value != 1 {
					return Err(DecodeError::InvalidValue);
				}
				self.compress = true;
				id
			}
			_ => return Ok(false),
		};
		if seen.contains(&seen_id) {
			return Err(DecodeError::InvalidValue);
		}
		seen.push(seen_id);
		Ok(true)
	}
}

/// The Track Properties moq-net applies itself, which a relay restates from the track's
/// info rather than forwarding the publisher's.
const UNDERSTOOD: [u64; 6] = [
	MAX_CACHE_DURATION,
	TIMESCALE,
	DEFAULT_PUBLISHER_PRIORITY,
	DEFAULT_PUBLISHER_GROUP_ORDER,
	DYNAMIC_GROUPS,
	super::flate::COMPRESSION,
];

/// Whether moq-net applies the Track Property `id` itself rather than forwarding it.
pub(crate) fn understood(id: u64) -> bool {
	UNDERSTOOD.contains(&id)
}

/// The most Track Properties a relay forwards, leaving room for every one it restates
/// within the [`MAX_PROPERTIES`] a message may carry.
pub(crate) const MAX_FORWARDED: usize = MAX_PROPERTIES as usize - UNDERSTOOD.len();

/// Leave room for SUBSCRIBE_OK's alias, parameter count, LARGEST_OBJECT key, length
/// and two IDs (TRACK_STATUS_OK omits the alias), plus a key and integer per restatement.
/// All drafts use the same varints. Inserting keys can only shrink existing deltas.
pub(crate) const MAX_FORWARDED_BYTES: usize =
	super::message::MAX_CONTROL_MESSAGE_SIZE - (6 + 2 * UNDERSTOOD.len()) * crate::coding::varint::MAX_LEN;

/// Check a Track Properties' Immutable Properties `block` from a `version` publisher, as
/// [`Properties::decode`] does.
pub(crate) fn check_immutable(block: &[u8], version: Version) -> Result<(), DecodeError> {
	sealed(
		&mut Decoder::new(block, version.into()),
		&mut Properties::default(),
		&mut Vec::new(),
	)
}

/// The Immutable Properties block among `values`.
fn immutable(values: &[Property]) -> Option<&Bytes> {
	values.iter().find_map(|property| match (property.id, &property.value) {
		(IMMUTABLE, Value::Bytes(block)) => Some(block),
		_ => None,
	})
}

/// The keys inside the Immutable Properties among `values`, serialized as `version` does.
///
/// Read from the block each time rather than held as a list, which could be many times its
/// size. Ingress checked the block, so a malformed key cannot occur and ends it.
fn sealed_keys(values: &[Property], version: Version) -> impl Iterator<Item = u64> + '_ {
	let mut r = immutable(values).map(|block| Decoder::new(block, version.into()));
	let mut id: u64 = 0;
	std::iter::from_fn(move || {
		let r = r.as_mut().filter(|r| !r.is_empty())?;
		id = id.checked_add(r.varint().ok()?)?;
		match id.is_multiple_of(2) {
			true => r.varint().ok().map(drop)?,
			false => r.bytes().ok().map(drop)?,
		}
		Some(id)
	})
}

/// Why ingress refuses a track's properties. Readers see either as
/// [`StreamError::NotSupported`](crate::StreamError::NotSupported); only moq-transport's
/// refusal tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
	/// A Mandatory Track Property this endpoint does not understand: UNSUPPORTED_EXTENSION.
	Extension,
	/// Properties egress could not restate or carry.
	Unsupported,
}

impl From<Refused> for crate::Error {
	fn from(_: Refused) -> Self {
		crate::Error::Stream(crate::StreamError::NotSupported)
	}
}

impl TrackProperties {
	/// The Immutable Properties block, serialized as [`Self::version`] does.
	pub(crate) fn immutable(&self) -> Option<&Bytes> {
		immutable(&self.values)
	}

	/// The keys inside Immutable Properties, which egress must not restate as mutable.
	pub(crate) fn sealed(&self) -> impl Iterator<Item = u64> + '_ {
		sealed_keys(&self.values, self.version)
	}

	/// Why a track carrying these beside `info` is neither processed nor forwarded, if it
	/// is not: every ingress, moq-transport or a relay hop, refuses it here.
	pub(crate) fn refused(&self, info: &crate::track::Info) -> Option<Refused> {
		if self.mandatory() {
			return Some(Refused::Extension);
		}
		// Egress forwards a sealed value in place of restating `info`, so the two must agree.
		if self.contradicts(&Properties::restated(info)) {
			return Some(Refused::Unsupported);
		}
		// Egress could not restate the track's info beside them without overflowing.
		if self.values.len() > MAX_FORWARDED {
			return Some(Refused::Unsupported);
		}
		// They must fit both a relay hop and the replies it serves.
		if !crate::lite::ietf::fits(self) {
			return Some(Refused::Unsupported);
		}
		None
	}

	/// Whether Immutable Properties seal a property we understand at another value than
	/// the `restated` one the relay acts on.
	fn contradicts(&self, restated: &Properties) -> bool {
		let Some(block) = self.immutable() else {
			return false;
		};
		let mut sealed = Properties::default();
		let mut seen = Vec::new();
		let r = &mut Decoder::new(block, self.version.into());
		// Ingress checked the block, so a malformed one cannot occur and is refused.
		if self::sealed(r, &mut sealed, &mut seen).is_err() {
			return true;
		}
		seen.into_iter().any(|id| match id {
			TIMESCALE => sealed.timescale != restated.timescale,
			DEFAULT_PUBLISHER_PRIORITY => sealed.priority != restated.priority,
			// Advisory: a relay serves its own order and cache lifetime, and forwards the
			// publisher's values as sent.
			MAX_CACHE_DURATION | DEFAULT_PUBLISHER_GROUP_ORDER => false,
			DYNAMIC_GROUPS => sealed.dynamic_groups != restated.dynamic_groups,
			super::flate::COMPRESSION => sealed.compress != restated.compress,
			_ => unreachable!("only the understood properties are seen"),
		})
	}

	/// Whether one is a Mandatory Track Property (0x4000-0x7FFF), which by definition is
	/// one moq-net does not understand: the track must be neither processed nor forwarded.
	fn mandatory(&self) -> bool {
		const MANDATORY: std::ops::RangeInclusive<u64> = 0x4000..=0x7fff;
		self.values.iter().any(|property| MANDATORY.contains(&property.id))
			|| self.sealed().any(|id| MANDATORY.contains(&id))
	}
}

/// A DYNAMIC_GROUPS value, which is a boolean: anything but 0 or 1 is malformed.
pub(super) fn dynamic_groups(value: u64) -> Result<bool, DecodeError> {
	match value {
		0 => Ok(false),
		1 => Ok(true),
		_ => Err(DecodeError::InvalidValue),
	}
}

/// Check the keys inside an Immutable Properties value, applying the ones we understand,
/// which the draft makes a processor search too. Its pairs are delta-encoded like the outer
/// list, and nesting another Immutable Properties makes the track malformed.
fn sealed(r: &mut Decoder<'_>, properties: &mut Properties, seen: &mut Vec<u64>) -> Result<(), DecodeError> {
	let mut id: u64 = 0;
	while !r.is_empty() {
		id = id.checked_add(r.varint()?).ok_or(DecodeError::BoundsExceeded)?;
		if id.is_multiple_of(2) {
			properties.known(id, r.varint()?, seen)?;
		} else {
			if id == IMMUTABLE {
				return Err(DecodeError::InvalidValue);
			}
			r.bytes()?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod registry;
