use std::{collections::BTreeMap, sync::Arc};

/// What a relay reports of whoever dialed a tunnel: named entries its auth server chose.
///
/// Every relay on the way passes it on, and any of them could have written it, so it is only
/// as good as their word. Empty means nobody said who dialed, never that the dialer is trusted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata(Arc<BTreeMap<String, String>>);

/// The metadata breaks a limit or a rule, which this names without saying what broke it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid metadata: {0}")]
#[non_exhaustive]
pub struct InvalidMetadata(&'static str);

impl InvalidMetadata {
	pub(crate) const fn malformed() -> Self {
		Self("not as the wire carries it")
	}
}

impl Metadata {
	/// The most entries it holds.
	pub const MAX_ENTRIES: usize = 64;

	/// The most UTF-8 bytes its keys and values hold together.
	pub const MAX_BYTES: usize = 4096;

	/// Hold `entries`, whose keys must be distinct and not empty, and which carry no control
	/// characters.
	pub fn new<K: Into<String>, V: Into<String>>(
		entries: impl IntoIterator<Item = (K, V)>,
	) -> Result<Self, InvalidMetadata> {
		let mut map = BTreeMap::new();
		let mut bytes = 0usize;
		for (key, value) in entries {
			let (key, value) = (key.into(), value.into());
			if map.len() == Self::MAX_ENTRIES {
				return Err(InvalidMetadata("more than 64 entries"));
			}
			bytes = bytes.saturating_add(key.len()).saturating_add(value.len());
			if bytes > Self::MAX_BYTES {
				return Err(InvalidMetadata("more than 4096 bytes of keys and values"));
			}
			if key.is_empty() {
				return Err(InvalidMetadata("an empty key"));
			}
			if key.chars().chain(value.chars()).any(char::is_control) {
				return Err(InvalidMetadata("a control character"));
			}
			if map.insert(key, value).is_some() {
				return Err(InvalidMetadata("a repeated key"));
			}
		}
		Ok(Self(Arc::new(map)))
	}

	/// The value under `key`.
	pub fn get(&self, key: &str) -> Option<&str> {
		self.0.get(key).map(String::as_str)
	}

	/// Every entry, in order of key.
	pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
		self.0.iter().map(|(key, value)| (key.as_str(), value.as_str()))
	}

	/// Whether it holds no entry.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}
