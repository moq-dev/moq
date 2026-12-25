use crate::coding::*;

use std::{fmt, ops::Deref};

/// A version number negotiated during the setup.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u64);

impl From<u64> for Version {
	fn from(v: u64) -> Self {
		Self(v)
	}
}

impl From<Version> for u64 {
	fn from(v: Version) -> Self {
		v.0
	}
}

impl<'a, V> Decode<'a, V> for Version {
	/// Decode the version number.
	fn decode(r: &mut Decoder<'a>, _: V) -> Result<Self, DecodeError> {
		Ok(Self(r.varint()?))
	}
}

impl<V> Encode<V> for Version {
	fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
		w.varint(self.0)?;
		Ok(())
	}
}

impl fmt::Debug for Version {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

/// The most versions a list may hold, the same as `MAX_VERSIONS` in `js/net/src/lite/compat.ts`.
const MAX_VERSIONS: usize = 128;

/// A list of versions in preferred order.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
pub struct Versions(Vec<Version>);

impl<'a, V: Copy> Decode<'a, V> for Versions {
	/// Decode the version list.
	fn decode(r: &mut Decoder<'a>, version: V) -> Result<Self, DecodeError> {
		let count = r.varint()?;
		if count > MAX_VERSIONS as u64 {
			return Err(DecodeError::TooMany);
		}
		let mut vs = Vec::new();

		for _ in 0..count {
			let v = Version::decode(r, version)?;
			vs.push(v);
		}

		Ok(Self(vs))
	}
}

impl<V: Copy> Encode<V> for Versions {
	/// Encode the version list.
	fn encode(&self, w: &mut Encoder<'_>, version: V) -> Result<(), EncodeError> {
		if self.0.len() > MAX_VERSIONS {
			return Err(EncodeError::TooLarge);
		}
		w.varint(self.0.len() as u64)?;

		for v in &self.0 {
			v.encode(w, version)?;
		}
		Ok(())
	}
}

impl Deref for Versions {
	type Target = Vec<Version>;

	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

impl From<Vec<Version>> for Versions {
	fn from(vs: Vec<Version>) -> Self {
		Self(vs)
	}
}

impl<const N: usize> From<[Version; N]> for Versions {
	fn from(vs: [Version; N]) -> Self {
		Self(vs.to_vec())
	}
}

impl fmt::Debug for Versions {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_list().entries(self.0.iter()).finish()
	}
}
