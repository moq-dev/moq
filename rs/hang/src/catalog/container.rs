use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_with::{base64::Base64, serde_as};

/// Container format for frame timestamp encoding and frame payload structure.
///
/// JSON examples:
/// ```json
/// { "kind": "cmaf", "init": "<base64-encoded ftyp+moov>" }
/// { "kind": "loc" }
/// ```
///
/// An unrecognized `kind` decodes to [`Container::Unknown`] instead of failing, so one
/// rendition using a future container does not take down the rest of the catalog. Such a
/// rendition must be ignored by consumers. A `kind` that is absent or not a string is malformed.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub enum Container {
	/// A QUIC varint timestamp prefix followed by the raw codec payload.
	/// Timestamps are in microseconds.
	#[default]
	Legacy,

	/// Fragmented MP4: each frame is a complete moof+mdat fragment.
	Cmaf {
		/// CMAF init segment (ftyp+moov). Encoded as base64 over the wire.
		init: Bytes,
	},

	/// Low Overhead Container (draft-ietf-moq-loc): each frame is a small
	/// property block followed by the codec payload.
	Loc,

	/// No container header: each frame is the raw codec payload and its presentation
	/// timestamp is the MoQ transport timestamp (DTS == PTS). Requires a timed track.
	Raw,

	/// A QUIC varint composition time offset (CTS, in the track's timescale) followed
	/// by the raw codec payload; PTS is transport timestamp + CTS. Requires a timed track.
	Cts,

	/// A container this build does not recognize, preserved verbatim.
	Unknown(UnknownContainer),
}

impl Container {
	/// A container of `kind` this build does not recognize, such as another catalog's packaging
	/// carried through a conversion. Consumers ignore its renditions.
	///
	/// `kind` should not be one this build recognizes: one that is reads back as that container.
	pub fn unknown(kind: impl Into<String>) -> Self {
		let kind = kind.into();
		debug_assert!(
			!matches!(kind.as_str(), "legacy" | "cmaf" | "loc" | "raw" | "cts"),
			"`{kind}` is a recognized container"
		);
		let mut fields = serde_json::Map::new();
		fields.insert("kind".to_string(), serde_json::Value::String(kind));
		Self::Unknown(UnknownContainer(fields))
	}
}

/// The raw JSON of a container whose `kind` is not recognized.
///
/// Kept intact so a relay or transcoder that reparses and republishes a catalog round-trips
/// the rendition byte-for-byte rather than corrupting it.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownContainer(serde_json::Map<String, serde_json::Value>);

impl UnknownContainer {
	/// The `kind` as it appeared on the wire.
	pub fn kind(&self) -> &str {
		// Deserialize refuses a container without a string kind, so this is never empty.
		self.0
			.get("kind")
			.and_then(serde_json::Value::as_str)
			.unwrap_or_default()
	}

	/// The full JSON object, including `kind`.
	pub fn fields(&self) -> &serde_json::Map<String, serde_json::Value> {
		&self.0
	}
}

/// The containers this build knows how to encode and decode.
///
/// Split out so the tagged representation stays derived while [`Container`] keeps a catch-all.
#[serde_as]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(tag = "kind")]
enum Known {
	#[serde(rename = "legacy")]
	Legacy,
	Cmaf {
		#[serde_as(as = "Base64")]
		init: Bytes,
	},
	Loc,
	Raw,
	Cts,
}

impl Serialize for Container {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		let known = match self {
			Self::Legacy => Known::Legacy,
			// Bytes is refcounted, so this clone is cheap.
			Self::Cmaf { init } => Known::Cmaf { init: init.clone() },
			Self::Loc => Known::Loc,
			Self::Raw => Known::Raw,
			Self::Cts => Known::Cts,
			Self::Unknown(unknown) => return unknown.0.serialize(serializer),
		};

		known.serialize(serializer)
	}
}

impl<'de> Deserialize<'de> for Container {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let object = serde_json::Map::deserialize(deserializer)?;

		// Only route to the derived enum for kinds we know, so a malformed known container is
		// still a hard error instead of silently becoming Unknown.
		match object.get("kind").and_then(serde_json::Value::as_str) {
			Some("legacy" | "cmaf" | "loc" | "raw" | "cts") => {
				let known = Known::deserialize(serde_json::Value::Object(object)).map_err(de::Error::custom)?;
				Ok(match known {
					Known::Legacy => Self::Legacy,
					Known::Cmaf { init } => Self::Cmaf { init },
					Known::Loc => Self::Loc,
					Known::Raw => Self::Raw,
					Known::Cts => Self::Cts,
				})
			}
			Some(_) => Ok(Self::Unknown(UnknownContainer(object))),
			None => Err(de::Error::custom("container `kind` must be a string")),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn legacy_roundtrip() {
		let parsed: Container = serde_json::from_str(r#"{"kind":"legacy"}"#).unwrap();
		assert_eq!(parsed, Container::Legacy);
		assert_eq!(serde_json::to_string(&parsed).unwrap(), r#"{"kind":"legacy"}"#);
	}

	#[test]
	fn cmaf_roundtrip() {
		let parsed: Container = serde_json::from_str(r#"{"kind":"cmaf","init":"AAEC"}"#).unwrap();
		assert_eq!(
			parsed,
			Container::Cmaf {
				init: Bytes::from_static(&[0, 1, 2])
			}
		);
		assert_eq!(
			serde_json::to_string(&parsed).unwrap(),
			r#"{"kind":"cmaf","init":"AAEC"}"#
		);
	}

	#[test]
	fn loc_roundtrip() {
		let parsed: Container = serde_json::from_str(r#"{"kind":"loc"}"#).unwrap();
		assert_eq!(parsed, Container::Loc);
		assert_eq!(serde_json::to_string(&parsed).unwrap(), r#"{"kind":"loc"}"#);
	}

	#[test]
	fn raw_and_cts_roundtrip() {
		let raw: Container = serde_json::from_str(r#"{"kind":"raw"}"#).unwrap();
		assert_eq!(raw, Container::Raw);
		assert_eq!(serde_json::to_string(&raw).unwrap(), r#"{"kind":"raw"}"#);

		let cts: Container = serde_json::from_str(r#"{"kind":"cts"}"#).unwrap();
		assert_eq!(cts, Container::Cts);
		assert_eq!(serde_json::to_string(&cts).unwrap(), r#"{"kind":"cts"}"#);
	}

	#[test]
	fn unknown_roundtrip() {
		// Keys are sorted because serde_json::Map is a BTreeMap by default.
		let json = r#"{"extra":{"nested":[1,2]},"flag":true,"kind":"future"}"#;
		let parsed: Container = serde_json::from_str(json).unwrap();

		let Container::Unknown(unknown) = &parsed else {
			panic!("expected unknown: {parsed:?}");
		};
		assert_eq!(unknown.kind(), "future");
		assert_eq!(unknown.fields().len(), 3);

		assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
	}

	#[test]
	fn unknown_constructor_roundtrips() {
		let container = Container::unknown("eventtimeline");
		let Container::Unknown(unknown) = &container else {
			panic!("expected unknown: {container:?}");
		};
		assert_eq!(unknown.kind(), "eventtimeline");

		let json = serde_json::to_string(&container).unwrap();
		assert_eq!(json, r#"{"kind":"eventtimeline"}"#);
		assert_eq!(serde_json::from_str::<Container>(&json).unwrap(), container);
	}

	#[test]
	fn malformed_known_kind_errors() {
		// cmaf without init is not a valid cmaf container and must not degrade to Unknown.
		serde_json::from_str::<Container>(r#"{"kind":"cmaf"}"#).unwrap_err();
	}

	#[test]
	fn kindless_container_errors() {
		for json in [r#"{}"#, r#"{"kind":5}"#, r#"{"kind":null}"#] {
			serde_json::from_str::<Container>(json).unwrap_err();
		}
	}
}
