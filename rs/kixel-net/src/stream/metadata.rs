use std::{collections::BTreeMap, sync::Arc};

use crate::wire::{Decoder, Encoder};

/// What a relay reports of whoever dialed a tunnel, or pushes a track: named entries its auth server
/// chose.
///
/// Every relay on the way passes it on, and any of them could have written it, so it is only
/// as good as their word. Empty means nobody said who that is, never that they are trusted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata(Arc<BTreeMap<String, String>>);

/// The metadata breaks a limit or a rule, which this names without saying what broke it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid metadata: {0}")]
#[non_exhaustive]
pub struct InvalidMetadata(&'static str);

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

	/// What the rest of a message says, `None` when that is nothing at all.
	pub(crate) fn decode(mut body: Decoder<'_>) -> Result<Option<Self>, InvalidMetadata> {
		const MALFORMED: InvalidMetadata = InvalidMetadata("not as the wire carries it");
		let count = body.varint().map_err(|_| MALFORMED)?;
		let Some(count) = count.checked_sub(1) else {
			return body.finish().map(|()| None).map_err(|_| MALFORMED);
		};
		if count > Self::MAX_ENTRIES as u64 {
			return Err(MALFORMED);
		}
		let mut entries = Vec::new();
		for _ in 0..count {
			let key = body.string(Self::MAX_BYTES).map_err(|_| MALFORMED)?;
			let value = body.string(Self::MAX_BYTES).map_err(|_| MALFORMED)?;
			entries.push((key, value));
		}
		body.finish().map_err(|_| MALFORMED)?;
		Self::new(entries).map(Some)
	}

	/// End a message with what it says, `None` for nothing at all.
	pub(crate) fn encode(said: Option<&Self>, body: &mut Encoder) {
		let Some(metadata) = said else {
			return body.varint(0);
		};
		let entries = metadata.iter();
		body.varint(entries.len() as u64 + 1);
		for (key, value) in entries {
			body.blob(key.as_bytes());
			body.blob(value.as_bytes());
		}
	}

	/// Decode what ends a `kixel-00-wip` message such as `DIAL` or `PUBLISH`: the `Metadata Count`,
	/// its entries, and nothing after them. `None` when the sender said nothing at all, as a client
	/// must, which is not the same as empty metadata.
	pub fn from_wire(rest: &[u8]) -> Result<Option<Self>, InvalidMetadata> {
		Self::decode(Decoder::new(rest))
	}

	/// Encode what [`Self::from_wire`] decodes, `None` to say nothing at all.
	///
	/// ```
	/// use kixel_net::stream::Metadata;
	///
	/// let alice = Metadata::new([("user", "alice")])?;
	/// for said in [None, Some(Metadata::default()), Some(alice)] {
	///     assert_eq!(Metadata::from_wire(&Metadata::to_wire(said.as_ref()))?, said);
	/// }
	/// # Ok::<(), kixel_net::stream::InvalidMetadata>(())
	/// ```
	pub fn to_wire(said: Option<&Self>) -> Vec<u8> {
		let mut body = Encoder::default();
		Self::encode(said, &mut body);
		body.into_inner()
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
