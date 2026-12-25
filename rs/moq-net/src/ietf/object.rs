use bytes::Bytes;

use super::Version;
use crate::{
	Error,
	coding::{Decoder, Encoder},
	model::object::{Properties, Property, Value},
};

/// Draft-22 assigns property 0x06 to SUBGROUP_DELIVERY_TIMEOUT.
pub(crate) fn has_delivery_timeout(version: Version) -> bool {
	!matches!(version, Version::Draft18)
}

/// Object status: no object at or past this location in the group exists.
pub(crate) const END_OF_GROUP: u64 = 0x3;
/// Object status: no object at or past this location exists (every implemented draft).
pub(crate) const END_OF_TRACK: u64 = 0x4;

/// Object property: how many Group IDs just below this object's never exist.
const PRIOR_GROUP_ID_GAP: u64 = 0x3c;
/// Object property: how many Object IDs just below this object's never exist.
const PRIOR_OBJECT_ID_GAP: u64 = 0x3e;
/// Object property (draft-lcurley-moq-timestamp): subtracted from `Group ID + Object ID`
/// when consecutive objects share a decode timestamp (`dts = Group ID + Object ID - tie`).
pub(crate) const TIMESTAMP_TIE: u64 = 0x40B72;
/// An empty normal object at the declared end of a timed group.
const GROUP_FIN: u64 = 0x40B74;

/// Compute the wire `(object_id, timestamp_tie)` for a frame at `dts` in group `group_id`
/// following `prior` (the previous frame's Object ID, if any), per draft-lcurley-moq-timestamp.
///
/// Always satisfies `group_id + object_id - tie == dts` (modulo u64 saturation) and strictly
/// increasing Object IDs within the group.
pub(crate) const fn timestamp_object_id(group_id: u64, prior: Option<u64>, dts: u64) -> (u64, u64) {
	let min_oid = match prior {
		None => 0,
		Some(prev) => prev.saturating_add(1),
	};
	let desired = dts.saturating_sub(group_id);
	let oid = if desired > min_oid { desired } else { min_oid };
	let tie = group_id.saturating_add(oid).saturating_sub(dts);
	(oid, tie)
}

/// Whether the Object Status `status` is defined, 0 being Normal.
pub(crate) fn status_defined(status: u64) -> bool {
	matches!(status, 0 | END_OF_GROUP | END_OF_TRACK)
}

/// Refuse properties on a status object, such as END_OF_GROUP, which may not carry any.
#[cfg(feature = "async")]
pub(super) fn check_status(properties: &Properties) -> Result<(), Error> {
	match properties.is_empty() {
		true => Ok(()),
		false => Err(Error::Session(crate::SessionError::ProtocolViolation)),
	}
}

pub(crate) struct Decoded {
	pub properties: Properties,
	/// The Prior Object ID Gap.
	pub gap: Option<u64>,
	/// The Prior Group ID Gap, which also stays in the block.
	pub group_gap: Option<u64>,
	pub inflated: Option<u64>,
	/// The Timestamp Tie (`0x40B72`), which also stays in the block.
	pub tie: Option<u64>,
	pub group_fin: bool,
}

/// The largest properties block an object may carry, which a relay forwards unchanged.
pub(crate) const MAX_BLOCK: usize = super::group::MAX_OBJECT_EXTENSIONS;

struct List {
	/// In arrival order. Values borrow the input.
	values: Vec<Property>,
	gap: Option<u64>,
	group_gap: Option<u64>,
	inflated: Option<u64>,
	sealed_inflated: Option<u64>,
	tie: Option<u64>,
	group_fin: Option<u64>,
	immutable: bool,
}

/// Parse a property list, `immutable` when it is the one Immutable Properties holds.
fn list(data: &Bytes, version: Version, immutable: bool) -> Result<List, Error> {
	let mut decoder = Decoder::new(data, version.into());
	let mut result = List {
		values: Vec::new(),
		gap: None,
		group_gap: None,
		inflated: None,
		sealed_inflated: None,
		tie: None,
		group_fin: None,
		immutable: false,
	};
	let mut previous = 0u64;
	while !decoder.is_empty() {
		let key = decoder.varint()?;
		let id = previous.checked_add(key).ok_or(Error::MalformedTrack)?;
		previous = id;
		let value = if id % 2 == 0 {
			let value = decoder.varint()?;
			let repeated = match id {
				PRIOR_OBJECT_ID_GAP => result.gap.replace(value).is_some(),
				PRIOR_GROUP_ID_GAP => result.group_gap.replace(value).is_some(),
				super::flate::INFLATED => result.inflated.replace(value).is_some(),
				TIMESTAMP_TIE => result.tie.replace(value).is_some(),
				GROUP_FIN => value != 0 || result.group_fin.replace(value).is_some(),
				_ => false,
			};
			if repeated {
				return Err(Error::MalformedTrack);
			}
			Value::Int(value)
		} else {
			let bytes = decoder.bytes()?;
			if bytes.len() > u16::MAX as usize {
				return Err(Error::MalformedTrack);
			}
			let bytes = data.slice_ref(bytes);
			if id == 0x0b {
				if immutable || std::mem::replace(&mut result.immutable, true) {
					return Err(Error::MalformedTrack);
				}
				let nested = list(&bytes, version, true).map_err(|_| Error::MalformedTrack)?;
				result.sealed_inflated = nested.inflated;
				// Each appears once, inside the Immutable Properties or outside them.
				for (outer, inner) in [
					(&mut result.inflated, nested.inflated),
					(&mut result.gap, nested.gap),
					(&mut result.group_gap, nested.group_gap),
					(&mut result.tie, nested.tie),
					(&mut result.group_fin, nested.group_fin),
				] {
					if let Some(value) = inner
						&& outer.replace(value).is_some()
					{
						return Err(Error::MalformedTrack);
					}
				}
			}
			Value::Bytes(bytes)
		};
		result.values.push(Property { id, value });
	}
	Ok(result)
}

/// Serialize `values` as `version` does, in ascending ID order. Equal IDs keep their order.
fn serialize<'a>(values: impl IntoIterator<Item = &'a Property>, version: Version) -> Result<Vec<u8>, Error> {
	let mut sorted: Vec<_> = values.into_iter().collect();
	sorted.sort_by_key(|property| property.id);
	let mut out = Vec::new();
	let mut encoder = Encoder::new(&mut out, version.into());
	let mut previous = 0;
	for property in sorted {
		encoder.varint(property.id - previous)?;
		previous = property.id;
		match &property.value {
			Value::Int(value) => encoder.varint(*value)?,
			Value::Bytes(value) => encoder.bytes(value)?,
		}
	}
	Ok(out)
}

/// A locally declared end uses the same Object ID assignment as the preceding frames.
pub(crate) fn group_fin(
	start: u64,
	prior: Option<u64>,
	end: u64,
	version: Version,
	gap: Option<u64>,
) -> Result<crate::model::object::Fields, Error> {
	let (id, tie) = timestamp_object_id(start, prior, end);
	let mut values = Vec::with_capacity(3);
	if let Some(gap) = gap {
		values.push(Property {
			id: PRIOR_GROUP_ID_GAP,
			value: Value::Int(gap),
		});
	}
	if tie > 0 {
		values.push(Property {
			id: TIMESTAMP_TIE,
			value: Value::Int(tie),
		});
	}
	values.push(Property {
		id: GROUP_FIN,
		value: Value::Int(0),
	});
	Ok(crate::model::object::Fields {
		id,
		properties: Properties {
			block: block(&values, version)?,
		},
	})
}

/// The properties our own object carries: an optional Prior Group ID Gap and/or Timestamp Tie.
pub(crate) fn own_properties(group_gap: Option<u64>, tie: Option<u64>, version: Version) -> Result<Vec<u8>, Error> {
	let mut values = Vec::with_capacity(2);
	if let Some(gap) = group_gap {
		values.push(Property {
			id: PRIOR_GROUP_ID_GAP,
			value: Value::Int(gap),
		});
	}
	if let Some(tie) = tie.filter(|&tie| tie > 0) {
		values.push(Property {
			id: TIMESTAMP_TIE,
			value: Value::Int(tie),
		});
	}
	if values.is_empty() {
		return Ok(Vec::new());
	}
	serialize(&values, version)
}

/// Encode `values` as the block of an object whose properties arrived on `version`, or
/// `None` without any.
///
/// Sorting a delta-encoded list, which arrives ascending, never grows it, so the block
/// fits wherever the publisher's list did.
pub(crate) fn block(values: &[Property], version: Version) -> Result<Option<crate::model::object::Block>, Error> {
	if values.is_empty() {
		return Ok(None);
	}
	Ok(Some(crate::model::object::Block {
		bytes: serialize(values, version)?.into(),
		immutable: values.iter().any(|property| property.id == 0x0b),
	}))
}

/// What a received [`Block`](crate::model::object::Block) holds beside its bytes.
pub(crate) struct Checked {
	pub fin_tie: Option<u64>,
	pub immutable: bool,
	pub gap: Option<u64>,
}

/// Validate a block a `version` publisher published, as moq-transport ingress validates a
/// list.
///
/// An empty block is malformed, since it is sent as none. Absolute IDs must ascend, as
/// delta ones do, since egress may forward the block unchanged; Immutable Properties stay
/// as the publisher sent them.
pub(crate) fn check(bytes: &Bytes, version: Version) -> Result<Checked, Error> {
	if bytes.is_empty() || bytes.len() > MAX_BLOCK {
		return Err(Error::MalformedTrack);
	}
	let parsed = list(bytes, version, false)?;
	if !parsed.values.is_sorted_by_key(|property| property.id) {
		return Err(Error::MalformedTrack);
	}
	Ok(Checked {
		fin_tie: parsed.group_fin.map(|_| parsed.tie.unwrap_or(0)),
		immutable: parsed.immutable,
		gap: parsed.gap,
	})
}

/// Restate an object's known size declaration, preserving sealed declarations verbatim.
pub(super) fn compression(data: Vec<u8>, version: Version, inflated: Option<u64>) -> Result<Vec<u8>, Error> {
	if data.is_empty() && inflated.is_none() {
		return Ok(data);
	}
	let mut parsed = list(&Bytes::from(data), version, false)?;
	if let Some(sealed) = parsed.sealed_inflated {
		return match inflated == Some(sealed) {
			true => serialize(&parsed.values, version),
			false => Err(Error::Stream(crate::StreamError::NotSupported)),
		};
	}
	parsed.values.retain(|p| p.id != super::flate::INFLATED);
	if let Some(size) = inflated {
		parsed.values.push(Property {
			id: super::flate::INFLATED,
			value: Value::Int(size),
		});
	}
	let out = serialize(&parsed.values, version)?;
	if out.len() > MAX_BLOCK {
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	Ok(out)
}

/// A compressed frame must declare its inflated size; a plain frame must not.
pub(super) fn inflated(size: Option<u64>, compressed: bool) -> Result<Option<u64>, Error> {
	if size.is_some() != compressed {
		return Err(Error::MalformedTrack);
	}
	Ok(size)
}

/// Every property a block from a `version` publisher holds, decoded, for tests to inspect.
#[cfg(test)]
pub(crate) fn listed(properties: &Properties, version: Version) -> Vec<Property> {
	properties
		.block
		.as_ref()
		.map_or_else(Vec::new, |block| values(block, version).unwrap())
}

/// Decode the properties of a block from a `version` publisher, whose values borrow its bytes.
fn values(block: &crate::model::object::Block, version: Version) -> Result<Vec<Property>, Error> {
	Ok(list(&block.bytes, version, false)?.values)
}

/// Read an object's property list. Every property but the inflated size, which the frame
/// holds, stays in the block, a Timestamp included: nothing reads time from an object.
pub(crate) fn read(data: &Bytes, version: Version) -> Result<Decoded, Error> {
	decode(data, version, true)
}

/// Read the property list of an object without a frame, such as an END_OF_GROUP status.
pub(crate) fn unframed(data: &Bytes, version: Version) -> Result<Properties, Error> {
	let decoded = decode(data, version, false)?;
	if decoded.inflated.is_some() {
		return Err(Error::MalformedTrack);
	}
	Ok(decoded.properties)
}

fn decode(data: &Bytes, version: Version, framed: bool) -> Result<Decoded, Error> {
	let mut parsed = list(data, version, false)?;
	if framed {
		parsed.values.retain(|p| p.id != super::flate::INFLATED);
	}
	let properties = Properties {
		block: block(&parsed.values, version)?,
	};
	if properties.heap() > MAX_BLOCK as u64 {
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	Ok(Decoded {
		properties,
		gap: parsed.gap,
		group_gap: parsed.group_gap,
		inflated: parsed.inflated,
		tie: parsed.tie,
		group_fin: parsed.group_fin.is_some(),
	})
}

/// Serialize relayed properties for `version`.
///
/// `source` is the draft the track's publisher spoke, which serialized the block. A track
/// without one carries no properties.
pub(crate) fn write(properties: &Properties, source: Option<Version>, version: Version) -> Result<Vec<u8>, Error> {
	let Some(block) = &properties.block else {
		return Ok(Vec::new());
	};
	let source = source.ok_or(Error::MalformedTrack)?;
	// Between draft-18 and draft-22, forwarding 0x06 would give it a different meaning.
	// A mutable one is dropped; a sealed one is refused.
	if has_delivery_timeout(source) == has_delivery_timeout(version) {
		// The common case: the block is already what this draft would send.
		return Ok(block.bytes.to_vec());
	}
	let values = values(block, source)?;
	if sealed_key(&values, source, 0x06)? {
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	let out = serialize(values.iter().filter(|property| property.id != 0x06), version)?;
	// Another draft's varints can be wider, so a block re-encoded for it may not fit:
	// refused, as the receiver would refuse it.
	if out.len() > MAX_BLOCK {
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	Ok(out)
}

/// Like [`write`], additionally rewriting or stripping `TIMESTAMP_TIE` (`0x40B72`) for an object
/// whose Object ID this node derived rather than relayed, so the source's tie may not hold.
///
/// `tie = None` keeps the block as [`write`] does; `tie = Some(new_tie)` strips any existing
/// mutable `TIMESTAMP_TIE` (refusing if sealed in `0x0b`) and inserts `new_tie` if `Some`.
pub(crate) fn write_with_tie(
	properties: &Properties,
	source: Option<Version>,
	version: Version,
	tie: Option<Option<u64>>,
) -> Result<Vec<u8>, Error> {
	let Some(new_tie) = tie else {
		return write(properties, source, version);
	};
	let Some(block) = &properties.block else {
		return own_properties(None, new_tie, version);
	};
	let source = source.ok_or(Error::MalformedTrack)?;
	let mut props = values(block, source)?;
	let drop_delivery_timeout = has_delivery_timeout(source) != has_delivery_timeout(version);
	if drop_delivery_timeout && sealed_key(&props, source, 0x06)? {
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	if sealed_key(&props, source, TIMESTAMP_TIE)? || sealed_key(&props, source, PRIOR_OBJECT_ID_GAP)? {
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	props.retain(|p| p.id != TIMESTAMP_TIE && p.id != PRIOR_OBJECT_ID_GAP && (!drop_delivery_timeout || p.id != 0x06));
	if let Some(tie_val) = new_tie.filter(|v| *v > 0) {
		props.push(Property {
			id: TIMESTAMP_TIE,
			value: Value::Int(tie_val),
		});
		props.sort_by_key(|p| p.id);
	}
	let out = serialize(&props, version)?;
	if out.len() > MAX_BLOCK {
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	Ok(out)
}

/// Whether the immutable block among `values` holds a property with `id`.
fn sealed_key(values: &[Property], version: Version, id: u64) -> Result<bool, Error> {
	let Some(sealed) = values.iter().find(|property| property.id == 0x0b) else {
		return Ok(false);
	};
	let Value::Bytes(bytes) = &sealed.value else {
		return Err(Error::MalformedTrack);
	};
	let nested = list(bytes, version, true)?;
	Ok(nested.values.iter().any(|property| property.id == id))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod compression_tests;

#[cfg(test)]
mod registry;
