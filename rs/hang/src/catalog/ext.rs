use serde::{Deserialize, Serialize};

/// An application's catalog extension: a plain serde struct of extra root sections that are
/// serialized as a flat union with the base media sections.
///
/// The same trait as [`moq_msf::CatalogExt`], since the extension rides the MSF catalog track too.
/// It is blanket-implemented, so any struct of your own sections qualifies with no impl; publish
/// and consume a [`Catalog<YourExt>`](super::Catalog):
///
/// ```
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize, Clone, Default)]
/// struct Scte35Ext {
///     #[serde(skip_serializing_if = "Option::is_none")]
///     scte35: Option<Scte35>,
/// }
///
/// #[derive(Serialize, Deserialize, Clone, Default)]
/// struct Scte35 {
///     splice_id: u32,
/// }
///
/// let catalog = hang::Catalog::<Scte35Ext>::default();
/// ```
///
/// The unit type `()` is the no-extension case, so [`Catalog<()>`](super::Catalog) is just the base media catalog.
pub use moq_msf::CatalogExt;

/// The untyped catalog extension: arbitrary top-level JSON sections beyond the base
/// media and data sections, captured and republished verbatim.
///
/// This is the extension a caller reaches for when the section names aren't known at
/// compile time, e.g. across the FFI/C boundary where a typed [`CatalogExt`] struct can't
/// cross. Publish/consume a [`Catalog<Extra>`](super::Catalog) and use [`set`](Self::set)/[`get`](Self::get).
/// The default extension stays `()` (unknown sections dropped); opt into `Extra` explicitly.
///
/// `version`, `video`, `audio`, `sync`, `text`, `thumbnail`, `archive`, `clock`, `media`, `json`, `binary`,
/// `stats`, `echo`, `include`, and the retired `timeline` key are reserved, so decoding and
/// [`set`](Self::set) reject them to keep the wire JSON free of duplicate or retired keys. The
/// exceptions are the retired root `archive`, and `clock` and `media`, which each held the clock
/// before `sync`: an older publisher's is dropped on decode, so its media still plays.
#[derive(Serialize, Clone, Default, Debug, PartialEq)]
#[serde(transparent)]
pub struct Extra(serde_json::Map<String, serde_json::Value>);

impl<'de> Deserialize<'de> for Extra {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let mut sections = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
		// One pass that keeps the other sections in order (see `remove`).
		sections.retain(|name, _| !matches!(name.as_str(), "archive" | "clock" | "media"));
		if let Some(name) = sections.keys().find(|name| reserved(name)) {
			return Err(serde::de::Error::custom(format!("reserved catalog section: {name}")));
		}
		Ok(Self(sections))
	}
}

// The root members a catalog defines, the keys it retired, and MSF's root members, since the same
// sections ride both catalog tracks.
fn reserved(name: &str) -> bool {
	super::root::RESERVED.contains(&name)
		|| matches!(name, "archive" | "clock" | "media" | "timeline")
		|| moq_msf::reserved_root(name)
}

impl Extra {
	/// Look up a section by name.
	pub fn get(&self, name: &str) -> Option<&serde_json::Value> {
		self.0.get(name)
	}

	/// Iterate over every section as `(name, value)` pairs, in the map's order: as decoded and set
	/// when serde_json's `preserve_order` feature is on (as it is wherever qlog is), otherwise
	/// sorted by name.
	pub fn iter(&self) -> impl Iterator<Item = (&String, &serde_json::Value)> {
		self.0.iter()
	}

	/// The number of sections.
	pub fn len(&self) -> usize {
		self.0.len()
	}

	/// Whether there are no sections.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// Set (or replace) a section. Errors if `name` collides with a reserved member of either
	/// catalog: hang's root `version` and base sections
	/// (`video`/`audio`/`sync`/`text`/`thumbnail`/`archive`/`clock`/`media`/`json`/`binary`/`stats`/`echo`/`include`),
	/// the retired `timeline` key that the wire format forbids beside `archive`, or a root member
	/// MSF defines ([`moq_msf::reserved_root`]).
	///
	/// The same sections ride both catalog tracks, so a name reserved on either is refused on
	/// both. Without the MSF half a colliding name reaches that track as a duplicate JSON key,
	/// which serde emits without complaint.
	pub fn set(&mut self, name: impl Into<String>, value: serde_json::Value) -> crate::Result<()> {
		let name = name.into();
		if reserved(&name) {
			return Err(crate::Error::ReservedSection(name));
		}
		self.0.insert(name, value);
		Ok(())
	}

	/// Remove a section, returning its previous value if present. The other sections keep their order.
	pub fn remove(&mut self, name: &str) -> Option<serde_json::Value> {
		super::take(&mut self.0, name)
	}
}

#[cfg(test)]
mod test;
