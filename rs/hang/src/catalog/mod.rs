//! The catalog describes the tracks a broadcast publishes.
//!
//! This is a JSON blob that can be live updated like any other track in MoQ.
//! It describes the available audio and video tracks, including codec information,
//! resolution, bitrates, and other metadata, plus the `json` and `binary` sections
//! listing the data tracks that aren't media.

mod audio;
mod binary;
mod clock;
mod consumer;
mod container;
mod echo;
mod ext;
#[cfg(test)]
mod fields;
mod hex;
mod include;
mod json;
mod millis;
mod mode;
mod priority;
mod reference;
mod root;
mod skipped;
mod stats;
mod text;
mod thumbnail;
mod timeline;
mod video;

pub use audio::*;
pub use binary::*;
pub use clock::*;
pub use consumer::*;
pub use container::*;
pub use echo::*;
pub use ext::{CatalogExt, Extra};
pub use include::*;
pub use json::*;
pub use mode::*;
pub use priority::*;
pub use reference::*;
pub use root::*;
pub use skipped::Skipped;
pub use stats::*;
pub use text::*;
pub use thumbnail::*;
pub use timeline::*;
pub use video::*;

/// The newest moq-hang draft this crate reads. A catalog whose root `version` is higher is refused,
/// and an entry whose `version` is higher is skipped.
pub(crate) const VERSION: u64 = 4;
/// The newest entry shape this crate reads. Entry windows use moq-hang-05 while the root remains
/// at version 4 because no root field changed shape.
pub(crate) const ENTRY_VERSION: u64 = 5;

/// The default media-clock timescale for rendition presentation windows, in milliseconds.
pub(crate) const RENDITION_TIMESCALE: u32 = 1_000;

pub(crate) fn rendition_timescale() -> u32 {
	RENDITION_TIMESCALE
}

pub(crate) fn rendition_timescale_skip(value: &u32) -> bool {
	*value == RENDITION_TIMESCALE
}

/// Validate the shared presentation window carried by an audio, video, or text rendition.
pub(crate) fn check_rendition_window(start: Option<u64>, end: Option<u64>, timescale: u32) -> crate::Result<()> {
	if timescale == 0 {
		return Err(crate::Error::InvalidTimescale(0));
	}
	if let (Some(start), Some(end)) = (start, end)
		&& end < start
	{
		return Err(crate::Error::InvalidRenditionWindow { start, end });
	}
	Ok(())
}

/// Drop the renditions that declare an `end` once an enabled one of their kind is still `open`.
pub(crate) fn retain_current<C>(
	renditions: &mut std::collections::BTreeMap<String, C>,
	ended: impl Fn(&C) -> bool,
	enabled: impl Fn(&C) -> bool,
) {
	if renditions.values().any(|config| enabled(config) && !ended(config)) {
		renditions.retain(|_, config| !ended(config));
	}
}

/// Whether an entry whose window was `previous` (`start`, `end`, `timescale`) may carry `next` on the
/// same track: a declared `start` and `timescale` are fixed, while an undeclared one may still be
/// declared, as when the track finishes.
pub(crate) fn same_rendition_window(
	(start, end, timescale): (Option<u64>, Option<u64>, u32),
	(next, next_timescale): (Option<u64>, u32),
) -> bool {
	match start {
		Some(start) => next == Some(start) && timescale == next_timescale,
		None => end.is_none() || timescale == next_timescale,
	}
}

/// Test a rendition's half-open presentation window without converting through a lossy common
/// clock. An untimed target has no playhead boundary, so every rendition remains eligible.
pub(crate) fn rendition_window_contains(
	start: Option<u64>,
	end: Option<u64>,
	timescale: u32,
	timestamp: moq_net::Timestamp,
) -> bool {
	let Some(target_scale) = timestamp.scale() else {
		return true;
	};
	let target_scale = u128::from(target_scale.as_u64());
	let value = u128::from(timestamp.value()) * u128::from(timescale);
	start.is_none_or(|start| value >= u128::from(start) * target_scale)
		&& end.is_none_or(|end| value < u128::from(end) * target_scale)
}

/// Serde default for a rendition's `enabled` field.
pub(crate) fn enabled_default() -> bool {
	true
}

/// Skip serializing `enabled` unless it is false, so only a disabled rendition writes it.
pub(crate) fn enabled_skip(enabled: &bool) -> bool {
	*enabled
}

/// Skip serializing a preference when it has the default value.
pub(crate) fn preference_skip(preference: &i32) -> bool {
	*preference == 0
}

pub(crate) fn deserialize_timescale_or_default<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
	D: serde::Deserializer<'de>,
{
	use serde::Deserialize;
	let value = u32::deserialize(deserializer)?;
	if value == 0 {
		return Err(serde::de::Error::custom("invalid timescale: 0"));
	}
	Ok(value)
}

/// Parse a codec string field of digits in `radix`, refusing the empty field, sign, and whitespace
/// `from_str_radix` alone would take.
pub(crate) fn codec_number<T: TryFrom<u32>>(field: &str, radix: u32) -> Result<T, crate::Error> {
	if field.is_empty() || !field.chars().all(|c| c.is_digit(radix)) {
		return Err(crate::Error::InvalidCodec);
	}
	let value = u32::from_str_radix(field, radix).map_err(|_| crate::Error::InvalidCodec)?;
	T::try_from(value).map_err(|_| crate::Error::InvalidCodec)
}

/// Decode a struct only from a JSON object.
///
/// serde also reads a struct from an array of its fields in order, which would let an array section
/// such as the retired `video: [{track, config}]` form decode as something else entirely.
pub(crate) fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
	D: serde::Deserializer<'de>,
	T: serde::de::DeserializeOwned,
{
	use serde::Deserialize;
	let object = serde_json::Map::deserialize(deserializer)?;
	serde_json::from_value(serde_json::Value::Object(object)).map_err(serde::de::Error::custom)
}

/// Decode an optional section or member, which must be an object when present.
///
/// `null` is not absent: a publisher leaves the section off the wire instead.
pub(crate) fn deserialize_some<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
	D: serde::Deserializer<'de>,
	T: serde::de::DeserializeOwned,
{
	deserialize_object(deserializer).map(Some)
}

/// A [`serde_with`] adapter for an optional field that is absent or holds a value, never `null`.
///
/// serde reads `null` as `None`, but the draft refuses a catalog with a `null` field it defines.
/// Pair it with `#[serde(default)]` so an absent field is still `None`.
pub(crate) struct NotNull<T = serde_with::Same>(std::marker::PhantomData<T>);

impl<T, U: serde_with::SerializeAs<T>> serde_with::SerializeAs<Option<T>> for NotNull<U> {
	fn serialize_as<S: serde::Serializer>(source: &Option<T>, serializer: S) -> Result<S::Ok, S::Error> {
		match source {
			Some(value) => U::serialize_as(value, serializer),
			None => serializer.serialize_none(),
		}
	}
}

impl<'de, T, U: serde_with::DeserializeAs<'de, T>> serde_with::DeserializeAs<'de, Option<T>> for NotNull<U> {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
		U::deserialize_as(deserializer).map(Some)
	}
}

/// Take the member `key` out of `object`, keeping the others in order.
///
/// `Map::remove` moves the last member into the removed one's place once any crate in the build
/// enables serde_json's `preserve_order` (qlog does), which would reorder the members a catalog
/// keeps verbatim every time a relay decodes and re-encodes it.
pub(crate) fn take(object: &mut serde_json::Map<String, serde_json::Value>, key: &str) -> Option<serde_json::Value> {
	let mut taken = None;
	object.retain(|name, value| {
		if name != key {
			return true;
		}
		taken = Some(value.take());
		false
	});
	taken
}

/// An entry of a catalog map keyed by ID (a rendition, data track, or include), checked as it
/// decodes and versioned as it encodes.
pub(crate) trait Entry: serde::de::DeserializeOwned + serde::Serialize {
	/// The newest entry version this type can read. Most catalog entries still use the root
	/// version, while media renditions gained presentation windows in moq-hang-05.
	fn max_version() -> u64 {
		VERSION
	}

	/// Refuse a field out of the range its type allows.
	fn check(&self) -> crate::Result<()> {
		Ok(())
	}

	/// The oldest moq-hang draft that reads this entry correctly given its ID, or `None` while that
	/// is 3. Written as the entry's `version`.
	///
	/// Only a field an older reader would misread raises it; one it would merely ignore does not.
	fn version(&self, _id: &str) -> Option<u64> {
		None
	}

	/// Whether the entry keeps an unrecognized member named `version`, which would sit beside the
	/// computed one as a duplicate key.
	fn claims_version(&self) -> bool {
		false
	}
}

/// Decode a catalog map keyed by ID, skipping an entry newer than this reader and refusing the
/// catalog if any other entry is malformed.
///
/// An entry's `version` is read before the rest of it, since a newer draft may have reshaped the
/// entry; one above the entry type's supported version is skipped, and [`Catalog::skipped`](crate::catalog::Catalog::skipped)
/// reports it. Every other entry must be an object whose fields are in range; the error names the
/// entry. An unknown container or extension field is not malformed, so it never refuses the catalog.
pub(crate) fn deserialize_entries<'de, D, T>(deserializer: D) -> Result<std::collections::BTreeMap<String, T>, D::Error>
where
	D: serde::Deserializer<'de>,
	T: Entry,
{
	use serde::Deserialize;
	let entries = std::collections::BTreeMap::<String, serde_json::Value>::deserialize(deserializer)?;

	let decode = |mut value: serde_json::Value| -> crate::Result<Option<T>> {
		// Taken out rather than left to the entry: written versions are computed, never carried.
		if let Some(version) = value.as_object_mut().and_then(|entry| take(entry, "version"))
			&& serde_json::from_value::<u64>(version)? > T::max_version()
		{
			return Ok(None);
		}
		let config: T = deserialize_object(value)?;
		config.check()?;
		Ok(Some(config))
	};

	let mut decoded = std::collections::BTreeMap::new();
	for (id, value) in entries {
		match decode(value) {
			Ok(Some(config)) => {
				decoded.insert(id, config);
			}
			Ok(None) => {}
			Err(err) => return Err(serde::de::Error::custom(format!("malformed entry {id}: {err}"))),
		}
	}
	Ok(decoded)
}

/// Encode a catalog map keyed by ID, writing each entry's computed `version` ahead of its fields.
pub(crate) fn serialize_entries<S, T>(
	entries: &std::collections::BTreeMap<String, T>,
	serializer: S,
) -> Result<S::Ok, S::Error>
where
	S: serde::Serializer,
	T: Entry,
{
	#[derive(serde::Serialize)]
	struct Versioned<'a, T> {
		#[serde(skip_serializing_if = "Option::is_none")]
		version: Option<u64>,
		#[serde(flatten)]
		config: &'a T,
	}

	if let Some(id) = entries
		.iter()
		.find_map(|(id, config)| config.claims_version().then_some(id))
	{
		return Err(serde::ser::Error::custom(format!(
			"catalog entry {id} must not carry a member `version`"
		)));
	}

	// Refuse what decoding would, so a catalog built by hand never writes an entry readers drop.
	for (id, config) in entries {
		config
			.check()
			.map_err(|err| serde::ser::Error::custom(format!("malformed entry {id}: {err}")))?;
	}

	serializer.collect_map(entries.iter().map(|(id, config)| {
		let version = config.version(id);
		(id, Versioned { version, config })
	}))
}

#[cfg(test)]
mod limits_test;
