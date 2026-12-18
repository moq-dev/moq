//! MSF (MOQT Streaming Format) catalog types.
//!
//! This crate provides types for the MSF catalog format as defined in
//! draft-ietf-moq-msf-01, with additional support for CMAF packaging
//! from draft-ietf-moq-cmsf-00.
//!
//! [`Catalog`] is a version-agnostic snapshot of tracks. The wire details are
//! hidden behind (de)serialization: parsing accepts both draft-00 (numeric
//! `version`, inline `initData`) and draft-01 (string `version`, with init data
//! held in a root `initDataList` and referenced per-track by `initRef`).
//! Serializing always emits the newest draft, and init data is resolved to
//! inline [`Track::init_data`] either way, so callers never touch the version
//! or the init-data indirection. draft-00's `generatedAt` and `isComplete`
//! fields stay available as version-neutral catalog fields.
//!
//! References:
//! - <https://www.ietf.org/archive/id/draft-ietf-moq-msf-01.txt>
//! - <https://www.ietf.org/archive/id/draft-ietf-moq-cmsf-00.txt>

#![warn(missing_docs)]

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_with::DurationMilliSecondsWithFrac;

/// Test support for the `fuzz/` harness: the target body and its seeds.
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;

/// The default track name for the MSF catalog.
pub const DEFAULT_NAME: &str = "catalog";

/// Maximum serialized catalog bytes, and maximum initData bytes summed across resolved tracks.
const MAX_CATALOG_BYTES: usize = 32 * 1024 * 1024;

/// A snapshot of an MSF catalog: the tracks currently in a broadcast.
///
/// This is a version-agnostic view. The on-wire details (the catalog `version`
/// field, and draft-01's `initDataList`/`initRef` indirection for initialization
/// data) are handled during (de)serialization, so callers only ever see
/// resolved tracks with inline [`Track::init_data`]. Parsing accepts both
/// draft-00 and draft-01 catalogs; serializing always emits the newest draft.
///
/// Generic over an application extension `E` (defaulting to `()` for none), which is
/// serialized as a flat union with the members MSF defines: `ext`'s own members and
/// `tracks` share one JSON object on the wire. See [`CatalogExt`].
///
/// Marked `#[non_exhaustive]` because the MSF drafts continue to grow optional
/// root fields. External callers build a catalog with [`Catalog::new`] or
/// [`Catalog::default`] and then assign whichever optional fields they need.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Catalog<E: CatalogExt = ()> {
	/// Catalog generation time as Unix epoch milliseconds.
	pub generated_at: Option<u64>,

	/// Whether the broadcast has finished and no more tracks will appear.
	pub is_complete: bool,

	/// The tracks in this catalog snapshot.
	pub tracks: Vec<Track>,

	/// The application extension: root members beyond the ones MSF defines.
	pub ext: E,
}

/// An application's catalog extension: a plain serde struct of extra root members,
/// serialized as a flat union with the members MSF itself defines.
///
/// Any type that serializes to a JSON object qualifies, so a caller names its own
/// struct and never touches `serde_json`:
///
/// ```
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize, Clone, Default)]
/// struct Mpegts {
///     program_number: u16,
/// }
///
/// #[derive(Serialize, Deserialize, Clone, Default)]
/// struct MpegtsExt {
///     #[serde(skip_serializing_if = "Option::is_none")]
///     mpegts: Option<Mpegts>,
/// }
///
/// let mut catalog = moq_msf::Catalog::<MpegtsExt>::default();
/// catalog.ext.mpegts = Some(Mpegts { program_number: 1 });
/// ```
///
/// `()` is the no-extension case, so [`Catalog<()>`] carries only what MSF defines and
/// drops the rest. For passthrough of members that aren't known at compile time, use
/// `serde_json::Map<String, serde_json::Value>`, which keeps them verbatim.
///
/// An extension MUST NOT name a member after one MSF defines (`version`, `generatedAt`,
/// `isComplete`, `tracks`, `initDataList`): serializing such a catalog fails rather than
/// write a duplicate key.
pub trait CatalogExt: Serialize + serde::de::DeserializeOwned + Default + Clone + Send + Unpin + 'static {}

// Blanket, so a caller writes no impl: naming the trait is only about readable bounds.
impl<T: Serialize + serde::de::DeserializeOwned + Default + Clone + Send + Unpin + 'static> CatalogExt for T {}

/// A single track in the MSF catalog.
///
/// Marked `#[non_exhaustive]` because the CMSF/MSF drafts continue to grow
/// optional fields. External callers build a track with [`Track::new`] and
/// then assign whichever optional fields they need; struct-literal
/// construction (with or without `..base`) is not available outside this
/// crate.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Track {
	/// Unique track name (case-sensitive).
	pub name: String,

	/// The track's absolute namespace; absent inherits the catalog's namespace.
	pub namespace: Option<String>,

	/// Packaging mode.
	pub packaging: Packaging,

	/// MPEG-2 TS carriage mode, such as `unmodified-program` or `unmodified-multiplex`.
	#[serde(rename = "mpeg2tsMode")]
	pub mpeg2ts_mode: Option<String>,

	/// MPEG-2 TS source packet size in bytes.
	#[serde(rename = "mpeg2tsPacketSize")]
	pub mpeg2ts_packet_size: Option<u16>,

	/// MPEG-2 TS program number, or the reference program of a multiplex.
	#[serde(rename = "mpeg2tsProgramNumber")]
	pub mpeg2ts_program_number: Option<u16>,

	/// PID carrying the reference program clock.
	#[serde(rename = "mpeg2tsPcrPid")]
	pub mpeg2ts_pcr_pid: Option<u16>,

	/// Whether every group's first object contains a random access point.
	#[serde(rename = "mpeg2tsRandomAccess")]
	pub mpeg2ts_random_access: Option<bool>,

	/// MPEG-2 TS stuffing target in bits per second, for derived tracks.
	#[serde(rename = "mpeg2tsMuxRate")]
	pub mpeg2ts_mux_rate: Option<u64>,

	/// Whether new objects will be appended.
	///
	/// draft-00 marks this required, but its own examples omit it on
	/// `mediatimeline`/`eventtimeline` tracks, so we default to `false` when
	/// absent rather than reject the whole catalog.
	#[serde(default)]
	pub is_live: bool,

	/// Content role.
	pub role: Option<Role>,

	/// A human-readable label for the track.
	pub label: Option<String>,

	/// The BCP-47 language tag of the track.
	pub lang: Option<String>,

	/// WebCodecs codec string.
	pub codec: Option<String>,

	/// Video frame width in pixels.
	pub width: Option<u32>,

	/// Video frame height in pixels.
	pub height: Option<u32>,

	/// Video frame rate.
	pub framerate: Option<f64>,

	/// Audio sample rate in Hz.
	pub samplerate: Option<u32>,

	/// Audio channel configuration.
	pub channel_config: Option<String>,

	/// Bitrate in bits per second.
	pub bitrate: Option<u64>,

	/// Resolved base64 initialization data, shared by tracks with the same `initRef`.
	///
	/// On the wire this is carried indirectly through draft-01's `initDataList` +
	/// `initRef`; [`Catalog`] (de)serialization resolves it so callers always see
	/// the inline payload here. draft-00's inline `initData` is also accepted.
	pub init_data: Option<Arc<str>>,

	/// Wire-only pointer into the catalog's `initDataList` (draft-01). Populated
	/// only while (de)serializing; resolved into `init_data` on parse and never
	/// surfaced to callers.
	init_ref: Option<String>,

	/// Render group for synchronized playback.
	pub render_group: Option<u32>,

	/// Alternate group for quality switching.
	pub alt_group: Option<u32>,

	/// Maximum SAP starting type for groups (CMSF 3.5.2).
	/// A value of 1 means every group starts with a closed-GOP IDR.
	// Explicit rename to lock the wire name independent of rename_all.
	#[serde(rename = "maxGrpSapStartingType")]
	pub max_grp_sap_starting_type: Option<u8>,

	/// Maximum SAP starting type for objects (CMSF 3.5.2).
	/// A value of 1 means every object starts with a closed-GOP IDR.
	// Explicit rename to lock the wire name independent of rename_all.
	#[serde(rename = "maxObjSapStartingType")]
	pub max_obj_sap_starting_type: Option<u8>,

	/// Jitter (non-standard extension; not in the MSF/CMSF drafts).
	///
	/// Serialized as a JSON number of milliseconds, matching the hang catalog.
	#[serde_as(as = "Option<DurationMilliSecondsWithFrac>")]
	pub jitter: Option<Duration>,

	/// How far this rendition trails the broadcast's earliest rendition (non-standard
	/// extension; not in the MSF/CMSF drafts).
	///
	/// Serialized as a JSON number of milliseconds, matching [`jitter`](Self::jitter). Absent on
	/// the earliest rendition. A consumer holds `delay + jitter` and does not subtract one
	/// rendition's `delay` from another's.
	#[serde_as(as = "Option<DurationMilliSecondsWithFrac>")]
	pub delay: Option<Duration>,

	/// The longest any group of this track lasts (draft-ietf-moq-msf-02 §5.2.26).
	///
	/// A JSON number of milliseconds from 0 to 2^53 - 1, fractions allowed; `null` reads as absent,
	/// as for [`jitter`](Self::jitter). Written as whole milliseconds rounded up, so the advertised
	/// maximum never understates a group.
	#[serde(rename = "maxGroupDuration")]
	#[serde_as(as = "Option<MillisCeil>")]
	pub max_group_duration: Option<Duration>,
}

impl Catalog<()> {
	/// Construct a catalog with tracks and no root-level optional fields.
	///
	/// This is the no-extension case. Use [`with_ext`](Catalog::with_ext) to carry one.
	pub fn new(tracks: Vec<Track>) -> Self {
		Self::with_ext(tracks, ())
	}
}

impl<E: CatalogExt> Catalog<E> {
	/// Construct a catalog with tracks and an application extension ([`CatalogExt`]).
	pub fn with_ext(tracks: Vec<Track>, ext: E) -> Self {
		Self {
			generated_at: None,
			is_complete: false,
			tracks,
			ext,
		}
	}

	/// Serialize the MSF catalog to a JSON string.
	pub fn to_json(&self) -> Result<String, serde_json::Error> {
		serde_json::to_string(self)
	}
}

impl<E: CatalogExt> FromStr for Catalog<E> {
	type Err = serde_json::Error;

	/// Deserialize an MSF catalog from a JSON string, refusing one over 32 MiB.
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		// A catalog is peer input: refuse an oversized one before parsing any of it.
		if s.len() > MAX_CATALOG_BYTES {
			return Err(serde::de::Error::custom(format!(
				"MSF catalog exceeds {MAX_CATALOG_BYTES} serialized bytes"
			)));
		}
		// A repeated member would otherwise silently resolve to its last copy.
		serde_json::from_str::<Unique>(s)?;
		serde_json::from_str(s)
	}
}

/// Walks a JSON document refusing any object that repeats a member name.
struct Unique;

impl<'de> Deserialize<'de> for Unique {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		struct Visitor;

		impl<'de> serde::de::Visitor<'de> for Visitor {
			type Value = Unique;

			fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
				f.write_str("any JSON value")
			}

			fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
				Ok(Unique)
			}

			fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
				Ok(Unique)
			}

			fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
				Ok(Unique)
			}

			fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
				Ok(Unique)
			}

			fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
				Ok(Unique)
			}

			fn visit_unit<E>(self) -> Result<Unique, E> {
				Ok(Unique)
			}

			fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
				while seq.next_element::<Unique>()?.is_some() {}
				Ok(Unique)
			}

			fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
				let mut names = std::collections::HashSet::new();
				while let Some(name) = map.next_key::<String>()? {
					if names.contains(&name) {
						return Err(serde::de::Error::custom(format!("duplicate member `{name}`")));
					}
					map.next_value::<Unique>()?;
					names.insert(name);
				}
				Ok(Unique)
			}
		}

		deserializer.deserialize_any(Visitor)
	}
}

/// The largest integer a JSON number carries exactly, and so the largest `maxGroupDuration`.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A [`serde_with`] adapter for `maxGroupDuration`: milliseconds, read as any number from 0 to
/// [`MAX_SAFE_INTEGER`] and written as whole milliseconds rounded up.
struct MillisCeil;

impl serde_with::SerializeAs<Duration> for MillisCeil {
	fn serialize_as<S: serde::Serializer>(source: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
		let millis = u64::try_from(source.as_nanos().div_ceil(1_000_000))
			.ok()
			.filter(|millis| *millis <= MAX_SAFE_INTEGER)
			.ok_or_else(|| serde::ser::Error::custom("maxGroupDuration exceeds 2^53 - 1 milliseconds"))?;
		serializer.serialize_u64(millis)
	}
}

impl<'de> serde_with::DeserializeAs<'de, Duration> for MillisCeil {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
		let millis = f64::deserialize(deserializer)?;
		// `MAX_SAFE_INTEGER` converts to f64 exactly.
		if !(0.0..=MAX_SAFE_INTEGER as f64).contains(&millis) {
			return Err(serde::de::Error::custom(format!(
				"maxGroupDuration {millis} is outside 0 to 2^53 - 1 milliseconds"
			)));
		}
		// Round a fraction up to the nanosecond, so the maximum is never understated.
		let whole = millis.trunc();
		let nanos = ((millis - whole) * 1_000_000.0).ceil() as u64;
		Ok(Duration::from_millis(whole as u64) + Duration::from_nanos(nanos))
	}
}

/// The newest MSF draft string this crate emits.
const CURRENT_VERSION: &str = "draft-01";

/// Write the extension's members flat, refusing one named after a member MSF defines.
///
/// serde writes the duplicate key without complaint and a reader keeps whichever came last, so
/// this is the only place a colliding extension is caught. Inspected as a `Value` but written
/// from `ext` itself, which keeps its member order.
fn serialize_ext<E: Serialize, S: serde::Serializer>(ext: &E, serializer: S) -> Result<S::Ok, S::Error> {
	use serde::ser::Error;

	if let serde_json::Value::Object(members) = serde_json::to_value(ext).map_err(S::Error::custom)?
		&& let Some(name) = members.keys().find(|name| reserved_root(name))
	{
		return Err(S::Error::custom(format!(
			"MSF catalog extension member {name:?} collides with a reserved root member"
		)));
	}
	ext.serialize(serializer)
}

/// Whether `name` is a root member MSF itself defines, which an extension MUST NOT reuse.
///
/// An extension is serialized flat, so a member by one of these names emits a duplicate JSON
/// key: serde does not reject it, and a reader keeps whichever came last. A typed extension
/// fixes its member names at compile time, but one built at runtime (a `serde_json::Map`)
/// needs this check wherever it accepts a name.
pub fn reserved_root(name: &str) -> bool {
	matches!(
		name,
		"version" | "generatedAt" | "isComplete" | "tracks" | "initDataList"
	)
}

impl<E: CatalogExt> Serialize for Catalog<E> {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		use std::collections::HashMap;

		// Hoist inline init payloads into a shared, deduplicated initDataList and
		// point each track at its entry via initRef. That's the draft-01 wire
		// shape; identical payloads across tracks collapse to one entry.
		let mut init_data_list: Vec<InitData> = Vec::new();
		let mut ids: HashMap<Arc<str>, String> = HashMap::new();
		let mut pointers: HashMap<(usize, usize), String> = HashMap::new();
		let mut tracks = Vec::with_capacity(self.tracks.len());

		for track in &self.tracks {
			let mut track = track.clone();
			if let Some(payload) = track.init_data.take() {
				// A parsed initRef shares one Arc across tracks. Avoid hashing its
				// entire payload again for each track when writing a catalog.
				let pointer = (payload.as_ptr() as usize, payload.len());
				let id = if let Some(id) = pointers.get(&pointer) {
					id.clone()
				} else if let Some(id) = ids.get(&payload) {
					id.clone()
				} else {
					let id = format!("init{}", init_data_list.len());
					init_data_list.push(InitData {
						id: id.clone(),
						kind: "inline".to_string(),
						data: payload.clone(),
					});
					ids.insert(payload, id.clone());
					id
				};
				pointers.insert(pointer, id.clone());
				track.init_ref = Some(id);
			}
			tracks.push(track);
		}

		Wire {
			version: WireVersion,
			generated_at: self.generated_at,
			is_complete: self.is_complete,
			tracks,
			init_data_list: (!init_data_list.is_empty()).then_some(init_data_list),
			ext: self.ext.clone(),
		}
		.serialize(serializer)
	}
}

impl<'de, E: CatalogExt> Deserialize<'de> for Catalog<E> {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		use std::collections::HashMap;

		let wire = Wire::<E>::deserialize(deserializer)?;
		let init_data_list = wire.init_data_list.unwrap_or_default();

		// id -> init data entry, built once so resolution is linear in the number
		// of tracks rather than tracks x entries. A repeated id is refused: readers
		// that kept different entries would disagree on a track's init bytes.
		let mut by_id: HashMap<&str, &InitData> = HashMap::with_capacity(init_data_list.len());
		for entry in &init_data_list {
			if by_id.insert(entry.id.as_str(), entry).is_some() {
				return Err(serde::de::Error::custom(format!(
					"MSF catalog has duplicate initData id {:?}",
					entry.id
				)));
			}
		}

		// Bound the initData callers see summed across tracks, counting a track's inline data
		// once even when it also carries a matching initRef. Resolved tracks share one
		// allocation, but a caller copying each track's payload must not multiply one entry
		// past the limit. `Deserialize` never sees the serialized bytes (a caller may use
		// `serde_json::from_reader`), so this is the only bound a generic serde caller gets.
		// Checked before resolving, so an oversized catalog fails here rather than on a later
		// missing reference.
		let mut remaining = MAX_CATALOG_BYTES;
		for track in &wire.tracks {
			let data = track.init_data.as_ref().or_else(|| {
				track
					.init_ref
					.as_ref()
					.and_then(|id| by_id.get(id.as_str()).map(|entry| &entry.data))
			});
			let len = data.map_or(0, |data| data.len());
			remaining = remaining.checked_sub(len).ok_or_else(|| {
				<D::Error as serde::de::Error>::custom(format!(
					"MSF catalog exceeds {MAX_CATALOG_BYTES} resolved initData bytes"
				))
			})?;
		}

		let tracks = wire
			.tracks
			.into_iter()
			.map(|mut track| -> Result<Track, D::Error> {
				// Resolve draft-01 initRef into inline init_data so callers never
				// see the indirection. Inline init_data (draft-00) that matches its
				// initRef entry shares that entry's allocation; a catalog that
				// carries both forms must not disagree.
				if let Some(id) = track.init_ref.take() {
					let entry = by_id.get(id.as_str()).ok_or_else(|| {
						serde::de::Error::custom(format!(
							"MSF track {:?} references missing initData {:?}",
							track.name, id
						))
					})?;

					if entry.kind != "inline" {
						return Err(serde::de::Error::custom(format!(
							"MSF track {:?} references initData {:?} with unsupported type {:?}",
							track.name, id, entry.kind
						)));
					}

					if track.init_data.as_ref().is_some_and(|inline| inline != &entry.data) {
						return Err(serde::de::Error::custom(format!(
							"MSF track {:?} carries conflicting initData and initRef {:?}",
							track.name, id
						)));
					}
					track.init_data = Some(entry.data.clone());
				}
				track.init_ref = None;
				Ok(track)
			})
			.collect::<Result<Vec<_>, _>>()?;

		Ok(Catalog {
			generated_at: wire.generated_at,
			is_complete: wire.is_complete,
			tracks,
			ext: wire.ext,
		})
	}
}

fn is_false(value: &bool) -> bool {
	!*value
}

/// The on-wire catalog shape, carrying the bits [`Catalog`] hides from callers.
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound(serialize = "E: Serialize", deserialize = "E: serde::de::DeserializeOwned"))]
struct Wire<E> {
	version: WireVersion,
	generated_at: Option<u64>,
	#[serde(default, skip_serializing_if = "is_false")]
	is_complete: bool,
	#[serde(default)]
	tracks: Vec<Track>,
	init_data_list: Option<Vec<InitData>>,

	/// The extension's own root members, written flat alongside the ones above.
	#[serde(flatten, serialize_with = "serialize_ext")]
	ext: E,
}

/// Wire encoding of the catalog version. Deserialization accepts draft-00's
/// number `1` or any draft-01 `"draft-XX"` string; serialization always emits
/// [`CURRENT_VERSION`], so callers never deal with the version on the wire.
struct WireVersion;

impl Serialize for WireVersion {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(CURRENT_VERSION)
	}
}

impl<'de> Deserialize<'de> for WireVersion {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		struct VersionVisitor;

		impl serde::de::Visitor<'_> for VersionVisitor {
			type Value = WireVersion;

			fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
				f.write_str("the JSON number 1 (draft-00) or a \"draft-XX\" version string")
			}

			// draft-00's only defined numeric version is 1. Accept it from any JSON
			// number type (serde_json picks u64/i64/f64 by shape, and `1.0` is a
			// valid spelling), and reject everything else.
			fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<WireVersion, E> {
				match v {
					1 => Ok(WireVersion),
					other => Err(E::custom(format!("unsupported MSF catalog version: {other}"))),
				}
			}

			fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<WireVersion, E> {
				if v == 1 {
					Ok(WireVersion)
				} else {
					Err(E::custom(format!("unsupported MSF catalog version: {v}")))
				}
			}

			fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<WireVersion, E> {
				if v == 1.0 {
					Ok(WireVersion)
				} else {
					Err(E::custom(format!("unsupported MSF catalog version: {v}")))
				}
			}

			fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<WireVersion, E> {
				// Any draft string is accepted; we always re-emit the current draft.
				Ok(WireVersion)
			}
		}

		deserializer.deserialize_any(VersionVisitor)
	}
}

/// An entry in the wire `initDataList`, referenced by a track's `initRef`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitData {
	/// Identifier, unique within the catalog, that a track's `initRef` points at.
	id: String,
	/// Reference type. draft-01 defines only `"inline"` (base64 payload in `data`).
	#[serde(rename = "type")]
	kind: String,
	/// The init payload, interpreted per `kind`. For `"inline"`, base64.
	data: Arc<str>,
}

impl Track {
	/// Construct a track with the required identity fields set and every
	/// optional field cleared. Fields are `pub`, so callers set whatever they
	/// need by assignment afterwards.
	///
	/// This is the only path external crates have to build a `Track` since the
	/// type is `#[non_exhaustive]`.
	pub fn new(name: impl Into<String>, packaging: Packaging) -> Self {
		Self {
			name: name.into(),
			namespace: None,
			packaging,
			mpeg2ts_mode: None,
			mpeg2ts_packet_size: None,
			mpeg2ts_program_number: None,
			mpeg2ts_pcr_pid: None,
			mpeg2ts_random_access: None,
			mpeg2ts_mux_rate: None,
			is_live: false,
			role: None,
			label: None,
			lang: None,
			codec: None,
			width: None,
			height: None,
			framerate: None,
			samplerate: None,
			channel_config: None,
			bitrate: None,
			init_data: None,
			init_ref: None,
			render_group: None,
			alt_group: None,
			max_grp_sap_starting_type: None,
			max_obj_sap_starting_type: None,
			jitter: None,
			delay: None,
			max_group_duration: None,
		}
	}
}

/// Packaging mode for an MSF track.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Packaging {
	/// Low Overhead Container (MSF).
	Loc,
	/// CMAF fragmented MP4 (CMSF).
	Cmaf,
	/// Legacy container format (timestamp + raw codec payload).
	Legacy,
	/// Media timeline.
	MediaTimeline,
	/// Event timeline.
	EventTimeline,
	/// Raw codec payload with no header, presented at the transport timestamp.
	Raw,
	/// A QUIC varint composition time offset (in the track's timescale), then the raw codec payload.
	Cts,
	/// Whole MPEG-2 transport stream packets (MSFTS).
	Mpeg2ts,
	/// Unknown packaging type.
	Unknown(String),
}

impl fmt::Display for Packaging {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Packaging::Loc => write!(f, "loc"),
			Packaging::Cmaf => write!(f, "cmaf"),
			Packaging::Legacy => write!(f, "legacy"),
			Packaging::MediaTimeline => write!(f, "mediatimeline"),
			Packaging::EventTimeline => write!(f, "eventtimeline"),
			Packaging::Raw => write!(f, "raw"),
			Packaging::Cts => write!(f, "cts"),
			Packaging::Mpeg2ts => write!(f, "mpeg2ts"),
			Packaging::Unknown(s) => write!(f, "{s}"),
		}
	}
}

impl FromStr for Packaging {
	type Err = std::convert::Infallible;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Ok(match s {
			"loc" => Packaging::Loc,
			"cmaf" => Packaging::Cmaf,
			"legacy" => Packaging::Legacy,
			"mediatimeline" => Packaging::MediaTimeline,
			"eventtimeline" => Packaging::EventTimeline,
			"raw" => Packaging::Raw,
			"cts" => Packaging::Cts,
			"mpeg2ts" => Packaging::Mpeg2ts,
			other => Packaging::Unknown(other.to_string()),
		})
	}
}

impl Serialize for Packaging {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.to_string())
	}
}

impl<'de> Deserialize<'de> for Packaging {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let s = String::deserialize(deserializer)?;
		// FromStr is infallible so unwrap is safe.
		Ok(Packaging::from_str(&s).unwrap())
	}
}

/// Content role for an MSF track.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Role {
	/// Visual content.
	Video,
	/// Audio content.
	Audio,
	/// Audio description for visually impaired.
	AudioDescription,
	/// Textual representation of audio.
	Caption,
	/// Transcription of spoken dialogue.
	Subtitle,
	/// Visual track for hearing impaired.
	SignLanguage,
	/// Unknown role.
	Unknown(String),
}

impl fmt::Display for Role {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Role::Video => write!(f, "video"),
			Role::Audio => write!(f, "audio"),
			Role::AudioDescription => write!(f, "audiodescription"),
			Role::Caption => write!(f, "caption"),
			Role::Subtitle => write!(f, "subtitle"),
			Role::SignLanguage => write!(f, "signlanguage"),
			Role::Unknown(s) => write!(f, "{s}"),
		}
	}
}

impl FromStr for Role {
	type Err = std::convert::Infallible;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Ok(match s {
			"video" => Role::Video,
			"audio" => Role::Audio,
			"audiodescription" => Role::AudioDescription,
			"caption" => Role::Caption,
			"subtitle" => Role::Subtitle,
			"signlanguage" => Role::SignLanguage,
			other => Role::Unknown(other.to_string()),
		})
	}
}

impl Serialize for Role {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.to_string())
	}
}

impl<'de> Deserialize<'de> for Role {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let s = String::deserialize(deserializer)?;
		// FromStr is infallible so unwrap is safe.
		Ok(Role::from_str(&s).unwrap())
	}
}

#[cfg(test)]
mod test {
	// Both the string parser and serde's Value path enforce the resolved byte limit.
	fn assert_bound_error_both(value: serde_json::Value, expected: &str) {
		let json = serde_json::to_string(&value).unwrap();
		let error = Catalog::<()>::from_str(&json).expect_err("string parser must reject catalog");
		assert_eq!(error.classify(), serde_json::error::Category::Data);
		assert!(error.to_string().contains(expected), "unexpected string error: {error}");
		let error = serde_json::from_value::<Catalog<()>>(value).expect_err("Value parser must reject catalog");
		assert_eq!(error.classify(), serde_json::error::Category::Data);
		assert!(error.to_string().contains(expected), "unexpected Value error: {error}");
	}

	#[test]
	fn a_repeated_member_is_refused() {
		for json in [
			r#"{"version":"draft-01","version":"draft-01","tracks":[]}"#,
			r#"{"version":"draft-01","tracks":[{"name":"v","packaging":"loc","name":"w"}]}"#,
			r#"{"version":"draft-01","tracks":[],"x":{"a":[{"b":1,"b":2}]}}"#,
		] {
			let error = Catalog::<()>::from_str(json).expect_err(json);
			assert_eq!(error.classify(), serde_json::error::Category::Data, "{json}");
			assert!(error.to_string().contains("duplicate member"), "{json}: {error}");
		}
		Catalog::<()>::from_str(r#"{"version":"draft-01","tracks":[{"name":"v","packaging":"loc"}],"x":{"a":1}}"#)
			.unwrap();
	}

	#[test]
	fn more_than_64_tracks_and_init_entries_are_accepted_within_the_byte_limits() {
		const ENTRIES: usize = 65;
		let tracks: Vec<_> = (0..ENTRIES)
			.map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": format!("i{i}")}))
			.collect();
		let entries: Vec<_> = (0..ENTRIES)
			.map(|i| serde_json::json!({"id": format!("i{i}"), "type": "inline", "data": "AQID"}))
			.collect();
		let value = serde_json::json!({"version": "draft-01", "tracks": tracks, "initDataList": entries});
		let json = serde_json::to_string(&value).unwrap();
		let from_string = Catalog::<()>::from_str(&json).unwrap();
		let from_value = serde_json::from_value::<Catalog<()>>(value).unwrap();
		assert_eq!(from_string, from_value);
		assert_eq!(from_string.tracks.len(), ENTRIES);
		assert!(
			from_string
				.tracks
				.iter()
				.all(|track| track.init_data.as_deref() == Some("AQID"))
		);
	}

	#[test]
	fn aggregate_reference_limit_precedes_resolution_errors() {
		// If reference resolution starts before the complete size preflight, the
		// first missing reference wins instead of the size error. This also makes
		// a late/post-expansion guard fail without requiring a huge allocation.
		let mut tracks = vec![serde_json::json!({"name": "missing", "packaging": "loc", "initRef": "absent"})];
		tracks.extend(
			(0..17).map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": "shared"})),
		);
		assert_bound_error_both(
			serde_json::json!({
				"version": "draft-01",
				"tracks": tracks,
				"initDataList": [{"id": "shared", "type": "inline", "data": "A".repeat(2 * 1024 * 1024)}],
			}),
			"MSF catalog exceeds 33554432 resolved initData bytes",
		);
	}

	#[test]
	fn aggregate_limit_counts_inline_and_referenced_data() {
		let mut tracks = vec![serde_json::json!({
			"name": "inline", "packaging": "loc", "initData": "B".repeat(1024 * 1024),
		})];
		tracks.extend(
			(0..16).map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": "shared"})),
		);
		assert_bound_error_both(
			serde_json::json!({
				"version": "draft-01",
				"tracks": tracks,
				"initDataList": [{"id": "shared", "type": "inline", "data": "A".repeat(2 * 1024 * 1024)}],
			}),
			"MSF catalog exceeds 33554432 resolved initData bytes",
		);
	}

	#[test]
	fn shared_references_accept_exact_resolved_byte_limit() {
		const TRACKS: usize = 64;
		let payload = "A".repeat(MAX_CATALOG_BYTES / TRACKS);
		let mut tracks: Vec<_> = (0..TRACKS)
			.map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": "shared"}))
			.collect();
		// Matching inline + reference counts once, preserving upstream semantics.
		tracks[0]["initData"] = serde_json::json!(payload);
		let value = serde_json::json!({
			"version": "draft-01",
			"tracks": tracks,
			"initDataList": [{"id": "shared", "type": "inline", "data": payload}],
		});
		let json = serde_json::to_string(&value).unwrap();
		for catalog in [
			Catalog::<()>::from_str(&json).unwrap(),
			serde_json::from_value::<Catalog<()>>(value).unwrap(),
		] {
			assert_eq!(catalog.tracks.len(), TRACKS);
			assert_eq!(
				catalog
					.tracks
					.iter()
					.map(|track| track.init_data.as_ref().unwrap().len())
					.sum::<usize>(),
				MAX_CATALOG_BYTES,
			);
			assert!(
				catalog
					.tracks
					.iter()
					.all(|track| track.init_data.as_deref() == Some(payload.as_str()))
			);
			assert!(catalog.tracks.iter().all(|track| track.init_ref.is_none()));
		}
	}

	#[test]
	fn serialized_catalog_byte_limit_is_exact_and_precedes_parsing() {
		let mut json = r#"{"version":"draft-01","tracks":[]}"#.to_string();
		json.extend(std::iter::repeat_n(' ', MAX_CATALOG_BYTES - json.len()));
		assert!(Catalog::<()>::from_str(&json).unwrap().tracks.is_empty());
		// Invalid trailing JSON proves that the byte guard runs before parsing.
		json.push('!');
		let error = Catalog::<()>::from_str(&json).unwrap_err();
		assert_eq!(error.classify(), serde_json::error::Category::Data);
		assert!(
			error
				.to_string()
				.contains("MSF catalog exceeds 33554432 serialized bytes")
		);
	}

	#[test]
	fn track_namespace_round_trips() {
		for version in ["1", "\"draft-01\""] {
			let wire = format!(
				r#"{{"version": {version}, "tracks": [{{"name": "video", "namespace": "room/left", "packaging": "loc"}}]}}"#
			);
			let catalog = Catalog::<()>::from_str(&wire).unwrap();
			let encoded: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
			assert_eq!(encoded["tracks"][0]["namespace"], "room/left");
		}
	}

	use super::*;

	fn video_track() -> Track {
		Track {
			name: "video0".to_string(),
			namespace: None,
			packaging: Packaging::Legacy,
			mpeg2ts_mode: None,
			mpeg2ts_packet_size: None,
			mpeg2ts_program_number: None,
			mpeg2ts_pcr_pid: None,
			mpeg2ts_random_access: None,
			mpeg2ts_mux_rate: None,
			is_live: true,
			role: Some(Role::Video),
			label: None,
			lang: None,
			codec: Some("avc3.64001f".to_string()),
			width: Some(1280),
			height: Some(720),
			framerate: Some(30.0),
			samplerate: None,
			channel_config: None,
			bitrate: Some(6_000_000),
			init_data: None,
			init_ref: None,
			render_group: Some(1),
			alt_group: None,
			max_grp_sap_starting_type: None,
			max_obj_sap_starting_type: None,
			jitter: None,
			delay: None,
			max_group_duration: None,
		}
	}

	fn audio_track() -> Track {
		Track {
			name: "audio0".to_string(),
			namespace: None,
			packaging: Packaging::Legacy,
			mpeg2ts_mode: None,
			mpeg2ts_packet_size: None,
			mpeg2ts_program_number: None,
			mpeg2ts_pcr_pid: None,
			mpeg2ts_random_access: None,
			mpeg2ts_mux_rate: None,
			is_live: true,
			role: Some(Role::Audio),
			label: None,
			lang: None,
			codec: Some("opus".to_string()),
			width: None,
			height: None,
			framerate: None,
			samplerate: Some(48_000),
			channel_config: Some("2".to_string()),
			bitrate: Some(128_000),
			init_data: None,
			init_ref: None,
			render_group: Some(1),
			alt_group: None,
			max_grp_sap_starting_type: None,
			max_obj_sap_starting_type: None,
			jitter: None,
			delay: None,
			max_group_duration: None,
		}
	}

	fn track_with_sap_and_jitter() -> Track {
		Track {
			name: "video0".to_string(),
			namespace: None,
			packaging: Packaging::Cmaf,
			mpeg2ts_mode: None,
			mpeg2ts_packet_size: None,
			mpeg2ts_program_number: None,
			mpeg2ts_pcr_pid: None,
			mpeg2ts_random_access: None,
			mpeg2ts_mux_rate: None,
			is_live: true,
			role: Some(Role::Video),
			label: None,
			lang: None,
			codec: Some("avc1.640028".to_string()),
			width: Some(1920),
			height: Some(1080),
			framerate: Some(30.0),
			samplerate: None,
			channel_config: None,
			bitrate: Some(5_000_000),
			init_data: None,
			init_ref: None,
			render_group: Some(1),
			alt_group: None,
			max_grp_sap_starting_type: Some(1),
			max_obj_sap_starting_type: Some(2),
			jitter: Some(Duration::from_millis(15)),
			delay: None,
			max_group_duration: None,
		}
	}

	#[test]
	fn serialize_video_track() {
		let catalog = Catalog::new(vec![video_track()]);

		let json = catalog.to_json().unwrap();
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(catalog, parsed);

		// Verify audio fields are not present in JSON.
		let value: serde_json::Value = serde_json::from_str(&json).unwrap();
		let track = &value["tracks"][0];
		assert!(track.get("samplerate").is_none());
		assert!(track.get("channelConfig").is_none());

		// Verify skip_serializing_none omits the new optional fields when None.
		assert!(track.get("maxGrpSapStartingType").is_none());
		assert!(track.get("maxObjSapStartingType").is_none());
		assert!(track.get("jitter").is_none());
		assert!(track.get("delay").is_none());
	}

	#[test]
	fn serialize_audio_track() {
		let catalog = Catalog::new(vec![audio_track()]);

		let json = catalog.to_json().unwrap();
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(catalog, parsed);

		// Verify video fields are not present in JSON.
		let value: serde_json::Value = serde_json::from_str(&json).unwrap();
		let track = &value["tracks"][0];
		assert!(track.get("width").is_none());
		assert!(track.get("height").is_none());
		assert!(track.get("framerate").is_none());
	}

	#[test]
	fn packaging_roundtrip() {
		for (s, expected) in [
			("loc", Packaging::Loc),
			("cmaf", Packaging::Cmaf),
			("legacy", Packaging::Legacy),
			("mediatimeline", Packaging::MediaTimeline),
			("eventtimeline", Packaging::EventTimeline),
			("raw", Packaging::Raw),
			("cts", Packaging::Cts),
			("mpeg2ts", Packaging::Mpeg2ts),
			("custom", Packaging::Unknown("custom".to_string())),
		] {
			let packaging: Packaging = s.parse().unwrap();
			assert_eq!(packaging, expected);
			assert_eq!(packaging.to_string(), s);
		}
	}

	#[test]
	fn role_roundtrip() {
		for (s, expected) in [
			("video", Role::Video),
			("audio", Role::Audio),
			("audiodescription", Role::AudioDescription),
			("caption", Role::Caption),
			("subtitle", Role::Subtitle),
			("signlanguage", Role::SignLanguage),
			("custom", Role::Unknown("custom".to_string())),
		] {
			let role: Role = s.parse().unwrap();
			assert_eq!(role, expected);
			assert_eq!(role.to_string(), s);
		}
	}

	#[test]
	fn roundtrip_empty() {
		let catalog = Catalog::new(vec![]);
		let json = catalog.to_json().unwrap();
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(catalog, parsed);
	}

	#[test]
	fn cmaf_packaging() {
		let mut track = track_with_sap_and_jitter();
		track.name = "hd".to_string();
		track.alt_group = Some(1);
		track.max_grp_sap_starting_type = None;
		track.max_obj_sap_starting_type = None;
		track.jitter = None;
		track.init_data = Some("AQID".into());

		let catalog = Catalog::new(vec![track]);

		let json = catalog.to_json().unwrap();
		assert!(json.contains("\"packaging\":\"cmaf\""));
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(catalog, parsed);
		assert_eq!(parsed.tracks[0].init_data.as_deref(), Some("AQID"));
	}

	#[test]
	fn serialize_sap_fields() {
		let catalog = Catalog::new(vec![track_with_sap_and_jitter()]);

		let json = catalog.to_json().unwrap();

		// Verify wire-format field names use the explicit camelCase renames and the
		// auto-renamed jitter field.
		let value: serde_json::Value = serde_json::from_str(&json).unwrap();
		let track = &value["tracks"][0];
		assert_eq!(track.get("maxGrpSapStartingType"), Some(&serde_json::json!(1)));
		assert_eq!(track.get("maxObjSapStartingType"), Some(&serde_json::json!(2)));
		assert_eq!(track.get("jitter").and_then(serde_json::Value::as_f64), Some(15.0));

		// Snake-case names must NOT appear on the wire.
		assert!(track.get("max_grp_sap_starting_type").is_none());
		assert!(track.get("max_obj_sap_starting_type").is_none());
	}

	#[test]
	fn deserialize_without_sap_fields() {
		// Backward compatibility: catalogs produced before SAP/jitter were added
		// must still deserialize, with the new fields defaulting to None.
		let json = r#"{
			"version": 1,
			"tracks": [{
				"name": "video0",
				"packaging": "cmaf",
				"isLive": true,
				"role": "video",
				"codec": "avc1.640028",
				"width": 1920,
				"height": 1080,
				"framerate": 30.0,
				"bitrate": 5000000,
				"renderGroup": 1
			}]
		}"#;

		let catalog = Catalog::<()>::from_str(json).unwrap();
		let track = &catalog.tracks[0];
		assert_eq!(track.max_grp_sap_starting_type, None);
		assert_eq!(track.max_obj_sap_starting_type, None);
		assert_eq!(track.jitter, None);
		assert_eq!(track.delay, None);
	}

	#[test]
	fn sap_and_jitter_roundtrip() {
		let original = Catalog::new(vec![track_with_sap_and_jitter()]);

		let json = original.to_json().unwrap();
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(original, parsed);
		assert_eq!(parsed.tracks[0].max_grp_sap_starting_type, Some(1));
		assert_eq!(parsed.tracks[0].max_obj_sap_starting_type, Some(2));
		assert_eq!(parsed.tracks[0].jitter, Some(Duration::from_millis(15)));
	}

	#[test]
	fn fractional_jitter_roundtrips() {
		let json = r#"{
			"version": "draft-01",
			"tracks": [{
				"name": "video0",
				"packaging": "cmaf",
				"isLive": true,
				"role": "video",
				"codec": "avc1.640028",
				"jitter": 15.0
			}]
		}"#;

		let catalog = Catalog::<()>::from_str(json).expect("fractional jitter must decode");
		assert_eq!(catalog.tracks[0].jitter, Some(Duration::from_millis(15)));

		let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(value["tracks"][0]["jitter"].as_f64(), Some(15.0));
	}

	#[test]
	fn delay_roundtrips() {
		let mut track = track_with_sap_and_jitter();
		track.delay = Some(Duration::from_millis(200));
		let original = Catalog::new(vec![track]);

		let json = original.to_json().unwrap();
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(parsed.tracks[0].delay, Some(Duration::from_millis(200)));

		let value: serde_json::Value = serde_json::from_str(&json).unwrap();
		assert_eq!(value["tracks"][0]["delay"].as_f64(), Some(200.0));
	}

	/// Parse a one-track catalog whose track carries `maxGroupDuration` as `value`.
	fn parse_max_group_duration(value: &str) -> Result<Catalog, serde_json::Error> {
		Catalog::from_str(&format!(
			r#"{{"version":"draft-01","tracks":[{{"name":"v","packaging":"loc","codec":"avc1.640028","maxGroupDuration":{value}}}]}}"#
		))
	}

	#[test]
	fn max_group_duration_roundtrips() {
		let mut track = track_with_sap_and_jitter();
		track.max_group_duration = Some(Duration::from_millis(2000));
		let json = Catalog::new(vec![track]).to_json().unwrap();
		let value: serde_json::Value = serde_json::from_str(&json).unwrap();
		assert_eq!(value["tracks"][0]["maxGroupDuration"].as_u64(), Some(2000));
		let parsed = Catalog::<()>::from_str(&json).unwrap();
		assert_eq!(parsed.tracks[0].max_group_duration, Some(Duration::from_millis(2000)));

		// Absent stays absent.
		let json = Catalog::new(vec![track_with_sap_and_jitter()]).to_json().unwrap();
		assert!(!json.contains("maxGroupDuration"));
	}

	#[test]
	fn max_group_duration_rounds_up() {
		let mut track = track_with_sap_and_jitter();
		track.max_group_duration = Some(Duration::from_micros(2_000_001));
		let value: serde_json::Value = serde_json::to_value(Catalog::new(vec![track])).unwrap();
		assert_eq!(value["tracks"][0]["maxGroupDuration"].as_u64(), Some(2001));

		// A fraction reads to the nanosecond above it, and writes back as the millisecond above it.
		let catalog = parse_max_group_duration("2000.0000001").unwrap();
		assert_eq!(
			catalog.tracks[0].max_group_duration,
			Some(Duration::from_millis(2000) + Duration::from_nanos(1))
		);
		let value: serde_json::Value = serde_json::to_value(&catalog).unwrap();
		assert_eq!(value["tracks"][0]["maxGroupDuration"].as_u64(), Some(2001));
	}

	#[test]
	fn max_group_duration_bounds() {
		for (value, expected) in [
			("0", Duration::ZERO),
			("0.0", Duration::ZERO),
			("1500", Duration::from_millis(1500)),
			("9007199254740991", Duration::from_millis(MAX_SAFE_INTEGER)),
		] {
			let catalog = parse_max_group_duration(value).expect(value);
			assert_eq!(catalog.tracks[0].max_group_duration, Some(expected), "{value}");
		}

		for value in ["-1", "-0.5", "9007199254740992", "1e300", r#""2000""#, "[2000]"] {
			parse_max_group_duration(value).expect_err(value);
		}

		// `null` is absent, as for `jitter`, and is written back as an omission.
		let catalog = parse_max_group_duration("null").unwrap();
		assert_eq!(catalog.tracks[0].max_group_duration, None);
		assert!(!catalog.to_json().unwrap().contains("maxGroupDuration"));

		// Writing refuses what a reader would refuse.
		let mut track = track_with_sap_and_jitter();
		track.max_group_duration = Some(Duration::from_millis(MAX_SAFE_INTEGER + 1));
		Catalog::new(vec![track]).to_json().expect_err("past 2^53 - 1 ms");
	}

	#[test]
	fn serialize_emits_draft01_version() {
		// Callers never set a version; we always emit the newest draft string.
		let json = Catalog::<()>::default().to_json().unwrap();
		let value: serde_json::Value = serde_json::from_str(&json).unwrap();
		assert_eq!(value["version"], serde_json::json!("draft-01"));
	}

	#[test]
	fn draft00_numeric_version_decodes_and_normalizes() {
		// draft-00 put the JSON number 1 in `version`. It must decode, and on
		// re-serialize we normalize to the current draft string.
		let catalog = Catalog::<()>::from_str(r#"{"version":1,"tracks":[]}"#).unwrap();
		assert!(catalog.tracks.is_empty());

		let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(value["version"], serde_json::json!("draft-01"));
	}

	#[test]
	fn unknown_version_string_is_accepted() {
		// A future draft we don't specifically recognize still decodes; we don't
		// expose the version, so callers are unaffected.
		assert!(Catalog::<()>::from_str(r#"{"version":"draft-99","tracks":[]}"#).is_ok());
	}

	#[test]
	fn unsupported_numeric_version_errors() {
		// Numbers other than 1 never had a defined meaning, so reject them.
		assert!(Catalog::<()>::from_str(r#"{"version":2,"tracks":[]}"#).is_err());
	}

	#[test]
	fn float_numeric_version_is_accepted() {
		// `1.0` is a valid JSON spelling of the draft-00 version; accept it so we
		// don't reject a catalog the JS decoder would happily parse.
		assert!(Catalog::<()>::from_str(r#"{"version":1.0,"tracks":[]}"#).is_ok());
		assert!(Catalog::<()>::from_str(r#"{"version":2.0,"tracks":[]}"#).is_err());
	}

	#[test]
	fn dangling_init_ref_errors() {
		// A dangling initRef would otherwise look like a track with no init_data.
		// Reject it so publishers do not silently lose decoder setup bytes.
		let json = r#"{
			"version": "draft-01",
			"initDataList": [
				{ "id": "v0", "type": "inline", "data": "AQID" }
			],
			"tracks": [
				{ "name": "a", "packaging": "cmaf", "isLive": true, "role": "video",
				  "codec": "avc1.640028", "initRef": "missing" }
			]
		}"#;

		let err = Catalog::<()>::from_str(json).expect_err("dangling initRef must fail");
		assert!(err.to_string().contains("missing initData"), "unexpected error: {err}");
	}

	#[test]
	fn unsupported_init_ref_type_errors() {
		// Only inline init data can be resolved into Track::init_data. Other
		// reference types must not become indistinguishable from absent init data.
		let json = r#"{
			"version": "draft-01",
			"initDataList": [
				{ "id": "v0", "type": "url", "data": "https://example.com/init" }
			],
			"tracks": [
				{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
				  "codec": "avc1.640028", "initRef": "v0" }
			]
		}"#;

		let err = Catalog::<()>::from_str(json).expect_err("unsupported initRef type must fail");
		assert!(err.to_string().contains("unsupported type"), "unexpected error: {err}");
	}

	#[test]
	fn duplicate_init_data_id_errors() {
		// Keeping either entry would let two readers hand different init bytes to
		// different parties for the same broadcast.
		let json = r#"{
			"version": "draft-01",
			"initDataList": [
				{ "id": "v", "type": "inline", "data": "AQID" },
				{ "id": "v", "type": "inline", "data": "BAUG" }
			],
			"tracks": [
				{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
				  "codec": "avc1.640028", "initRef": "v" }
			]
		}"#;

		let err = Catalog::<()>::from_str(json).expect_err("duplicate initData id must fail");
		assert!(
			err.to_string().contains("duplicate initData"),
			"unexpected error: {err}"
		);
	}

	#[test]
	fn inline_init_data_and_init_ref_must_agree() {
		let json = r#"{
			"version": "draft-01",
			"initDataList": [
				{ "id": "v0", "type": "inline", "data": "AQID" }
			],
			"tracks": [
				{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
				  "codec": "avc1.640028", "initData": "BAUG", "initRef": "v0" }
			]
		}"#;

		let err = Catalog::<()>::from_str(json).expect_err("conflicting initData/initRef must fail");
		assert!(err.to_string().contains("conflicting"), "unexpected error: {err}");
	}

	#[test]
	fn matching_inline_init_data_and_init_ref_decodes() {
		let json = r#"{
			"version": "draft-01",
			"initDataList": [
				{ "id": "v0", "type": "inline", "data": "AQID" }
			],
			"tracks": [
				{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
				  "codec": "avc1.640028", "initData": "AQID", "initRef": "v0" },
				{ "name": "video1", "packaging": "cmaf", "isLive": true, "role": "video",
				  "codec": "avc1.640028", "initData": "AQID", "initRef": "v0" }
			]
		}"#;

		let catalog = Catalog::<()>::from_str(json).unwrap();
		let first = catalog.tracks[0].init_data.as_ref().unwrap();
		let second = catalog.tracks[1].init_data.as_ref().unwrap();
		assert_eq!(first.as_ref(), "AQID");
		// The matching inline copies are dropped in favor of the shared initRef payload.
		assert!(Arc::ptr_eq(first, second));
	}

	#[test]
	fn draft01_init_ref_resolves_to_inline() {
		// draft-01 carries init data in a root initDataList; tracks reference it by
		// id via initRef. Parsing must resolve that into inline init_data.
		let json = r#"{
			"version": "draft-01",
			"initDataList": [
				{ "id": "v0", "type": "inline", "data": "AQID" }
			],
			"tracks": [
				{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
				  "codec": "avc1.640028", "initRef": "v0" }
			]
		}"#;

		let catalog = Catalog::<()>::from_str(json).unwrap();
		assert_eq!(catalog.tracks[0].init_data.as_deref(), Some("AQID"));
	}

	#[test]
	fn draft01_shared_init_ref_keeps_one_payload() {
		let data = "A".repeat(64 * 1024);
		let tracks = (0..32)
			.map(|n| {
				serde_json::json!({
					"name": format!("video{n}"), "packaging": "cmaf",
					"isLive": true, "role": "video", "initRef": "shared"
				})
			})
			.collect::<Vec<_>>();
		let json = serde_json::json!({
			"version": "draft-01",
			"initDataList": [{ "id": "shared", "type": "inline", "data": data }],
			"tracks": tracks
		})
		.to_string();

		let catalog = Catalog::<()>::from_str(&json).unwrap();
		let first = catalog.tracks[0].init_data.as_ref().unwrap();
		assert!(
			catalog
				.tracks
				.iter()
				.all(|track| Arc::ptr_eq(first, track.init_data.as_ref().unwrap()))
		);
		let encoded: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(encoded["initDataList"].as_array().unwrap().len(), 1);
	}

	#[test]
	fn serialize_hoists_and_dedups_init_data() {
		// Two tracks sharing the same init payload must collapse to a single
		// initDataList entry, with both tracks referencing it via initRef and no
		// inline initData left on the tracks.
		let mut a = video_track();
		a.name = "a".to_string();
		a.init_data = Some("AQID".into());
		let mut b = video_track();
		b.name = "b".to_string();
		b.init_data = Some("AQID".into());

		let catalog = Catalog::new(vec![a, b]);
		let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();

		let list = value["initDataList"].as_array().expect("initDataList present");
		assert_eq!(list.len(), 1, "identical payloads should dedup to one entry");
		assert_eq!(list[0]["data"], serde_json::json!("AQID"));
		assert_eq!(list[0]["type"], serde_json::json!("inline"));

		let id = list[0]["id"].as_str().unwrap();
		for t in value["tracks"].as_array().unwrap() {
			assert_eq!(t["initRef"], serde_json::json!(id));
			assert!(t.get("initData").is_none(), "no inline initData on the wire");
		}

		// And it round-trips back to inline init_data for both tracks.
		let parsed = Catalog::<()>::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(parsed.tracks[0].init_data.as_deref(), Some("AQID"));
		assert_eq!(parsed.tracks[1].init_data.as_deref(), Some("AQID"));
	}

	#[test]
	fn draft00_example_av_decodes() {
		// Example 1 from draft-ietf-moq-msf-00: time-aligned audio/video. Exercises the
		// numeric version, integer framerate into an f64 field, preserved generatedAt,
		// and unmodeled fields (targetLatency) which must be ignored.
		let json = r#"{
			"version": 1,
			"generatedAt": 1746104606044,
			"tracks": [
				{
					"name": "1080p-video",
					"namespace": "conference.example.com/conference123/alice",
					"packaging": "loc",
					"isLive": true,
					"targetLatency": 2000,
					"role": "video",
					"renderGroup": 1,
					"codec": "av01.0.08M.10.0.110.09",
					"width": 1920,
					"height": 1080,
					"framerate": 30,
					"bitrate": 1500000
				},
				{
					"name": "audio",
					"namespace": "conference.example.com/conference123/alice",
					"packaging": "loc",
					"isLive": true,
					"targetLatency": 2000,
					"role": "audio",
					"codec": "opus",
					"samplerate": 48000,
					"channelConfig": "2",
					"bitrate": 32000
				}
			]
		}"#;

		let catalog = Catalog::<()>::from_str(json).expect("draft-00 AV catalog must decode");
		assert_eq!(catalog.generated_at, Some(1746104606044));
		assert_eq!(catalog.tracks.len(), 2);
		assert_eq!(catalog.tracks[0].framerate, Some(30.0));
		assert_eq!(catalog.tracks[1].channel_config.as_deref(), Some("2"));
	}

	#[test]
	fn draft00_example_timeline_tracks_decode() {
		// Example 8 from draft-ietf-moq-msf-00: mediatimeline/eventtimeline tracks omit
		// isLive/role/codec entirely. The whole catalog must still decode.
		let json = r#"{
			"version": 1,
			"generatedAt": 1746104606044,
			"tracks": [
				{
					"name": "history",
					"namespace": "conference.example.com/conference123/alice",
					"packaging": "mediatimeline",
					"mimetype": "application/json",
					"depends": ["1080p-video", "audio"]
				},
				{
					"name": "1080p-video",
					"namespace": "conference.example.com/conference123/alice",
					"packaging": "loc",
					"isLive": true,
					"role": "video",
					"codec": "av01.0.08M.10.0.110.09",
					"width": 1920,
					"height": 1080,
					"framerate": 30,
					"bitrate": 1500000
				}
			]
		}"#;

		let catalog = Catalog::<()>::from_str(json).expect("draft-00 timeline catalog must decode");
		assert_eq!(catalog.tracks.len(), 2);
		// The timeline track had no isLive; it must default rather than fail the parse.
		assert!(!catalog.tracks[0].is_live);
		assert_eq!(catalog.tracks[0].packaging, Packaging::MediaTimeline);
	}

	#[test]
	fn draft00_example_complete_decodes() {
		// Example 9: terminating a live broadcast (isComplete, empty tracks).
		let json = r#"{
			"version": 1,
			"generatedAt": 1746104606044,
			"isComplete": true,
			"tracks": []
		}"#;
		let catalog = Catalog::<()>::from_str(json).expect("draft-00 completion catalog must decode");
		assert_eq!(catalog.generated_at, Some(1746104606044));
		assert!(catalog.is_complete);
		assert!(catalog.tracks.is_empty());

		let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(value["generatedAt"], serde_json::json!(1746104606044u64));
		assert_eq!(value["isComplete"], serde_json::json!(true));
	}

	#[test]
	fn default_catalog_omits_completion_fields() {
		let value: serde_json::Value = serde_json::from_str(&Catalog::<()>::default().to_json().unwrap()).unwrap();
		assert!(value.get("generatedAt").is_none());
		assert!(value.get("isComplete").is_none());
	}

	/// A typed extension rides the catalog root without the caller touching serde_json.
	#[test]
	fn typed_extension_roundtrip() {
		#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
		#[serde(rename_all = "camelCase")]
		struct Program {
			program_number: u16,
			pmt_pid: u16,
		}

		#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
		struct MpegtsExt {
			#[serde(default, skip_serializing_if = "Option::is_none")]
			mpegts: Option<Program>,
		}

		let ext = MpegtsExt {
			mpegts: Some(Program {
				program_number: 1,
				pmt_pid: 100,
			}),
		};
		let catalog = Catalog::with_ext(vec![video_track()], ext.clone());

		let json = catalog.to_json().unwrap();
		let value: serde_json::Value = serde_json::from_str(&json).unwrap();
		assert_eq!(
			value["mpegts"]["pmtPid"],
			serde_json::json!(100),
			"written flat: {json}"
		);

		let parsed = Catalog::<MpegtsExt>::from_str(&json).expect("typed extension must decode");
		assert_eq!(parsed.ext, ext);
		assert_eq!(parsed.tracks.len(), 1);
	}

	/// A typed or runtime extension whose member name collides with one MSF defines fails to
	/// serialize in every build: serde would otherwise write the duplicate key happily.
	#[test]
	fn colliding_extension_fails_to_serialize() {
		#[derive(Serialize, Deserialize, Clone, Default)]
		struct BadExt {
			tracks: Vec<String>,
		}

		let err = Catalog::with_ext(Vec::new(), BadExt::default()).to_json().unwrap_err();
		assert!(
			err.to_string().contains("collides with a reserved root member"),
			"{err}"
		);

		let mut map = serde_json::Map::new();
		map.insert("generatedAt".into(), serde_json::json!(1));
		let err = Catalog::with_ext(Vec::new(), map).to_json().unwrap_err();
		assert!(err.to_string().contains("\"generatedAt\""), "{err}");
	}

	/// Root members the extension does not model are dropped, exactly as the hang catalog
	/// drops sections its extension does not declare.
	#[test]
	fn unmodeled_root_members_are_dropped() {
		let json = r#"{ "version": "draft-01", "tracks": [], "somethingElse": [1, 2, 3] }"#;
		let catalog = Catalog::<()>::from_str(json).expect("an unknown member must not fail the parse");
		let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert!(value.get("somethingElse").is_none());
	}

	/// The untyped extension: a serde_json map keeps every unmodeled member verbatim, for a
	/// caller that does not know the sections at compile time.
	#[test]
	fn untyped_extension_is_passthrough() {
		type Extra = serde_json::Map<String, serde_json::Value>;

		let json = r#"{
			"version": "draft-01",
			"tracks": [],
			"mpegts": { "program": { "pmtPid": 100 } },
			"somethingElse": [1, 2, 3]
		}"#;
		let catalog = Catalog::<Extra>::from_str(json).expect("passthrough must decode");
		assert_eq!(catalog.ext.len(), 2);

		let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(value["mpegts"]["program"]["pmtPid"], serde_json::json!(100));
		assert_eq!(value["somethingElse"], serde_json::json!([1, 2, 3]));
	}

	#[test]
	fn shared_extension_names_roundtrip() {
		type Extra = serde_json::Map<String, serde_json::Value>;
		let raw = include_str!("../fixtures/catalog-names.json");
		let mut expected: Extra = serde_json::from_str(raw).unwrap();
		expected.remove("version");
		expected.remove("tracks");
		let catalog = Catalog::<Extra>::from_str(raw).unwrap();
		assert_eq!(catalog.ext, expected);
		let wire: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(wire, serde_json::from_str::<serde_json::Value>(raw).unwrap());
	}
}
