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

	/// Choose the rendition to show in `bounds`, among those whose `mime` the reader can decode.
	///
	/// Takes the smallest image covering every given side, so the still is never scaled up, and
	/// the largest when none covers. With no side given, every image covers, so the smallest wins.
	/// Equal areas keep name order. `None` when no rendition is decodable, including when the
	/// broadcast lists none.
	pub fn select(
		&self,
		bounds: ThumbnailBox,
		supported: impl Fn(&str) -> bool,
	) -> Option<(&String, &ThumbnailConfig)> {
		let area = |config: &ThumbnailConfig| u64::from(config.width) * u64::from(config.height);
		let covers = |config: &ThumbnailConfig| {
			bounds.width.is_none_or(|width| config.width >= width)
				&& bounds.height.is_none_or(|height| config.height >= height)
		};
		let decodable = || self.renditions.iter().filter(|(_, config)| supported(&config.mime));
		// Iteration is in name order, and each `min_by_key` keeps the first of equal keys.
		decodable()
			.filter(|(_, config)| covers(config))
			.min_by_key(|(_, config)| area(config))
			.or_else(|| decodable().min_by_key(|(_, config)| std::cmp::Reverse(area(config))))
	}
}

/// The pixel box a still is shown in, choosing its rendition. A missing side is unconstrained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ThumbnailBox {
	/// The box's width in pixels.
	pub width: Option<u32>,
	/// The box's height in pixels.
	pub height: Option<u32>,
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

#[cfg(test)]
mod test {
	use super::*;

	#[derive(Deserialize)]
	struct Case {
		name: String,
		thumbnail: Option<Thumbnail>,
		width: Option<u32>,
		height: Option<u32>,
		supported: Vec<String>,
		selected: Option<String>,
	}

	// The corpus js/hang also loads, so both languages show the same still in the same box.
	#[test]
	fn select_matches_the_shared_fixture() {
		let cases: Vec<Case> = serde_json::from_str(include_str!("../../fixtures/thumbnail-select.json")).unwrap();
		assert!(!cases.is_empty());
		for case in cases {
			let thumbnail = case.thumbnail.unwrap_or_default();
			let supported = |mime: &str| case.supported.iter().any(|supported| supported == mime);
			let bounds = ThumbnailBox {
				width: case.width,
				height: case.height,
			};
			let selected = thumbnail.select(bounds, supported);
			assert_eq!(selected.map(|(id, _)| id), case.selected.as_ref(), "{}", case.name);
		}
	}
}
