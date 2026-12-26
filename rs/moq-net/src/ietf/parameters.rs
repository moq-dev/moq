use crate::coding::*;

use super::Location;
use super::Version;

const MAX_PARAMS: u64 = 64;
/// Maximum byte value length in Key-Value-Pairs per spec Section 1.4.3.
const MAX_KVP_VALUE_LEN: usize = (1 << 16) - 1;

// ---- Setup Parameters (used in CLIENT_SETUP/SERVER_SETUP) ----

#[derive(Debug, Copy, Clone, Eq, Hash, PartialEq)]
pub enum ParameterVarInt {
	MaxAuthTokenCacheSize,
	/// MAX_REQUEST_UPDATES, added in draft-22.
	MaxRequestUpdates,
	/// HOP_ID, from the MoQ Cluster extension.
	HopId,
	/// RELAY_COST, from the MoQ Cluster extension.
	RelayCost,
	/// SOLICIT, from the MoQ Solicit extension.
	Solicit,
	/// HIDDEN, from the MoQ Hidden extension.
	Hidden,
	/// ACTIVE_COUNT, from the MoQ Active Count extension.
	ActiveCount,
	/// DEFLATE-compressed tracks, from the MoQ Flate extension.
	Flate,
	Unknown(u64),
}

impl From<u64> for ParameterVarInt {
	fn from(kind: u64) -> Self {
		match kind {
			4 => Self::MaxAuthTokenCacheSize,
			super::request_update::OPTION => Self::MaxRequestUpdates,
			super::cluster::HOP_ID => Self::HopId,
			super::cluster::RELAY_COST => Self::RelayCost,
			super::solicit::SOLICIT => Self::Solicit,
			super::hidden::HIDDEN => Self::Hidden,
			super::active_count::ACTIVE_COUNT => Self::ActiveCount,
			super::flate::OPTION => Self::Flate,
			kind => Self::Unknown(kind),
		}
	}
}

impl From<ParameterVarInt> for u64 {
	fn from(kind: ParameterVarInt) -> Self {
		match kind {
			ParameterVarInt::MaxAuthTokenCacheSize => 4,
			ParameterVarInt::MaxRequestUpdates => super::request_update::OPTION,
			ParameterVarInt::HopId => super::cluster::HOP_ID,
			ParameterVarInt::RelayCost => super::cluster::RELAY_COST,
			ParameterVarInt::Solicit => super::solicit::SOLICIT,
			ParameterVarInt::Hidden => super::hidden::HIDDEN,
			ParameterVarInt::ActiveCount => super::active_count::ACTIVE_COUNT,
			ParameterVarInt::Flate => super::flate::OPTION,
			ParameterVarInt::Unknown(kind) => kind,
		}
	}
}

#[derive(Debug, Copy, Clone, Eq, Hash, PartialEq)]
pub enum ParameterBytes {
	Path,
	AuthorizationToken,
	Authority,
	Implementation,
	Unknown(u64),
}

impl From<u64> for ParameterBytes {
	fn from(kind: u64) -> Self {
		match kind {
			1 => Self::Path,
			3 => Self::AuthorizationToken,
			5 => Self::Authority,
			7 => Self::Implementation,
			kind => Self::Unknown(kind),
		}
	}
}

impl From<ParameterBytes> for u64 {
	fn from(kind: ParameterBytes) -> Self {
		match kind {
			ParameterBytes::Path => 1,
			ParameterBytes::AuthorizationToken => 3,
			ParameterBytes::Authority => 5,
			ParameterBytes::Implementation => 7,
			ParameterBytes::Unknown(kind) => kind,
		}
	}
}

/// SETUP parameters, in the order they were set or decoded.
///
/// A handful at most, so a linear scan beats hashing, and the encoding is deterministic.
#[derive(Default, Clone)]
pub struct Parameters {
	vars: Vec<(ParameterVarInt, u64)>,
	bytes: Vec<(ParameterBytes, Vec<u8>)>,
}

impl std::fmt::Debug for Parameters {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Parameters")
			.field("vars", &self.vars)
			// Values can carry credentials, so only their lengths.
			.field(
				"bytes",
				&self
					.bytes
					.iter()
					.map(|(kind, value)| (kind, value.len()))
					.collect::<Vec<_>>(),
			)
			.finish()
	}
}

impl<'a> Decode<'a, Version> for Parameters {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let mut params = Self::default();

		// No count: the pairs run to the end of the buffer. The types are delta-encoded;
		// even is a varint value, odd is length-prefixed bytes.
		let mut prev = 0u64;
		let mut i = 0u64;

		while !r.is_empty() {
			if i >= MAX_PARAMS {
				return Err(DecodeError::TooMany);
			}

			let kind = r.varint()?;
			let kind = match i > 0 {
				true => prev.checked_add(kind).ok_or(DecodeError::BoundsExceeded)?,
				false => kind,
			};
			prev = kind;
			i += 1;

			// Unknown SETUP options may repeat, including GREASE; their values still
			// have to be well-formed Key-Value-Pairs (draft-22 section 9.1).
			if kind % 2 == 0 {
				let kind = match ParameterVarInt::from(kind) {
					// Undefined before draft 22, so there an unknown option that may repeat.
					ParameterVarInt::MaxRequestUpdates if !super::request_update::supported(version) => {
						ParameterVarInt::Unknown(kind)
					}
					kind => kind,
				};
				if !matches!(kind, ParameterVarInt::Unknown(_)) && params.get_varint(kind).is_some() {
					return Err(DecodeError::Duplicate);
				}
				params.vars.push((kind, r.varint()?));
			} else {
				let kind = ParameterBytes::from(kind);
				let value = r.bytes()?;
				if value.len() > MAX_KVP_VALUE_LEN {
					return Err(DecodeError::BoundsExceeded);
				}
				if !matches!(kind, ParameterBytes::Unknown(_)) && params.get_bytes(kind).is_some() {
					return Err(DecodeError::Duplicate);
				}
				params.bytes.push((kind, value.to_vec()));
			}
		}

		Ok(params)
	}
}

impl Encode<Version> for Parameters {
	fn encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		let count = self.vars.len() + self.bytes.len();
		if count as u64 > MAX_PARAMS {
			return Err(EncodeError::TooMany);
		}
		if self.bytes.iter().any(|(_, value)| value.len() > MAX_KVP_VALUE_LEN) {
			return Err(EncodeError::BoundsExceeded);
		}

		// No count prefix; the types are delta-encoded in ascending order.
		enum ParamRef<'a> {
			Var(u64),
			Bytes(&'a [u8]),
		}
		let mut all: Vec<(u64, ParamRef)> = Vec::with_capacity(count);
		all.extend(self.vars.iter().map(|(k, v)| (u64::from(*k), ParamRef::Var(*v))));
		all.extend(self.bytes.iter().map(|(k, v)| (u64::from(*k), ParamRef::Bytes(v))));
		all.sort_by_key(|(k, _)| *k);

		let mut prev = 0u64;
		for (kind, value) in all {
			w.varint(kind - prev)?;
			prev = kind;

			match value {
				ParamRef::Var(v) => w.varint(v)?,
				ParamRef::Bytes(v) => w.bytes(v)?,
			}
		}

		Ok(())
	}
}

impl Parameters {
	/// An endpoint keeps only the last value for repeated unknown Setup Options.
	#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
	pub(crate) fn endpoint_options(&mut self) -> bool {
		let before = self.vars.len() + self.bytes.len();
		// Types follow delta order, so equal keys are adjacent. Keep the last in each run.
		self.vars.reverse();
		self.vars.dedup_by_key(|p| p.0);
		self.vars.reverse();
		self.bytes.reverse();
		self.bytes.dedup_by_key(|p| p.0);
		self.bytes.reverse();
		before != self.vars.len() + self.bytes.len()
	}

	pub fn get_varint(&self, kind: ParameterVarInt) -> Option<u64> {
		self.vars.iter().find(|(k, _)| *k == kind).map(|(_, v)| *v)
	}

	pub fn set_varint(&mut self, kind: ParameterVarInt, value: u64) {
		match self.vars.iter_mut().find(|(k, _)| *k == kind) {
			Some((_, v)) => *v = value,
			None => self.vars.push((kind, value)),
		}
	}

	pub fn get_bytes(&self, kind: ParameterBytes) -> Option<&[u8]> {
		self.bytes.iter().find(|(k, _)| *k == kind).map(|(_, v)| v.as_slice())
	}

	pub fn set_bytes(&mut self, kind: ParameterBytes, value: Vec<u8>) {
		match self.bytes.iter_mut().find(|(k, _)| *k == kind) {
			Some((_, v)) => *v = value,
			None => self.bytes.push((kind, value)),
		}
	}
}

// ---- Message Parameter Value Encoding ----

/// Encodes and decodes a Message Parameter value, whose format is type-specific
/// (a u8 or bool is one raw byte, a Location two bare varints).
pub trait Param: Sized {
	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError>;
	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError>;

	/// Whether this parameter should be encoded. Returns false to skip.
	fn param_present(&self) -> bool {
		true
	}

	/// Fold a repeat of this parameter into the value already decoded.
	///
	/// A parameter may appear once unless its definition says otherwise, so the default
	/// refuses the repeat.
	fn param_repeat(self, _next: Self) -> Result<Self, DecodeError> {
		Err(DecodeError::Duplicate)
	}
}

impl Param for u8 {
	fn param_encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.u8(*self);
		Ok(())
	}

	fn param_decode(r: &mut Decoder<'_>, _: Version) -> Result<Self, DecodeError> {
		r.u8()
	}
}

impl Param for bool {
	fn param_encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.bool(*self);
		Ok(())
	}

	fn param_decode(r: &mut Decoder<'_>, _: Version) -> Result<Self, DecodeError> {
		r.bool()
	}
}

impl Param for u64 {
	fn param_encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(*self)?;
		Ok(())
	}

	fn param_decode(r: &mut Decoder<'_>, _: Version) -> Result<Self, DecodeError> {
		r.varint()
	}
}

/// A Location parameter value, such as LARGEST_OBJECT (0x09): two bare varints, as a
/// Message Parameter has no Length (draft-18 section 10.2).
impl Param for Location {
	fn param_encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.varint(self.group)?;
		w.varint(self.object)?;
		Ok(())
	}

	fn param_decode(r: &mut Decoder<'_>, _: Version) -> Result<Self, DecodeError> {
		let group = r.varint()?;
		let object = r.varint()?;
		Ok(Location { group, object })
	}
}

impl<T: Param> Param for Option<T> {
	fn param_present(&self) -> bool {
		self.is_some()
	}

	fn param_repeat(self, next: Self) -> Result<Self, DecodeError> {
		match (self, next) {
			(Some(prev), Some(next)) => Ok(Some(prev.param_repeat(next)?)),
			_ => Err(DecodeError::Duplicate),
		}
	}

	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		match self {
			Some(v) => v.param_encode(w, version),
			None => Ok(()),
		}
	}

	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		Ok(Some(T::param_decode(r, version)?))
	}
}

/// A parameter whose definition lets it repeat, such as AUTHORIZATION TOKEN (0x03) or a
/// Range Filter (0x25-0x29). Every instance is kept, in wire order.
impl<T: Param> Param for Vec<T> {
	fn param_present(&self) -> bool {
		!self.is_empty()
	}

	fn param_encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		// `encode_params!` writes the key once, so only a single instance fits behind it.
		match self.as_slice() {
			[value] => value.param_encode(w, version),
			_ => Err(EncodeError::Unsupported),
		}
	}

	fn param_decode(r: &mut Decoder<'_>, version: Version) -> Result<Self, DecodeError> {
		Ok(vec![T::param_decode(r, version)?])
	}

	fn param_repeat(mut self, next: Self) -> Result<Self, DecodeError> {
		self.extend(next);
		Ok(self)
	}
}

/// A length-prefixed parameter value, consumed without being interpreted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Opaque(pub Vec<u8>);

impl Param for Opaque {
	fn param_encode(&self, w: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		w.bytes(&self.0)
	}

	fn param_decode(r: &mut Decoder<'_>, _: Version) -> Result<Self, DecodeError> {
		Ok(Self(r.bytes()?.to_vec()))
	}
}

/// Encode message parameters with compile-time sorted keys.
///
/// Keys must be listed in ascending order (enforced at compile time).
/// `Option<T>` values are skipped when `None`.
///
/// ```ignore
/// encode_params!(w, version,
///     0x10 => self.forward,
///     0x20 => self.subscriber_priority,
/// );
/// ```
macro_rules! encode_params {
	($w:expr, $version:expr, $($key:expr => $val:expr),* $(,)?) => {{
		const _: () = {
			let _keys: &[u64] = &[$($key),*];
			let mut _i = 1;
			while _i < _keys.len() {
				assert!(_keys[_i - 1] < _keys[_i], "parameter keys must be in ascending order");
				_i += 1;
			}
		};

		let _version: $crate::ietf::Version = $version;
		let mut _count: usize = 0;
		$(_count += if $crate::ietf::Param::param_present(&$val) { 1 } else { 0 };)*
		$w.varint(_count as u64)?;
		let mut _prev_key: u64 = 0;
		let mut _first: bool = true;
		$(
			if $crate::ietf::Param::param_present(&$val) {
				let _key: u64 = $key;
				let _wire = if _first { _key } else { _key - _prev_key };
				$w.varint(_wire)?;
				_prev_key = _key;
				_first = false;
				$crate::ietf::Param::param_encode(&$val, $w, _version)?;
			}
		)*
	}};
}

/// Decode message parameters with compile-time sorted keys.
///
/// The declared type is the final type of each variable. Use `Option<T>` for
/// optional parameters (defaults to `None` when absent) and bare types like `u8`
/// for parameters where `T::default()` is an acceptable fallback.
///
/// A `where` gate takes the key off the list on versions where the expression is false.
/// An unlisted key is a `DecodeError::InvalidValue`: a value has no length to skip by.
/// Duplicate parameters cause `DecodeError::Duplicate`, unless the type allows a repeat
/// (see [`Param::param_repeat`]), such as `Vec<T>`.
///
/// ```ignore
/// decode_params!(r, version,
///     0x10 => forward: Option<bool>,
///     0x20 => subscriber_priority: Option<u8>,
/// );
/// // forward: Option<bool> and subscriber_priority: Option<u8> are now in scope
/// let subscriber_priority = subscriber_priority.unwrap_or(super::priority::DEFAULT_WIRE);
/// ```
macro_rules! decode_params {
	($r:expr, $version:expr, $($key:expr => $name:ident: $ty:ty $(where $gate:expr)?),* $(,)?) => {
		const _: () = {
			let _keys: &[u64] = &[$($key),*];
			let mut _i = 1;
			while _i < _keys.len() {
				assert!(_keys[_i - 1] < _keys[_i], "parameter keys must be in ascending order");
				_i += 1;
			}
		};

		// Use internal Option wrapper for duplicate detection, then shadow with Default.
		$( let mut $name: Option<$ty> = None;)*

		{
			let _version: $crate::ietf::Version = $version;
			let _count = $r.varint()?;
			if _count > 64 {
				return Err($crate::coding::DecodeError::TooMany);
			}
			let mut _prev_key: u64 = 0;
			for _i in 0.._count {
				let _wire = $r.varint()?;
				let _key: u64 = if _i == 0 {
					_wire
				} else {
					_prev_key.checked_add(_wire).ok_or($crate::coding::DecodeError::BoundsExceeded)?
				};
				_prev_key = _key;

				// An if-chain rather than a `match`, so a key can be a named constant:
				// the macro captures it as an expression, which is not a legal pattern.
				// A false `where` gate falls through to the refusal instead of validating a
				// value the message is not allowed to carry.
				$(
					if _key == $key $( && ($gate) )? {
						let _value = <$ty as $crate::ietf::Param>::param_decode($r, _version)?;
						$name = Some(match $name.take() {
							None => _value,
							Some(_prev) => $crate::ietf::Param::param_repeat(_prev, _value)?,
						});
						continue;
					}
				)*
				return Err($crate::coding::DecodeError::InvalidValue);
			}
		}

		// Shadow with unwrap_or_default: Option<T> defaults to None, T defaults to T::default()
		$( let $name: $ty = $name.unwrap_or_default(); let _ = &$name;)*
	};
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod registry;
