use crate::error::KeyError;
use crate::{Claims, VerifyingKey};
use hashbrown::HashMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// A set of verification keys selected by JWT `kid`.
#[derive(Default, Clone, Debug)]
pub struct VerifyingSet {
	keys: Vec<Arc<VerifyingKey>>,
	kids: HashMap<String, usize>,
}

impl Serialize for VerifyingSet {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		use serde::ser::SerializeStruct;
		let mut state = serializer.serialize_struct("VerifyingSet", 1)?;
		let keys: Vec<_> = self.keys.iter().map(|key| key.to_jwk()).collect();
		state.serialize_field("keys", &keys)?;
		state.end()
	}
}

impl<'de> Deserialize<'de> for VerifyingSet {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		#[derive(Deserialize)]
		struct RawKeySet {
			keys: Vec<crate::Jwk>,
			#[serde(flatten)]
			_unread: std::collections::HashMap<String, serde::de::IgnoredAny>,
		}
		let raw = RawKeySet::deserialize(deserializer)?;
		let keys = raw
			.keys
			.into_iter()
			.map(|jwk| jwk.into_verifying())
			.collect::<Result<Vec<_>, _>>();
		VerifyingSet::new(keys.map_err(serde::de::Error::custom)?).map_err(serde::de::Error::custom)
	}
}

impl FromStr for VerifyingSet {
	type Err = crate::Error;
	fn from_str(s: &str) -> crate::Result<Self> {
		Ok(serde_json::from_str(s)?)
	}
}

impl VerifyingSet {
	/// Construct a set, refusing duplicate key IDs.
	pub fn new<K: Into<Arc<VerifyingKey>>>(keys: impl IntoIterator<Item = K>) -> Result<Self, KeyError> {
		let keys: Vec<Arc<VerifyingKey>> = keys.into_iter().map(Into::into).collect();
		let mut kids = HashMap::new();
		for (index, key) in keys.iter().enumerate() {
			let Some(kid) = key.kid.as_ref() else { continue };
			if kids.insert(kid.encode().to_owned(), index).is_some() {
				return Err(KeyError::DuplicateKid(kid.to_string()));
			}
		}
		Ok(Self { keys, kids })
	}

	/// Return the keys in set order.
	pub fn keys(&self) -> &[Arc<VerifyingKey>] {
		&self.keys
	}
	/// Load a set from JSON.
	pub fn from_file<P: AsRef<Path>>(path: P) -> crate::Result<Self> {
		Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
	}
	/// Encode the set as JSON.
	pub fn to_json(&self) -> crate::Result<String> {
		Ok(serde_json::to_string(self)?)
	}
	/// Write the set as JSON.
	pub fn to_file<P: AsRef<Path>>(&self, path: P) -> crate::Result<()> {
		let private = self.keys.iter().any(|key| key.to_jwk().is_private());
		crate::fs::write(path.as_ref(), &self.to_json()?, private)?;
		Ok(())
	}
	/// Return a public verification-only set, refusing HMAC keys with no public half.
	pub fn public(&self) -> crate::Result<Self> {
		let keys = self
			.keys
			.iter()
			.map(|key| key.to_jwk().public()?.into_verifying())
			.collect::<crate::Result<Vec<_>>>()?;
		Self::new(keys).map_err(Into::into)
	}
	/// Find a key by ID.
	pub fn find(&self, kid: &str) -> Option<Arc<VerifyingKey>> {
		self.kids.get(kid).map(|&index| self.keys[index].clone())
	}
	/// Verify a token with the matching key.
	pub fn verify(&self, token: &str) -> crate::Result<Claims> {
		self.key(token)?.verify(token)
	}
	pub(crate) fn key(&self, token: &str) -> crate::Result<Arc<VerifyingKey>> {
		let header = crate::key::header(token)?;
		match header.kid {
			Some(kid) => self
				.find(&kid)
				.ok_or_else(|| crate::Error::from(KeyError::KeyNotFound(kid))),
			None if self.keys.len() == 1 => Ok(self.keys[0].clone()),
			None => Err(KeyError::MissingKid.into()),
		}
	}
}
