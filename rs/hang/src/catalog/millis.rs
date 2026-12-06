//! Whole-millisecond encoding for the catalog's duration fields.

use std::time::Duration;

use serde::Serializer;
use serde::de::Deserializer;
use serde::ser::Error as _;
use serde_with::{DeserializeAs, SerializeAs};

/// A [`serde_with`] adapter encoding a [`Duration`] as whole milliseconds, rounded up.
///
/// Every duration on the wire here is an upper bound a consumer sizes a buffer against, so
/// rounding down is the one direction that breaks it. A 44.1 kHz AAC frame is 23.2 ms, and
/// truncating advertises 23; anything under a millisecond truncates to 0, which reads as
/// "flushed immediately" rather than "a little".
///
/// The optional implementation is for jitter, delay, and the sync interval: zero decodes as
/// absent and is never written, and `null` is refused. Fields such as warmup, where zero is
/// meaningful, use `NotNull<MillisCeil>`.
///
/// A stated zero `jitter` or `delay` is a publisher pinning it (so it is never measured); the
/// field skips it with [`absent`], since a consumer reads zero and absent the same way.
pub(crate) struct MillisCeil;

/// Whether a `jitter` or `delay` is left off the wire: absent, or a stated zero, which a
/// consumer reads the same way.
pub(crate) fn absent(duration: &Option<Duration>) -> bool {
	duration.is_none_or(|duration| duration.is_zero())
}

impl SerializeAs<Duration> for MillisCeil {
	fn serialize_as<S: Serializer>(source: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
		let millis = source.as_nanos().div_ceil(1_000_000);
		let millis =
			u64::try_from(millis).map_err(|_| S::Error::custom("a duration too long to express in milliseconds"))?;
		crate::snapshot::Number::serialize_as(&millis, serializer)
	}
}

impl<'de> DeserializeAs<'de, Duration> for MillisCeil {
	fn deserialize_as<D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
		crate::snapshot::Number::deserialize_as(deserializer).map(Duration::from_millis)
	}
}

impl SerializeAs<Option<Duration>> for MillisCeil {
	fn serialize_as<S: Serializer>(source: &Option<Duration>, serializer: S) -> Result<S::Ok, S::Error> {
		let Some(duration) = source else {
			return serializer.serialize_none();
		};

		if duration.is_zero() {
			return Err(S::Error::custom("a duration of 0 has no meaning here; omit the field"));
		}

		Self::serialize_as(duration, serializer)
	}
}

impl<'de> DeserializeAs<'de, Option<Duration>> for MillisCeil {
	fn deserialize_as<D: Deserializer<'de>>(deserializer: D) -> Result<Option<Duration>, D::Error> {
		// Zero reads as absent, but `null` is refused like any other field's.
		let millis: u64 = crate::snapshot::Number::deserialize_as(deserializer)?;
		Ok((millis != 0).then(|| Duration::from_millis(millis)))
	}
}

#[cfg(test)]
mod test {
	use crate::catalog::Catalog;
	use std::str::FromStr;

	fn audio(jitter: Option<std::time::Duration>) -> Catalog {
		let mut catalog = Catalog::default();
		let mut config = crate::catalog::AudioConfig::new(crate::catalog::AudioCodec::Opus, 48_000, 2);
		config.jitter = jitter;
		catalog.audio.renditions.insert("audio".to_string(), config);
		catalog
	}

	#[test]
	fn text_rounds_up_and_normalizes_zero() {
		let mut catalog = Catalog::<()>::default();
		let mut text = crate::catalog::TextConfig::new(crate::catalog::TextFormat::Utf8);
		text.jitter = Some(std::time::Duration::from_micros(500));
		catalog.text.renditions.insert("caption".to_string(), text);
		let json = catalog.to_json().unwrap();
		assert!(json.contains(r#""jitter":1"#), "{json}");
		let json = json.replace(r#""jitter":1"#, r#""jitter":0"#);
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(parsed.text.renditions["caption"].jitter, None);
	}

	/// A sub-millisecond jitter must not reach the wire as 0: 0 means "flushed immediately",
	/// which is the one thing a consumer must not believe about a track that buffers.
	#[test]
	fn rounds_up() {
		// A 44.1 kHz AAC frame: 1024/44100 = 23.2 ms.
		let json = audio(Some(std::time::Duration::from_micros(23_220))).to_json().unwrap();
		assert!(json.contains(r#""jitter":24"#), "{json}");

		let json = audio(Some(std::time::Duration::from_micros(500))).to_json().unwrap();
		assert!(json.contains(r#""jitter":1"#), "{json}");

		// A whole number of milliseconds is left alone.
		let json = audio(Some(std::time::Duration::from_millis(20))).to_json().unwrap();
		assert!(json.contains(r#""jitter":20"#), "{json}");
	}

	/// A stated zero jitter or delay is omitted, since absent already means the same to a consumer,
	/// and reads back as absent. Both fields follow the one rule.
	#[test]
	fn zero_is_omitted() {
		let mut catalog = Catalog::<()>::default();
		let mut config = crate::catalog::AudioConfig::new(crate::catalog::AudioCodec::Opus, 48_000, 2);
		config.jitter = Some(std::time::Duration::ZERO);
		config.delay = Some(std::time::Duration::ZERO);
		catalog.audio.renditions.insert("audio".to_string(), config);
		let json = catalog.to_json().unwrap();
		assert!(!json.contains("delay") && !json.contains("jitter"), "{json}");
		let parsed = &Catalog::<()>::from_str(&json).unwrap().audio.renditions["audio"];
		assert_eq!((parsed.jitter, parsed.delay), (None, None));

		let config = catalog.audio.renditions.get_mut("audio").unwrap();
		config.jitter = Some(std::time::Duration::from_micros(500));
		config.delay = Some(std::time::Duration::from_micros(500));
		let json = catalog.to_json().unwrap();
		assert!(
			json.contains(r#""delay":1"#) && json.contains(r#""jitter":1"#),
			"{json}"
		);
	}

	/// A catalog carrying zero (a publisher that truncated a sub-millisecond value) reads as
	/// absent, which is the same thing it meant to say.
	#[test]
	fn zero_is_absent() {
		let json =
			r#"{"audio":{"renditions":{"audio":{"codec":"opus","sampleRate":48000,"numberOfChannels":2,"jitter":0}}}}"#;
		let catalog = Catalog::<()>::from_str(json).unwrap();
		assert_eq!(catalog.audio.renditions["audio"].jitter, None);

		// So it round-trips as an omission rather than failing to re-encode.
		assert!(!catalog.to_json().unwrap().contains("jitter"));
	}

	/// A duration past what `u64` milliseconds can carry is refused rather than clamped, so a
	/// consumer is never handed a bound smaller than the one the publisher meant.
	#[test]
	fn too_long_is_refused() {
		let err = audio(Some(std::time::Duration::MAX)).to_json().unwrap_err().to_string();
		assert!(err.contains("too long"), "{err}");
	}
}
