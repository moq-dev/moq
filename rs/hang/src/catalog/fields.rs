//! Checks each catalog wire object's field names against `fixtures/catalog-fields.json`, which
//! `js/hang/src/catalog/fields.test.ts` checks its Zod schemas against too, so a field added or
//! renamed on one side fails both languages' tests until the other side and the list match.

use super::*;
use serde::Deserialize;
use std::cell::Cell;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
	/// The wire keys of each object, sorted.
	fields: BTreeMap<String, Vec<String>>,
	/// A catalog setting every field of the objects whose derive reports no field list.
	catalog: serde_json::Value,
}

fn fixture() -> Fixture {
	serde_json::from_str(include_str!("../../fixtures/catalog-fields.json")).unwrap()
}

/// Records the field names a derived `Deserialize` passes to `deserialize_struct`, then
/// stops it: every other request, and the struct request itself, fails.
struct Capture<'a>(&'a Cell<&'static [&'static str]>);

impl<'de> serde::Deserializer<'de> for Capture<'_> {
	type Error = serde::de::value::Error;

	fn deserialize_any<V: serde::de::Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
		Err(serde::de::Error::custom("not a struct"))
	}

	fn deserialize_struct<V: serde::de::Visitor<'de>>(
		self,
		_: &'static str,
		fields: &'static [&'static str],
		_: V,
	) -> Result<V::Value, Self::Error> {
		self.0.set(fields);
		Err(serde::de::Error::custom("captured"))
	}

	serde::forward_to_deserialize_any! {
		bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
		option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier
		ignored_any
	}
}

/// The field names `T`'s derived `Deserialize` accepts, sorted. Empty for a struct with a
/// `#[serde(flatten)]` field, which deserializes as a map.
fn fields<T: for<'de> Deserialize<'de>>() -> Vec<String> {
	let captured = Cell::new(&[][..]);
	// Always an error: `Capture` answers no request. The names come from `captured`.
	let _ = T::deserialize(Capture(&captured));
	let mut fields: Vec<_> = captured.get().iter().map(ToString::to_string).collect();
	fields.sort_unstable();
	fields
}

#[test]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
fn structs() {
	let expected = fixture().fields;
	let actual = [
		("video", fields::<Video>()),
		("videoConfig", fields::<VideoConfig>()),
		("display", fields::<Display>()),
		("color", fields::<Color>()),
		("mastering", fields::<Mastering>()),
		("chromaticity", fields::<Chromaticity>()),
		("contentLight", fields::<ContentLight>()),
		("audio", fields::<Audio>()),
		("audioConfig", fields::<AudioConfig>()),
		("text", fields::<Text>()),
		("textConfig", fields::<TextConfig>()),
		("thumbnail", fields::<Thumbnail>()),
		("thumbnailConfig", fields::<ThumbnailConfig>()),
		("json", fields::<Json>()),
		("binary", fields::<Binary>()),
		("timeline", fields::<Timeline>()),
		("clock", fields::<Clock>()),
		("stats", fields::<Stats>()),
		("echo", fields::<Echo>()),
		("include", fields::<Include>()),
	];
	// The rest are checked by `flattened`.
	let mut names: Vec<_> = actual.iter().map(|(name, _)| *name).collect();
	names.extend(["root", "jsonConfig", "binaryConfig"]);
	names.sort_unstable();
	assert_eq!(names, expected.keys().map(String::as_str).collect::<Vec<_>>());
	for (name, actual) in actual {
		assert_eq!(actual, expected[name], "{name}");
	}
}

/// The sorted keys of a serialized object.
fn keys(value: impl serde::Serialize) -> Vec<String> {
	let serde_json::Value::Object(object) = serde_json::to_value(value).unwrap() else {
		panic!("not an object");
	};
	let mut keys: Vec<_> = object.keys().cloned().collect();
	keys.sort_unstable();
	keys
}

/// The root, `JsonConfig`, and `BinaryConfig` flatten their unknown members, so their derive
/// reports no field list. Instead the fixture's catalog sets every field: each is read rather
/// than left as an unknown member, and written back. Each is destructured without `..`, so a
/// new field fails to compile until the fixture sets it and the lists name it.
#[test]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
fn flattened() {
	let Fixture { fields, catalog } = fixture();
	let mut version = catalog.clone();
	version.as_object_mut().unwrap().retain(|key, _| key == "version");
	let catalog = Catalog::<serde_json::Map<String, serde_json::Value>>::from_value(catalog).unwrap();
	assert!(catalog.ext.is_empty(), "unread root members: {:?}", catalog.ext);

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
	} = &catalog;
	assert!(!video.is_empty() && !audio.is_empty() && !sync.is_empty() && !text.is_empty());
	assert!(!thumbnail.is_empty());
	assert!(!json.is_empty() && !binary.is_empty() && stats.is_some() && echo.is_some() && !include.is_empty());
	assert!(skipped.is_empty());
	// `version` is read before any section and never written back.
	let mut root = keys(&catalog);
	root.extend(keys(&version));
	root.sort_unstable();
	assert_eq!(root, fields["root"]);
	let mut reserved = super::root::RESERVED.map(String::from).to_vec();
	reserved.sort_unstable();
	assert_eq!(reserved, fields["root"], "RESERVED");

	let JsonConfig {
		broadcast,
		track,
		mode: _,
		start,
		end,
		timescale,
		schema,
		bitrate,
		jitter,
		delay,
		extra,
	} = &json.tracks["all"];
	assert!(broadcast.is_some() && track.is_some() && schema.is_some());
	assert!(bitrate.is_some() && jitter.is_some() && delay.is_some());
	assert_eq!((*start, *end, *timescale), (Some(100), Some(200), 48_000));
	assert!(extra.is_empty(), "unread json members: {extra:?}");
	assert_eq!(keys(&json.tracks["all"]), fields["jsonConfig"]);

	let BinaryConfig {
		broadcast,
		track,
		mode: _,
		start,
		end,
		timescale,
		mime,
		bitrate,
		jitter,
		delay,
		extra,
	} = &binary.tracks["all"];
	assert!(broadcast.is_some() && track.is_some() && mime.is_some());
	assert!(bitrate.is_some() && jitter.is_some() && delay.is_some());
	assert_eq!((*start, *end, *timescale), (Some(100), Some(200), 48_000));
	assert!(extra.is_empty(), "unread binary members: {extra:?}");
	assert_eq!(keys(&binary.tracks["all"]), fields["binaryConfig"]);
}
