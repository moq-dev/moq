use std::collections::{BTreeMap, btree_map};

use serde::{Deserialize, Serialize};

/// Still images of the broadcast, one independently decodable image per group.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Thumbnail {
	/// Alternative image sizes and formats keyed by rendition ID.
	#[serde(
		deserialize_with = "crate::catalog::deserialize_entries",
		serialize_with = "crate::catalog::serialize_entries"
	)]
	pub renditions: BTreeMap<String, ThumbnailConfig>,
}

impl Thumbnail {
	/// Insert a rendition, refusing a duplicate ID.
	pub fn insert(&mut self, id: &str, config: ThumbnailConfig) -> crate::Result<()> {
		let btree_map::Entry::Vacant(entry) = self.renditions.entry(id.to_string()) else {
			return Err(crate::Error::Duplicate(id.to_string()));
		};
		entry.insert(config);
		Ok(())
	}

	/// Remove a rendition and return its configuration if found.
	pub fn remove(&mut self, id: &str) -> Option<ThumbnailConfig> {
		self.renditions.remove(id)
	}

	/// Whether to omit this section from the catalog.
	pub fn is_empty(&self) -> bool {
		self.renditions.is_empty()
	}
}

/// One thumbnail track. Each frame carries a complete image without a container prefix.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ThumbnailConfig {
	/// The broadcast publishing the track, relative to the catalog's own.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub broadcast: Option<moq_net::path::Relative>,
	/// The track name when it differs from the rendition ID.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub track: Option<String>,
	/// Image media type, e.g. `image/png` or `image/jpeg`. Readers skip formats they cannot decode.
	pub mime: String,
	/// Image width in pixels, always positive.
	pub width: u32,
	/// Image height in pixels, always positive.
	pub height: u32,
}

impl ThumbnailConfig {
	/// A still image track in the catalog's broadcast.
	pub fn new(mime: impl Into<String>, width: u32, height: u32) -> Self {
		Self {
			broadcast: None,
			track: None,
			mime: mime.into(),
			width,
			height,
		}
	}
}

impl super::Entry for ThumbnailConfig {
	fn check(&self) -> crate::Result<()> {
		if self.width == 0 {
			return Err(crate::Error::Zero("thumbnail width"));
		}
		if self.height == 0 {
			return Err(crate::Error::Zero("thumbnail height"));
		}
		Ok(())
	}

	fn version(&self, id: &str) -> Option<u64> {
		super::renamed_version(self, id)
	}
}
