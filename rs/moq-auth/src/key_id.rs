use std::fmt;
use std::ops::Deref;

use serde::{Deserialize, Serialize};

/// A validated key identifier (kid) that is safe for use in file paths and URLs.
///
/// Only allows ASCII alphanumeric characters, hyphens, and underscores.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KeyId(String);

impl KeyId {
	const MAX_LENGTH: usize = 128;

	/// Validate and create a KeyId from a string.
	pub fn decode(s: &str) -> Result<Self, KeyIdError> {
		if s.is_empty() {
			return Err(KeyIdError::Empty);
		}
		if s.len() > Self::MAX_LENGTH {
			return Err(KeyIdError::TooLong);
		}
		if !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
			return Err(KeyIdError::Invalid);
		}
		Ok(Self(s.to_owned()))
	}

	/// Returns the key ID as a string slice.
	pub fn encode(&self) -> &str {
		&self.0
	}

	/// The key ID as a string slice.
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Generate a random key ID using cryptographically secure randomness.
	pub fn random() -> Self {
		let mut bytes = [0u8; 8];
		rind::rand::fill(&mut bytes).expect("failed to generate random bytes");
		let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
		Self(hex)
	}
}

impl std::str::FromStr for KeyId {
	type Err = KeyIdError;

	/// Validate and create a key ID, as [`decode`](KeyId::decode) does.
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Self::decode(s)
	}
}

impl fmt::Display for KeyId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl AsRef<str> for KeyId {
	fn as_ref(&self) -> &str {
		&self.0
	}
}

impl Deref for KeyId {
	type Target = str;

	fn deref(&self) -> &str {
		&self.0
	}
}

impl From<KeyId> for String {
	fn from(kid: KeyId) -> Self {
		kid.0
	}
}

impl TryFrom<String> for KeyId {
	type Error = KeyIdError;

	fn try_from(s: String) -> Result<Self, Self::Error> {
		KeyId::decode(&s)
	}
}

/// Why a string is not a valid key ID.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum KeyIdError {
	/// The key ID is empty.
	#[error("key ID must not be empty")]
	Empty,

	/// The key ID is longer than 128 characters.
	#[error("key ID exceeds maximum length of 128 characters")]
	TooLong,

	/// The key ID has a character other than an ASCII letter, digit, hyphen, or underscore.
	#[error("key ID contains invalid characters (only alphanumeric, hyphens, underscores allowed)")]
	Invalid,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_like_decode() {
		let id: KeyId = "abc-1_2".parse().unwrap();
		assert_eq!(id.as_str(), "abc-1_2");
		assert_eq!(id, KeyId::decode("abc-1_2").unwrap());
		assert_eq!(
			"a b".parse::<KeyId>().unwrap_err().to_string(),
			KeyId::decode("a b").unwrap_err().to_string()
		);
	}

	#[test]
	fn valid_key_ids() {
		assert!(KeyId::decode("abc-123_DEF").is_ok());
		assert!(KeyId::decode("simple").is_ok());
		assert!(KeyId::decode("key-1").is_ok());
		assert!(KeyId::decode("a").is_ok());
	}

	#[test]
	fn invalid_key_ids() {
		assert!(KeyId::decode("").is_err());
		assert!(KeyId::decode("../etc/passwd").is_err());
		assert!(KeyId::decode("key with spaces").is_err());
		assert!(KeyId::decode("key/slash").is_err());
		assert!(KeyId::decode("key.dot").is_err());
	}

	#[test]
	fn random_key_id_is_valid() {
		let kid = KeyId::random();
		assert!(KeyId::decode(kid.encode()).is_ok());
		assert!(!kid.encode().is_empty());
	}
}
