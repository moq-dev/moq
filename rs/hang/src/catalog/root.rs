//! This module contains the structs and functions for the MoQ catalog format
use crate::Result;
use crate::catalog::skipped::Probe;
use crate::catalog::{Audio, Binary, Json, PRIORITY, Text, Thumbnail, Video};
use serde::de::DeserializeOwned;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A catalog track, created by a broadcaster to describe the tracks available in a broadcast.
///
/// The base catalog carries the media sections (`video`, `audio`, `text`, `thumbnail`), the optional `sync`
/// section (the broadcast's one wall-clock mapping and join interval), the data sections
/// (`json`, `binary`) for application tracks that aren't media, plus `stats` naming the
/// publisher's media snapshot track, `echo` soliciting viewer feedback under a relative broadcast
/// prefix, and `include` naming whole broadcasts for explicit selection.
/// Applications extend it with their own root sections (e.g. `com.example.scte35`, or moq-mux's
/// `mpegts`) through `E`. The catalog
/// does not deny unknown fields, so a base consumer ignores the extra sections and an extended
/// catalog stays wire-compatible. See the `extension_roundtrip` test.
///
/// Every section this crate defines must have its shape when present, or decoding refuses the
/// whole catalog: a section that silently read as empty would hide a publisher bug. An
/// application's own root data goes under a namespaced key (`com.example.telemetry`) instead.
///
/// Marked `#[non_exhaustive]` so a future base section can be added without bumping the major
/// version. External callers start from [`Catalog::default`] and fill in the sections they
/// publish; struct-literal construction (with or without `..base`) is not available outside
/// this crate.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Catalog<E = ()> {
	/// Video track information with multiple renditions.
	///
	/// Contains a map of video track renditions that the viewer can choose from
	/// based on their preferences (resolution, bitrate, codec, etc). Omitted from the
	/// wire when it has no renditions.
	pub video: Video,

	/// Audio track information with multiple renditions.
	///
	/// Contains a map of audio track renditions that the viewer can choose from
	/// based on their preferences (codec, bitrate, language, etc). Omitted from the
	/// wire when it has no renditions.
	pub audio: Audio,

	/// The broadcast's timeline: its clock and join interval.
	///
	/// Omitted from the wire when it holds nothing. See [`Timeline`](crate::catalog::Timeline).
	pub sync: crate::catalog::Timeline,

	/// Text (caption/subtitle) track information with multiple renditions.
	///
	/// Contains a map of text track renditions that the viewer can choose from
	/// based on their preferences (language, role). Omitted from the wire when empty, so a
	/// broadcast without captions stays byte-identical to before this section existed.
	pub text: Text,

	/// Still image renditions, omitted when empty.
	pub thumbnail: Thumbnail,

	/// JSON tracks: application data published as live JSON documents or logs.
	///
	/// Omitted from the wire when empty, so a media-only catalog is unchanged.
	pub json: Json,

	/// Binary tracks: application data published as opaque payloads.
	///
	/// Omitted from the wire when empty, so a media-only catalog is unchanged.
	pub binary: Binary,

	/// The publisher's optional media snapshot track.
	pub stats: Option<crate::catalog::Stats>,

	/// The optional prefix soliciting viewer feedback broadcasts.
	#[deprecated(note = "Replaced by `hang::feedback` over `LISTEN`/`PUBLISH` in 0.23.0.")]
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	pub echo: Option<crate::catalog::Echo>,

	/// Whole broadcasts listed for explicit, lazy selection, keyed by include ID.
	///
	/// Each shares this catalog's PTS timeline and root settings, including `sync.clock` and
	/// `sync.interval`; its own settings are ignored. Listing one subscribes to nothing;
	/// see [`Include`](crate::catalog::Include). Omitted from the wire when empty.
	pub include: std::collections::BTreeMap<String, crate::catalog::Include>,

	/// Application-defined root sections, flattened alongside the base catalog sections.
	///
	/// The root `version` and every section name are reserved: serializing fails if the extension
	/// names one.
	pub ext: E,

	/// The entries decoding skipped because a newer moq-hang draft defines them.
	///
	/// Filled when a catalog is decoded and never written.
	pub skipped: crate::catalog::Skipped,
}

// Named once here, since the serde derive repeats a field's type where no lint attribute reaches.
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
type Echo = crate::catalog::Echo;

/// The wire shape of [`Catalog`]: its sections, without the root `version`.
///
/// The root `version` is the oldest moq-hang draft that reads the catalog correctly, absent while
/// that is 3. [`Probe`] checks it before any section is decoded. No moq-hang-04 field reshapes the
/// root, so this crate never writes it; a field one entry uses raises that entry's `version`.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize)]
// Field defaults rather than a container one: a remote container default would be a `Catalog`.
#[serde(remote = "Catalog", rename_all = "camelCase")]
#[serde(bound(serialize = "E: Serialize", deserialize = "E: DeserializeOwned + Default"))]
struct Wire<E> {
	#[serde(
		default,
		skip_serializing_if = "Video::is_empty",
		deserialize_with = "crate::catalog::deserialize_object"
	)]
	video: Video,

	#[serde(
		default,
		skip_serializing_if = "Audio::is_empty",
		deserialize_with = "crate::catalog::deserialize_object"
	)]
	audio: Audio,

	#[serde(
		default,
		skip_serializing_if = "crate::catalog::Timeline::is_empty",
		deserialize_with = "crate::catalog::deserialize_object"
	)]
	sync: crate::catalog::Timeline,

	#[serde(
		default,
		skip_serializing_if = "Text::is_empty",
		deserialize_with = "crate::catalog::deserialize_object"
	)]
	text: Text,

	#[serde(
		default,
		skip_serializing_if = "Thumbnail::is_empty",
		deserialize_with = "crate::catalog::deserialize_object"
	)]
	thumbnail: Thumbnail,

	#[serde(
		default,
		skip_serializing_if = "Json::is_empty",
		deserialize_with = "crate::catalog::deserialize_object"
	)]
	json: Json,

	#[serde(
		default,
		skip_serializing_if = "Binary::is_empty",
		deserialize_with = "crate::catalog::deserialize_object"
	)]
	binary: Binary,

	#[serde(default, deserialize_with = "crate::catalog::deserialize_some")]
	stats: Option<crate::catalog::Stats>,

	#[serde(default, deserialize_with = "crate::catalog::deserialize_some")]
	echo: Option<Echo>,

	#[serde(
		default,
		skip_serializing_if = "std::collections::BTreeMap::is_empty",
		deserialize_with = "crate::catalog::deserialize_entries",
		serialize_with = "crate::catalog::serialize_entries"
	)]
	include: std::collections::BTreeMap<String, crate::catalog::Include>,

	#[serde(flatten, serialize_with = "serialize_ext")]
	ext: E,

	// Filled from `Probe` by `Catalog::from_value`.
	#[serde(skip)]
	skipped: crate::catalog::Skipped,
}

/// The root members this specification defines: `version` and each [`Wire`] section.
pub(crate) const RESERVED: [&str; 11] = [
	"version",
	"video",
	"audio",
	"sync",
	"text",
	"thumbnail",
	"json",
	"binary",
	"stats",
	"echo",
	"include",
];

/// Refuse an extension member the specification reserves. One beside a section would write a
/// duplicate key that a reader resolves to either copy, and an extension `version` would claim a
/// newer draft that a reader refuses.
fn serialize_ext<E: Serialize, S: serde::Serializer>(ext: &E, serializer: S) -> std::result::Result<S::Ok, S::Error> {
	use serde::ser::Error;

	// Inspected as a `Value` but written from `ext` itself, which keeps its member order.
	let value = serde_json::to_value(ext).map_err(S::Error::custom)?;
	if let Some(key) = RESERVED.into_iter().find(|key| value.get(key).is_some()) {
		return Err(S::Error::custom(format!(
			"catalog extension must not name the reserved member `{key}`"
		)));
	}
	ext.serialize(serializer)
}

// Exhaustive on both sides, so a `Catalog` field missing from `Wire` fails to compile.
impl<E> From<Wire<E>> for Catalog<E> {
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	fn from(wire: Wire<E>) -> Self {
		let Wire {
			video,
			audio,
			sync,
			text,
			thumbnail,
			json,
			binary,
			stats,
			echo,
			include,
			ext,
			skipped,
		} = wire;
		Self {
			video,
			audio,
			sync,
			text,
			thumbnail,
			json,
			binary,
			stats,
			echo,
			include,
			ext,
			skipped,
		}
	}
}

impl<E: Serialize> Serialize for Catalog<E> {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		Wire::serialize(self, serializer)
	}
}

impl<'de, E: DeserializeOwned + Default> Deserialize<'de> for Catalog<E> {
	/// Buffered, so every `version` is read before any section, which a newer draft may have
	/// reshaped. An entry needing a newer draft is skipped and listed in [`skipped`](Self::skipped).
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
		Self::from_value(deserialize_strict(deserializer)?).map_err(serde::de::Error::custom)
	}
}

/// Deserialize a JSON value while refusing an object repeating a member, which a
/// [`Value`](serde_json::Value) would silently collapse to its last. Without it,
/// `{"version":5,"version":3}` would read as 3.
pub(crate) fn deserialize_strict<'de, D: serde::Deserializer<'de>>(
	deserializer: D,
) -> std::result::Result<serde_json::Value, D::Error> {
	struct Strict;

	impl<'de> serde::de::DeserializeSeed<'de> for Strict {
		type Value = serde_json::Value;

		fn deserialize<D: serde::Deserializer<'de>>(
			self,
			deserializer: D,
		) -> std::result::Result<Self::Value, D::Error> {
			deserializer.deserialize_any(self)
		}
	}

	impl<'de> serde::de::Visitor<'de> for Strict {
		type Value = serde_json::Value;

		fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
			f.write_str("any JSON value")
		}

		fn visit_bool<E>(self, v: bool) -> std::result::Result<Self::Value, E> {
			Ok(v.into())
		}

		fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
			Ok(v.into())
		}

		fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
			Ok(v.into())
		}

		fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E> {
			Ok(serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, serde_json::Value::Number))
		}

		fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
			Ok(v.into())
		}

		fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
			Ok(v.into())
		}

		fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
			Ok(serde_json::Value::Null)
		}

		fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
			Ok(serde_json::Value::Null)
		}

		fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
			let mut items = Vec::new();
			while let Some(item) = seq.next_element_seed(Strict)? {
				items.push(item);
			}
			Ok(items.into())
		}

		fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
			let mut object = serde_json::Map::new();
			while let Some((key, value)) = map.next_entry_seed(std::marker::PhantomData::<String>, Strict)? {
				if object.insert(key.clone(), value).is_some() {
					return Err(serde::de::Error::custom(format!("duplicate member `{key}`")));
				}
			}
			Ok(object.into())
		}
	}

	serde::de::DeserializeSeed::deserialize(Strict, deserializer)
}

impl Catalog<()> {
	/// The default name for the catalog track.
	pub const DEFAULT_NAME: &str = "catalog.json";

	/// Track properties for creating the catalog track via
	/// [`create_track`](moq_net::broadcast::Producer::create_track) at
	/// [`DEFAULT_NAME`](Self::DEFAULT_NAME).
	///
	/// Timed in milliseconds, so snapshots share the broadcast clock with media, fresh for the media's
	/// [`MAX_AGE`](crate::container::MAX_AGE), so a reader playing behind the live edge still
	/// receives each update it holds until its timestamp, and
	/// [compressed](moq_net::track::Info::compression), since catalog JSON is small and repetitive.
	pub fn default_track_info() -> moq_net::track::Info {
		moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(crate::container::MAX_AGE)
			.with_priority(PRIORITY.catalog)
			.with_compression(moq_net::track::Compression::Deflate)
	}

	/// The subscription preferences used for the catalog track (high priority so
	/// it preempts media tracks).
	pub fn default_subscription() -> moq_net::track::Subscription {
		moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::default().with_priority(PRIORITY.catalog)])
	}
}

impl<E> Catalog<E> {
	/// Refuse a catalog with an ID naming both a video and an audio rendition, or with a
	/// rendition field out of range, such as a zero sample rate or a projection out of bounds.
	///
	/// Decoding already runs this, so it catches a catalog built by hand.
	pub fn check_renditions(&self) -> Result<()> {
		use crate::catalog::Entry;

		if let Some(id) = self
			.video
			.renditions
			.keys()
			.find(|id| self.audio.renditions.contains_key(*id))
		{
			return Err(crate::Error::DuplicateRendition(id.clone()));
		}
		for config in self.video.renditions.values() {
			config.check()?;
		}
		for config in self.audio.renditions.values() {
			config.check()?;
		}
		for config in self.thumbnail.renditions.values() {
			config.check()?;
		}
		Ok(())
	}

	/// Copy every section into a catalog with no application extension.
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	pub fn without_ext(&self) -> Catalog<()> {
		// Destructured without `..`, so a new field fails to compile until it is carried over.
		let Catalog {
			video,
			audio,
			sync,
			text,
			thumbnail,
			json,
			binary,
			stats,
			echo,
			include,
			ext: _,
			skipped,
		} = self;
		Catalog {
			video: video.clone(),
			audio: audio.clone(),
			sync: *sync,
			text: text.clone(),
			thumbnail: thumbnail.clone(),
			json: json.clone(),
			binary: binary.clone(),
			stats: stats.clone(),
			echo: echo.clone(),
			include: include.clone(),
			ext: (),
			skipped: skipped.clone(),
		}
	}
}

impl<E: DeserializeOwned + Default> FromStr for Catalog<E> {
	type Err = crate::Error;

	/// Parse a catalog from a string.
	///
	/// Fails with [`Error::UnsupportedVersion`](crate::Error::UnsupportedVersion) if the catalog
	/// needs a newer moq-hang draft than this crate reads.
	fn from_str(s: &str) -> Result<Self> {
		Self::from_slice(s.as_bytes())
	}
}

impl<E: DeserializeOwned + Default> Catalog<E> {
	/// Subscribe to catalog updates on a broadcast, reading only the newest.
	///
	/// For a reader that applies each update on arrival; one that holds updates until their
	/// timestamp builds a [`Consumer`](super::Consumer) with its playout delay.
	///
	/// Fails here, not on the first read, when the catalog track is refused or missing.
	#[cfg(feature = "async")]
	pub async fn subscribe(broadcast: &moq_net::broadcast::Consumer) -> Result<super::Consumer<E>> {
		let track = broadcast.track(Catalog::DEFAULT_NAME)?;
		// Resolved on the consumer's own subscription, so a refusal fails here with no extra request.
		let mut consumer = super::Consumer::new(track, std::time::Duration::ZERO);
		consumer.info().await?;
		Ok(consumer)
	}

	/// Parse a catalog from a slice of bytes.
	///
	/// Fails with [`Error::UnsupportedVersion`](crate::Error::UnsupportedVersion) if the catalog
	/// needs a newer moq-hang draft than this crate reads.
	pub fn from_slice(v: &[u8]) -> Result<Self> {
		// Probed straight from the bytes first, so an unsupported root `version` is reported before
		// any other fault; `deserialize_strict` then refuses a repeated member, which a `Value` would collapse.
		Probe::from_slice(v)?.check()?;
		let mut deserializer = serde_json::Deserializer::from_slice(v);
		let value = deserialize_strict(&mut deserializer)?;
		deserializer.end()?;
		Self::from_value(value)
	}

	/// Parse a catalog from a reader.
	///
	/// Fails with [`Error::UnsupportedVersion`](crate::Error::UnsupportedVersion) if the catalog
	/// needs a newer moq-hang draft than this crate reads.
	pub fn from_reader(mut reader: impl std::io::Read) -> Result<Self> {
		let mut buf = Vec::new();
		reader.read_to_end(&mut buf).map_err(serde_json::Error::io)?;
		Self::from_slice(&buf)
	}

	/// Parse a catalog from a JSON value.
	///
	/// Fails with [`Error::UnsupportedVersion`](crate::Error::UnsupportedVersion) if the catalog
	/// needs a newer moq-hang draft than this crate reads. Every `version` is read before any
	/// section, which the newer draft may have reshaped; an entry needing a newer draft is
	/// skipped and reported in [`skipped`](Self::skipped).
	pub(crate) fn from_value(mut value: serde_json::Value) -> Result<Self> {
		let probe = Probe::from_value(&value)?;
		probe.check()?;
		// Checked, so taken out of what an extension would otherwise receive.
		if let Some(root) = value.as_object_mut() {
			crate::catalog::take(root, "version");
		}
		let mut catalog: Self = Wire::deserialize(value)?;
		catalog.check_renditions()?;
		catalog.skipped = probe.skipped;
		Ok(catalog)
	}
}

impl<E: Serialize> Catalog<E> {
	/// Serialize the catalog to a JSON string.
	pub fn to_json(&self) -> Result<String> {
		Ok(serde_json::to_string(self)?)
	}

	/// Serialize the catalog to a vector of bytes.
	pub fn to_vec(&self) -> Result<Vec<u8>> {
		Ok(serde_json::to_vec(self)?)
	}

	/// Serialize the catalog to a writer.
	pub fn to_writer(&self, writer: impl std::io::Write) -> Result<()> {
		Ok(serde_json::to_writer(writer, self)?)
	}
}

#[cfg(test)]
mod test;
